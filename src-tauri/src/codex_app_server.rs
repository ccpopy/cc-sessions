use std::ffi::OsStr;
#[cfg(not(windows))]
use std::ffi::OsString;
#[cfg(not(windows))]
use std::io::Read;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::time::SystemTime;

use serde_json::{json, Value};

use crate::error::{AppError, AppResult};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(not(windows))]
const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForkedThread {
    pub(crate) id: String,
    pub(crate) path: Option<PathBuf>,
    pub(crate) model_provider: Option<String>,
}

/// Minimal stdio client for the official Codex app-server methods needed by provider sync.
pub(crate) struct CodexAppServer {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_lines: Receiver<std::io::Result<String>>,
    next_request_id: u64,
    native_version: Option<String>,
}

impl CodexAppServer {
    pub(crate) fn start(codex_dir: &Path) -> AppResult<Self> {
        validate_native_codex_home(codex_dir)?;
        let sqlite_dir = crate::paths::codex_sqlite_dir(codex_dir)?;
        let inherited_path = std::env::var_os("PATH");
        // Finder starts GUI apps with a narrow PATH. Use the user's login shell for
        // both locating Codex and running a script-based CLI's interpreter (node).
        #[cfg(not(windows))]
        let search_path = merge_search_paths(
            inherited_path.as_deref(),
            login_shell_path(LOGIN_SHELL_TIMEOUT).as_deref(),
        );
        #[cfg(windows)]
        let search_path = inherited_path;
        let executable = resolve_codex_executable(search_path.as_deref());
        let mut command = Command::new(&executable);
        command
            .args(["app-server", "--stdio"])
            // Use the same database location as CC Sessions, including legacy
            // layouts, without changing the user's Codex configuration.
            .arg("-c")
            .arg(sqlite_home_override(&sqlite_dir))
            .env("CODEX_HOME", codex_dir);
        if let Some(path) = search_path {
            command.env("PATH", path);
        }
        Self::start_command(command)
    }

    fn start_command(mut command: Command) -> AppResult<Self> {
        let executable = command.get_program().to_string_lossy().into_owned();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command.spawn().map_err(|error| {
            AppError::Other(format!(
                "无法启动 Codex app-server（{executable}）：{error}；请确认已安装当前 Codex App 或 CLI"
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AppError::Other("Codex app-server 未提供 stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::Other("Codex app-server 未提供 stdout".into()))?;
        let (sender, stdout_lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });

        let mut server = Self {
            child,
            stdin: Some(stdin),
            stdout_lines,
            next_request_id: 1,
            native_version: None,
        };
        let initialized = server.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "cc_sessions",
                    "title": "CC Sessions",
                    "version": env!("CARGO_PKG_VERSION")
                },
                // Some releases gate fork/resume.excludeTurns behind this opt-in.
                "capabilities": { "experimentalApi": true }
            }),
        )?;
        server.native_version = initialized
            .get("userAgent")
            .and_then(Value::as_str)
            // The originator may contain spaces (e.g. "Codex Desktop").
            // Split off the product name before reading the version token.
            .and_then(|agent| agent.split_once('/'))
            .and_then(|(_, suffix)| suffix.split_whitespace().next())
            .map(str::to_owned);
        server.notify("initialized", json!({}))?;
        Ok(server)
    }

    pub(crate) fn fork_thread_for_provider(
        &mut self,
        thread_id: &str,
        model_provider: &str,
    ) -> AppResult<ForkedThread> {
        self.fork_thread(thread_id, model_provider, true)
    }

    /// `exclude_turns=false` 时官方会把源会话全部对话一并派生（对应“完整 Fork”）。
    pub(crate) fn fork_thread(
        &mut self,
        thread_id: &str,
        model_provider: &str,
        exclude_turns: bool,
    ) -> AppResult<ForkedThread> {
        let result = self.request(
            "thread/fork",
            json!({
                "threadId": thread_id,
                "modelProvider": model_provider,
                "excludeTurns": exclude_turns
            }),
        )?;
        parse_fork_result(&result)
    }

    pub(crate) fn delete_thread(&mut self, thread_id: &str) -> AppResult<()> {
        self.request("thread/delete", json!({"threadId": thread_id}))?;
        Ok(())
    }

    pub(crate) fn read_thread(&mut self, thread_id: &str) -> AppResult<ForkedThread> {
        let result = self.request("thread/read", json!({"threadId": thread_id}))?;
        parse_thread_result(&result, "thread/read")
    }

