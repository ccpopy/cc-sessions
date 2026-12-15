import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { JSDOM } from "jsdom";

const dom = new JSDOM("<div id='root'></div>", { url: "http://localhost", pretendToBeVisual: true });
class ResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
Object.assign(globalThis, {
  window: dom.window, document: dom.window.document, HTMLElement: dom.window.HTMLElement,
  Node: dom.window.Node, NodeFilter: dom.window.NodeFilter, MutationObserver: dom.window.MutationObserver,
  CustomEvent: dom.window.CustomEvent, getComputedStyle: dom.window.getComputedStyle,
  HTMLInputElement: dom.window.HTMLInputElement, ResizeObserver, IS_REACT_ACT_ENVIRONMENT: true,
});
Object.assign(dom.window, { ResizeObserver });
const React = await import("react");
const { act } = React;
const { createRoot } = await import("react-dom/client");
const { SettingsSheet } = await import("./SettingsSheet");
const { TooltipProvider } = await import("./ui/tooltip");
const { api } = await import("../lib/api");
const { useSettings } = await import("../stores/settings");
import type { AppUpdateInfo, Settings } from "../lib/api";

const initial: Settings = {
  codex_dir: "codex", codex_sqlite_dir: "", claude_dir: "claude", opencode_dir: "opencode", cursor_dir: "cursor", antigravity_dir: "antigravity", antigravity_app_dir: "",
  backup_dir: "backup", open_command: "", refresh_interval_ms: 1000,
  preview_only_messages: true, preview_collapse_process: true,
  update_network: { proxy_url: "", download_mirror: "" },
};
const available: AppUpdateInfo = {
  current_version: "0.6.12", latest_version: "9.0.0", html_url: "https://github.com/ccpopy/cc-sessions/releases",
  available: true, can_auto_install: true, install_mode: "portable", install_dir: "test-only",
  asset_name: "test.exe", message: null,
  release_notes: "## 更新日志\n\n- 新增 Antigravity 会话备份与迁移\n- 优化更新弹窗展示",
  published_at: "2026-12-15T06:00:00Z",
};

test.after(() => dom.window.close());

async function mount(t: TestContext, desktop = true, settings = initial) {
  if (desktop) window.__TAURI_INTERNALS__ = {};
  else delete window.__TAURI_INTERNALS__;
  useSettings.setState({ settings: structuredClone(settings), loading: false, error: null });
  t.mock.method(api, "appVersion", async () => "0.6.12");
  for (const name of [
    "validateCodexDir",
    "validateClaudeDir",
    "validateOpenCodeDir",
    "validateCursorDir",
    "validateAntigravityDir",
  ] as const) {
    t.mock.method(api, name, async () => ({ valid: true, has_state_db: true, has_sessions: true, threads_count: 0 }));
  }
  t.mock.method(api, "inspectCodexSqliteStatus", async () => ({
    active_dir: null,
    source: "auto_root",
    ambiguous: false,
    dual_detected: false,
    candidates: [],
  }));
  const root = createRoot(document.getElementById("root")!);
  await act(async () => {
    root.render(<TooltipProvider><SettingsSheet trigger={<button>打开设置</button>} /></TooltipProvider>);
  });
  await act(async () => button("打开设置").click());
  return root;
}

function button(label: string) {
  const element = [...document.querySelectorAll("button")].find((item) => item.textContent?.trim() === label);
  assert.ok(element, `missing button: ${label}`);
  return element;
}