    pub(crate) fn resume_for_provider(
        &mut self,
        thread_id: &str,
        provider: &str,
    ) -> AppResult<ForkedThread> {
        // Let Core preserve the thread's cwd, permissions, history and logical identity.
        // No turn/start and no resident routing process are needed for this operation.
        let result = self.request(
            "thread/resume",
            json!({
                "threadId": thread_id, "modelProvider": provider, "excludeTurns": true
            }),
        )?;
        parse_thread_result(&result, "thread/resume")
    }

    pub(crate) fn set_thread_name(&mut self, thread_id: &str, name: &str) -> AppResult<()> {
        self.request(
            "thread/name/set",
            json!({"threadId": thread_id, "name": name}),
        )?;
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Value) -> AppResult<()> {
        self.write_message(&json!({"method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value) -> AppResult<Value> {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.write_message(&json!({
            "method": method,
            "id": request_id,
            "params": params
        }))?;

        let deadline = Instant::now() + RPC_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AppError::Other(format!(
                    "Codex app-server {method} 请求超时"
                )));
            }
            let line = match self.stdout_lines.recv_timeout(remaining) {
                Ok(Ok(line)) => line,
                Ok(Err(error)) => return Err(error.into()),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(AppError::Other(format!(
                        "Codex app-server {method} 请求超时"
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self.child.try_wait().ok().flatten();
                    return Err(AppError::Other(format!(
                        "Codex app-server 在 {method} 响应前退出（状态 {status:?}）"
                    )));
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let response: Value = serde_json::from_str(&line).map_err(|error| {
                AppError::Other(format!("Codex app-server 返回了无效 JSON：{error}"))
            })?;
            if response.get("id").and_then(Value::as_u64) != Some(request_id) {
                continue;
            }
            if let Some(error) = response.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                if method == "thread/resume"
                    && error["code"].as_i64() == Some(-32600)
                    && error["data"]["type"] == "modelProviderMismatch"
                {
                    if let (Some(saved), Some(current)) = (
                        error["data"]["modelProvider"].as_str(),
                        error["data"]["currentModelProvider"].as_str(),
                    ) {
                        return Err(AppError::NativeProviderMismatch {
                            method: method.into(),
                            message: message.into(),
                            native_version: self.native_version.clone(),
                            model_provider: saved.into(),
                            current_model_provider: current.into(),
                        });
                    }
                }
                return Err(AppError::Other(format!(
                    "Codex app-server {method} 失败：{message}"
                )));
            }
            return response.get("result").cloned().ok_or_else(|| {
                AppError::Other(format!("Codex app-server {method} 响应缺少 result"))
            });
        }
    }

    fn write_message(&mut self, message: &Value) -> AppResult<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| AppError::Other("Codex app-server stdin 已关闭".into()))?;
        serde_json::to_writer(&mut *stdin, message)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }
}

/// Access to a WSL home through UNC does not make its Linux paths usable by
/// Windows Codex. Even starting app-server may update its database, so reject
/// this before looking up or spawning the host executable.
fn validate_native_codex_home(codex_dir: &Path) -> AppResult<()> {
    if crate::paths::is_wsl_unc_path(codex_dir) {
        return Err(AppError::Path(
            "不能通过 WSL UNC 路径启动本机 Codex app-server；请在该 WSL 发行版内运行 cc-sessions 和 Codex，并使用 Linux 格式的 CODEX_HOME 路径后再迁移、Fork 或恢复会话。尚未启动本机 Codex。".into(),
        ));
    }
    Ok(())
}

fn sqlite_home_override(sqlite_dir: &Path) -> String {
    format!(
        "sqlite_home={}",
        toml::Value::String(sqlite_dir.to_string_lossy().into_owned())
    )
}

pub(crate) fn validate_native_thread_cwd(cwd: &str) -> AppResult<()> {
    validate_native_thread_cwd_for_platform(cwd, cfg!(windows))
}

fn validate_native_thread_cwd_for_platform(cwd: &str, windows: bool) -> AppResult<()> {
    let cwd = crate::paths::strip_verbatim(cwd);
    // A forward-slash UNC path is a Windows network path, not a Linux root.
    let linux_absolute = cwd.starts_with('/') && !cwd.starts_with("//");
    if windows && (linux_absolute || crate::paths::is_wsl_unc_path(Path::new(&cwd))) {
        return Err(AppError::Path(
            "会话使用 Linux/WSL 工作目录，不能使用 Windows Codex 迁移、Fork 或恢复；请在原 WSL 发行版内运行 cc-sessions 和 Codex。已阻止本次原生操作，未改写会话路径。".into(),
        ));
    }
    Ok(())
}

impl Drop for CodexAppServer {
    fn drop(&mut self) {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_fork_result(result: &Value) -> AppResult<ForkedThread> {
    parse_thread_result(result, "thread/fork")
}

fn parse_thread_result(result: &Value, method: &str) -> AppResult<ForkedThread> {
    let thread = result
        .get("thread")
        .and_then(Value::as_object)
        .ok_or_else(|| AppError::Other(format!("Codex {method} 响应缺少 thread")))?;
    let id = thread
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| AppError::Other(format!("Codex {method} 响应缺少会话 ID")))?;
    let path = thread
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let model_provider = result
        .get("modelProvider")
        .or_else(|| thread.get("modelProvider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(str::to_string);
    Ok(ForkedThread {
        id: id.to_string(),
        path,
        model_provider,
    })
}

fn resolve_codex_executable(search_path: Option<&OsStr>) -> PathBuf {
    let candidates: &[&str] = if cfg!(windows) {
        &["codex.exe", "codex.cmd"]
    } else {
        &["codex"]
    };
    if let Some(path) = search_path.and_then(|paths| {
        std::env::split_paths(paths).find_map(|directory| {
            candidates
                .iter()
                .map(|name| directory.join(name))
                .find(|candidate| candidate.is_file())
        })
    }) {
        return path;
    }
    #[cfg(windows)]
    if let Some(path) = windows_desktop_codex_executable() {
        return path;
    }
    PathBuf::from(candidates[0])
}

#[cfg(not(windows))]
fn merge_search_paths(inherited: Option<&OsStr>, login: Option<&OsStr>) -> Option<OsString> {
    let Some(login) = login.filter(|path| !path.is_empty()) else {
        return inherited.map(OsStr::to_os_string);
    };
    // Keep an explicitly supplied PATH ahead of the shell's extra directories.
    let directories = inherited
        .into_iter()
        .chain(std::iter::once(login))
        .flat_map(std::env::split_paths);
    std::env::join_paths(directories)
        .ok()
        .or_else(|| inherited.map(OsStr::to_os_string))
}

#[cfg(not(windows))]
fn login_shell_path(timeout: Duration) -> Option<OsString> {
    let shell = std::env::var_os("SHELL")
        .filter(|shell| Path::new(shell).is_absolute())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                OsString::from("/bin/zsh")
            } else {
                OsString::from("/bin/sh")
            }
        });
    login_shell_path_with(&shell, timeout)
}