function input(label: string) {
  const element = document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`);
  assert.ok(element, `missing input: ${label}`);
  return element;
}

async function fill(label: string, value: string) {
  await act(async () => {
    const element = input(label);
    Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype, "value")!.set!.call(element, value);
    element.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  });
}

test("mutually exclusive update network modes send active setting and open release dialog on available update", async (t) => {
  const checks: unknown[] = [];
  const installs: unknown[] = [];
  let completeCheck!: (info: AppUpdateInfo) => void;
  t.mock.method(api, "checkAppUpdate", async (network?: unknown) => {
    checks.push(network);
    return new Promise<AppUpdateInfo>((resolve) => { completeCheck = resolve; });
  });
  t.mock.method(api, "installAppUpdate", async (network?: unknown) => { installs.push(network); });
  const root = await mount(t);
  try {
    await fill("Codex 目录", "unsaved-codex");
    // 先验证「直连 GitHub」：隐藏两个输入框且均发送空字符串
    await act(async () => button("直连 GitHub").click());
    assert.equal(document.querySelector('input[aria-label="更新代理地址"]') === null, true);
    assert.equal(document.querySelector('input[aria-label="下载加速地址"]') === null, true);
    await act(async () => button("检查更新").click());
    const directNetwork = { proxy_url: "", download_mirror: "" };
    assert.deepEqual(checks[0], directNetwork);
    await act(async () => completeCheck({ ...available, available: false }));

    // 切换为「代理服务器」：只发送 proxy_url，不展示下载加速输入框
    await act(async () => button("代理服务器").click());
    assert.equal(document.querySelector('input[aria-label="下载加速地址"]') === null, true);
    await fill("更新代理地址", " http://127.0.0.1:7890 ");
    await act(async () => button("检查更新").click());
    const proxyNetwork = { proxy_url: "http://127.0.0.1:7890", download_mirror: "" };
    assert.deepEqual(checks[1], proxyNetwork);
    assert.equal(input("更新代理地址").disabled, true);
    assert.equal(input("Codex 目录").value, "unsaved-codex");
    assert.deepEqual(useSettings.getState().settings, initial);
    await act(async () => completeCheck(available));
    // 有新版本自动弹出说明弹窗，带 Release 说明与下载并安装按钮
    assert.ok(document.body.textContent?.includes("新增 Antigravity 会话备份与迁移"));
    assert.ok(button("下载并安装"));
    // 点取消后可通过设置内「查看更新」再次打开弹窗
    await act(async () => button("取消").click());
    assert.ok(!document.body.textContent?.includes("新增 Antigravity 会话备份与迁移"));
    await act(async () => button("查看更新").click());
    assert.ok(document.body.textContent?.includes("新增 Antigravity 会话备份与迁移"));
    await act(async () => button("下载并安装").click());
    assert.deepEqual(installs, [proxyNetwork]);
  } finally { await act(async () => root.unmount()); }
});

test("network preferences persist cleanly across modes and a failed check can be retried", async (t) => {
  let saved = structuredClone(initial);
  let attempts = 0;
  t.mock.method(api, "saveSettings", async (settings: Settings) => { saved = structuredClone(settings); });
  t.mock.method(api, "getSettings", async () => structuredClone(saved));
  t.mock.method(api, "checkAppUpdate", async () => {
    if (++attempts === 1) throw new Error("更新代理连接失败");
    return available;
  });
  const root = await mount(t);
  try {
    await act(async () => button("代理服务器").click());
    await fill("更新代理地址", "socks5h://127.0.0.1:1080");
    await act(async () => button("保存设置").click());
    assert.deepEqual(saved.update_network, {
      proxy_url: "socks5h://127.0.0.1:1080", download_mirror: "",
    });
    await act(async () => button("检查更新").click());
    assert.ok(document.body.textContent?.includes("更新代理连接失败"));
    assert.equal(input("更新代理地址").disabled, false);
    await act(async () => button("检查更新").click());
    assert.ok(button("下载并安装"));
    await act(async () => button("取消").click());
    await act(async () => button("下载加速").click());
    assert.ok(!document.body.textContent?.includes("有新版本"));
  } finally { await act(async () => root.unmount()); }
});

test("missing mirror defaults to ghproxy and saved custom, proxy, or direct modes survive reload", async (t) => {
  let saved = structuredClone(initial);
  Reflect.deleteProperty(saved, "update_network");
  t.mock.method(api, "saveSettings", async (settings: Settings) => { saved = structuredClone(settings); });
  t.mock.method(api, "getSettings", async () => structuredClone(saved));
  const root = await mount(t, true, saved);
  try {
    assert.equal(input("下载加速地址").value, "https://ghproxy.net/");
    await fill("下载加速地址", "https://mirror.example/gh/");
    await act(async () => button("保存设置").click());
    await act(async () => useSettings.getState().load());
    assert.deepEqual(saved.update_network, { proxy_url: "", download_mirror: "https://mirror.example/gh/" });
    assert.equal(input("下载加速地址").value, "https://mirror.example/gh/");

    await act(async () => button("直连 GitHub").click());
    await act(async () => button("保存设置").click());
    await act(async () => useSettings.getState().load());
    assert.deepEqual(saved.update_network, { proxy_url: "", download_mirror: "" });
    assert.equal(document.querySelector('input[aria-label="下载加速地址"]') === null, true);
    assert.equal(document.querySelector('input[aria-label="更新代理地址"]') === null, true);
  } finally { await act(async () => root.unmount()); }
});

test("Web UI does not offer desktop-only network mode settings", async (t) => {
  const root = await mount(t, false);
  try {
    assert.equal(document.querySelector('[role="radiogroup"][aria-label="更新网络方式"]') === null, true);
    assert.equal(document.querySelector('input[aria-label="更新代理地址"]') === null, true);
    assert.equal(document.querySelector('input[aria-label="下载加速地址"]') === null, true);
  } finally { await act(async () => root.unmount()); }
});

test("Antigravity app directory saves trimmed path and clearing resets validation", async (t) => {
  let saved = structuredClone(initial);
  const validated: string[] = [];
  t.mock.method(api, "saveSettings", async (settings: Settings) => { saved = structuredClone(settings); });
  t.mock.method(api, "getSettings", async () => structuredClone(saved));
  const root = await mount(t);
  t.mock.method(api, "validateAntigravityDir", async (path: string) => {
    validated.push(path);
    return { valid: true, has_state_db: false, has_sessions: true, threads_count: path === "D:\\ag-app" ? 7 : 2 };
  });
  try {
    await fill("Antigravity 桌面端目录（可选）", "  D:\\ag-app  ");
    await act(async () => { await new Promise((r) => setTimeout(r, 320)); });
    assert.ok(validated.includes("D:\\ag-app"));
    assert.ok(document.body.textContent?.includes("有效 · 7 个会话"));
    await act(async () => button("保存设置").click());
    assert.equal(saved.antigravity_app_dir, "D:\\ag-app");
    await fill("Antigravity 桌面端目录（可选）", "");
    await act(async () => { await new Promise((r) => setTimeout(r, 50)); });
    assert.equal(document.body.textContent?.includes("有效 · 7 个会话"), false);
  } finally { await act(async () => root.unmount()); }
});

test("empty proxy and mirror addresses cannot silently fall back to direct connections", async (t) => {
  const root = await mount(t);
  try {
    for (const [mode, field] of [["代理服务器", "更新代理地址"], ["下载加速", "下载加速地址"]]) {
      await act(async () => button(mode).click());
      await fill(field, "   ");
      assert.equal(button("检查更新").disabled, true);
      assert.equal(button("保存设置").disabled, true);
      assert.equal(input(field).getAttribute("aria-invalid"), "true");
    }
    await act(async () => button("直连 GitHub").click());
    assert.equal(button("检查更新").disabled, false);
    assert.equal(button("保存设置").disabled, false);
  } finally { await act(async () => root.unmount()); }
});