#[cfg(not(windows))]
fn login_shell_path_with(shell: &OsStr, timeout: Duration) -> Option<OsString> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStringExt;

    let mut child = Command::new(shell)
        .args([
            "-lic",
            "/usr/bin/printenv PATH | /usr/bin/sed 's/^/CC_SESSIONS_LOGIN_PATH=/'",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = child.stdout.take()?;
                // A background process started by shell initialization may keep
                // stdout open after the shell exits. Read available bytes only.
                let flags = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_GETFL) };
                if flags < 0
                    || unsafe {
                        libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK)
                    } < 0
                {
                    return None;
                }
                let mut output = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(size) if output.len() + size <= 65_536 => {
                            output.extend_from_slice(&chunk[..size]);
                        }
                        Ok(_) => return None,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => return None,
                    }
                }
                return output
                    .split(|byte| *byte == b'\n')
                    .filter_map(|line| line.strip_prefix(b"CC_SESSIONS_LOGIN_PATH="))
                    .filter(|path| !path.is_empty())
                    .last()
                    .map(|path| OsString::from_vec(path.to_vec()));
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(windows)]
fn windows_desktop_codex_executable() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
        .join("OpenAI")
        .join("Codex")
        .join("bin");
    let mut candidates = Vec::new();
    let direct = root.join("codex.exe");
    if direct.is_file() {
        candidates.push(direct);
    }
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let candidate = entry.path().join("codex.exe");
        if candidate.is_file() {
            candidates.push(candidate);
        }
    }
    candidates.into_iter().max_by_key(|candidate| {
        std::fs::metadata(candidate)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_native_rejects_linux_and_wsl_thread_cwds() {
        for cwd in [
            "/home/alice/project",
            "/mnt/c/Users/alice/project",
            "/",
            r"\\wsl.localhost\Ubuntu\home\alice\project",
            r"\\wsl$\Debian\home\alice\project",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\alice\project",
            "//WSL.LOCALHOST/Ubuntu/home/alice/project",
        ] {
            let error = validate_native_thread_cwd_for_platform(cwd, true)
                .unwrap_err()
                .to_string();
            assert!(error.contains("原 WSL 发行版"), "{error}");
            assert!(error.contains("未改写会话路径"), "{error}");
        }
    }

    #[test]
    fn native_cwd_validation_preserves_host_paths() -> AppResult<()> {
        for cwd in [
            r"C:\Users\alice\project",
            "C:/Users/alice/project",
            r"\\?\C:\Users\alice\project",
            r"\\server\share\project",
            "//server/share/project",
        ] {
            validate_native_thread_cwd_for_platform(cwd, true)?;
        }
        for cwd in ["/home/alice/project", "/mnt/c/Users/alice/project", "/"] {
            validate_native_thread_cwd_for_platform(cwd, false)?;
        }
        Ok(())
    }

    #[test]
    fn sqlite_home_override_round_trips_paths_as_toml_strings() {
        for path in [
            "/home/alice/.codex",
            "/home/alice/database with spaces/数据库",
            "/tmp/quoted\"path\nnew-line",
            r"C:\Users\alice\Codex Data",
            r"\\server\share\Codex Data",
        ] {
            let assignment = sqlite_home_override(Path::new(path));
            let parsed: toml::Table = toml::from_str(&assignment).unwrap();
            assert_eq!(parsed["sqlite_home"].as_str(), Some(path));
        }
    }

    #[test]
    fn native_start_rejects_wsl_homes_before_spawning_codex() {
        for home in [
            r"\\wsl.localhost\Ubuntu\home\alice\.codex",
            r"\\wsl$\Debian\home\alice\.codex",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\alice\.codex",
            "//WSL.LOCALHOST/Ubuntu/home/alice/.codex",
        ] {
            // Exercise the public start path without relying on an installed CLI.
            let error = match CodexAppServer::start(Path::new(home)) {
                Ok(_) => panic!("WSL home must not launch host Codex: {home}"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("WSL"), "{error}");
            assert!(error.contains("CODEX_HOME"), "{error}");
            assert!(error.contains("尚未启动"), "{error}");
        }
    }

    #[test]
    fn native_home_validation_preserves_local_and_non_wsl_network_homes() -> AppResult<()> {
        for home in [
            "/home/alice/.codex",
            r"C:\Users\alice\.codex",
            r"\\server\share\.codex",
        ] {
            validate_native_codex_home(Path::new(home))?;
        }
        Ok(())
    }

    #[cfg(not(windows))]
    use std::fs;

    #[cfg(not(windows))]
    #[test]
    fn gui_path_finds_codex_and_its_node_interpreter() -> AppResult<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "cc sessions codex path {}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let codex_bin = root.join("codex-bin");
        let node_bin = root.join("node-bin");
        let narrow_bin = root.join("narrow-bin");
        for directory in [&codex_bin, &node_bin, &narrow_bin] {
            fs::create_dir_all(directory)?;
        }
        let codex = codex_bin.join("codex");
        let node = node_bin.join("node");
        let shell = root.join("login-shell");
        fs::write(&codex, "#!/usr/bin/env node\n")?;
        fs::write(&node, "#!/bin/sh\nprintf 'app-server started\\n'\n")?;
        fs::write(
            &shell,
            "#!/bin/sh\nroot=$(cd \"$(dirname \"$0\")\" && pwd)\nprintf 'shell greeting\\nCC_SESSIONS_LOGIN_PATH=%s\\nshell goodbye\\n' \"$root/codex-bin:$root/node-bin\"\n",
        )?;
        for executable in [&codex, &node, &shell] {
            fs::set_permissions(executable, fs::Permissions::from_mode(0o755))?;
        }

        let login_path = login_shell_path_with(shell.as_os_str(), Duration::from_secs(1))
            .expect("login shell PATH");
        assert_eq!(
            resolve_codex_executable(Some(narrow_bin.as_os_str())),
            PathBuf::from("codex")
        );
        for inherited in [narrow_bin.as_os_str(), codex_bin.as_os_str()] {
            let search_path =
                merge_search_paths(Some(inherited), Some(&login_path)).expect("combined PATH");
            assert_eq!(
                std::env::split_paths(&search_path).next().as_deref(),
                Some(Path::new(inherited))
            );
            assert_eq!(resolve_codex_executable(Some(&search_path)), codex);
            let output = Command::new(&codex)
                .args(["app-server", "--stdio"])
                .env("PATH", search_path)
                .output()?;
            assert!(output.status.success());
            assert_eq!(output.stdout, b"app-server started\n");
        }
        assert_eq!(
            merge_search_paths(Some(narrow_bin.as_os_str()), None),
            Some(narrow_bin.as_os_str().to_os_string())
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn login_shell_probe_failure_preserves_inherited_path() -> AppResult<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "cc-sessions-shell-probe-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&root)?;
        let shell = root.join("shell");
        assert!(login_shell_path_with(shell.as_os_str(), Duration::from_millis(50)).is_none());
        for script in [
            "#!/bin/sh\nprintf 'shell greeting\\n'\n",
            "#!/bin/sh\nexit 1\n",
            "#!/bin/sh\nexec /bin/sleep 2\n",
        ] {
            fs::write(&shell, script)?;
            fs::set_permissions(&shell, fs::Permissions::from_mode(0o755))?;
            let login = login_shell_path_with(shell.as_os_str(), Duration::from_millis(50));
            assert!(login.is_none());
            let inherited = OsStr::new("/usr/bin:/bin");
            assert_eq!(
                merge_search_paths(Some(inherited), login.as_deref()),
                Some(inherited.to_os_string())
            );
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn negotiates_experimental_capability_before_fork_and_resume() -> AppResult<()> {
        // Exercise the actual stdio initialization and requests against a capability-gated peer.
        // Node is also required by the frontend build and is installed in the CI test jobs.
        let mut command = Command::new("node");
        command.args([
            "--input-type=commonjs",
            "-e",
            r#"
const readline = require('node:readline');
let experimentalApi = false, initialized = false;
readline.createInterface({ input: process.stdin }).on('line', line => {
    const { id, method, params } = JSON.parse(line);
    const reply = value => process.stdout.write(JSON.stringify({ id, ...value }) + '\n');
    if (method === 'initialize') {
        experimentalApi = params.capabilities?.experimentalApi === true;
        reply({ result: { userAgent: 'capability-gated-fixture' } });
    } else if (method === 'initialized') {
        initialized = true;
    } else if (!initialized) {
        reply({ error: { code: -32002, message: 'Not initialized' } });
    } else if (['thread/fork', 'thread/resume'].includes(method)) {
        if (!experimentalApi && Object.hasOwn(params, 'excludeTurns')) {
            reply({ error: { code: -32600, message: method + '.excludeTurns requires experimentalApi capability' } });
        } else {
            const threadId = method === 'thread/resume' ? params.threadId : (params.excludeTurns ? 'fork-metadata' : 'fork-full');
            reply({ result: { thread: { id: threadId, modelProvider: params.modelProvider } } });
        }
    } else {
        reply({ error: { code: -32601, message: 'Unknown method' } });
    }
});
"#,
        ]);
        let mut server = CodexAppServer::start_command(command)?;
        let fork = server.fork_thread_for_provider("source-thread", "openai")?;
        assert_eq!(fork.id, "fork-metadata");
        assert_eq!(fork.model_provider.as_deref(), Some("openai"));
        assert_eq!(
            server.fork_thread("source-thread", "custom", false)?.id,
            "fork-full"
        );
        let resumed = server.resume_for_provider("source-thread", "custom")?;
        assert_eq!(resumed.id, "source-thread");
        assert_eq!(resumed.model_provider.as_deref(), Some("custom"));
        Ok(())
    }

    #[test]
    fn preserves_only_structured_resume_routing_errors() -> AppResult<()> {
        for (agent, kind, code, current, structured, version) in [
            (
                "cc_sessions/0.167.1 (test)",
                "modelProviderMismatch",
                -32600,
                true,
                true,
                Some("0.167.1"),
            ),
            (
                "Codex Desktop/0.167.1 (Ubuntu 26.4.0; x86_64) xterm-256color (cc_sessions; 0.7.4)",
                "modelProviderMismatch",
                -32600,
                true,
                true,
                Some("0.167.1"),
            ),
            (
                "Codex Desktop/0.167.0-alpha.4.1 (Ubuntu 26.4.0; x86_64)",
                "modelProviderMismatch",
                -32600,
                true,
                true,
                Some("0.167.0-alpha.4.1"),
            ),
            (
                "cc_sessions/0.168.0 (test)",
                "modelProviderMismatch",
                -32600,
                true,
                true,
                Some("0.168.0"),
            ),
            (
                "unknown-agent",
                "modelProviderMismatch",
                -32600,
                true,
                true,
                None,
            ),
            (
                "cc_sessions/0.167.1 (test)",
                "modelProviderPolicyConflict",
                -32600,
                true,
                false,
                None,
            ),
            (
                "cc_sessions/0.167.1 (test)",
                "modelProviderMismatch",
                -32603,
                true,
                false,
                None,
            ),
            (
                "cc_sessions/0.167.1 (test)",
                "modelProviderMismatch",
                -32600,
                false,
                false,
                None,
            ),
            ("cc_sessions/0.167.1 (test)", "", -32600, true, false, None),
        ] {
            let mut data = json!({"type":kind, "modelProvider":"source"});
            if current {
                data["currentModelProvider"] = json!("target");
            }
            let reply = json!({"code":code, "message":"modelProviderMismatch text is not evidence", "data":data});
            let mut command = Command::new("node");
            command
                .env("FIXTURE_AGENT", agent)
                .env("FIXTURE_ERROR", reply.to_string())
                .args([
                    "--input-type=commonjs",
                    "-e",
                    r#"
const readline = require('node:readline');
readline.createInterface({ input: process.stdin }).on('line', line => {
    const { id, method } = JSON.parse(line);
    if (id === undefined) return;
    const reply = method === 'initialize'
        ? { result: { userAgent: process.env.FIXTURE_AGENT } }
        : { error: JSON.parse(process.env.FIXTURE_ERROR) };
    process.stdout.write(JSON.stringify({ id, ...reply }) + '\n');
});
"#,
                ]);
            let mut server = CodexAppServer::start_command(command)?;
            let error = server.resume_for_provider("thread", "target").unwrap_err();
            if structured {
                match error {
                    AppError::NativeProviderMismatch {
                        native_version,
                        model_provider,
                        current_model_provider,
                        ..
                    } => {
                        assert_eq!(native_version.as_deref(), version);
                        assert_eq!(model_provider, "source");
                        assert_eq!(current_model_provider, "target");
                    }
                    other => panic!("expected structured routing error, got {other}"),
                }
            } else {
                assert!(matches!(error, AppError::Other(_)));
            }
            // Identical data on another RPC must not authorize migration.
            assert!(matches!(
                server.fork_thread_for_provider("thread", "target"),
                Err(AppError::Other(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn parses_official_fork_response() -> AppResult<()> {
        let result = json!({
            "thread": {
                "id": "new-thread",
                "path": r"C:\Users\me\.codex\sessions\rollout-new-thread.jsonl",
                "modelProvider": "custom"
            },
            "modelProvider": "custom"
        });
        let fork = parse_fork_result(&result)?;
        assert_eq!(fork.id, "new-thread");
        assert_eq!(
            fork.path.as_deref(),
            Some(Path::new(
                r"C:\Users\me\.codex\sessions\rollout-new-thread.jsonl"
            ))
        );
        assert_eq!(fork.model_provider.as_deref(), Some("custom"));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_lookup_supports_codex_cmd_and_prefers_codex_exe() -> AppResult<()> {
        let root = std::env::temp_dir().join(format!(
            "cc-sessions-codex-cmd-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let cmd_only = root.join("cmd-only");
        let both = root.join("both");
        std::fs::create_dir_all(&cmd_only)?;
        std::fs::create_dir_all(&both)?;

        let cmd_path = cmd_only.join("codex.cmd");
        std::fs::write(&cmd_path, "@echo off\r\n")?;
        assert_eq!(
            resolve_codex_executable(Some(cmd_only.as_os_str())),
            cmd_path
        );

        let exe_path = both.join("codex.exe");
        std::fs::write(&exe_path, b"")?;
        std::fs::write(both.join("codex.cmd"), "@echo off\r\n")?;
        assert_eq!(resolve_codex_executable(Some(both.as_os_str())), exe_path);

        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
