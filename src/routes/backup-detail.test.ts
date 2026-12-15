import assert from "node:assert/strict";
import test from "node:test";
import { register } from "node:module";
register(`data:text/javascript,${encodeURIComponent(`
  export async function load(url, context, nextLoad) {
    return url.endsWith(".css") ? { format: "module", source: "", shortCircuit: true } : nextLoad(url, context);
  }
`)}`, import.meta.url);
const { toSessionSummary } = await import("./backup-detail");
import type { ManifestSession } from "@/lib/api";

test("an Antigravity backup cannot be resumed directly from its snapshot", () => {
  const session: ManifestSession = {
    provider: "antigravity", id: "fixture", rollout_relpath: "antigravity/sessions/fixture.json",
    source_relpath: null, sidecar_relpath: null, title: "Backup", cwd: "/project", created_at: 1,
    updated_at: 2, tokens_used: 0, model: null, bytes_rollout: 100, logs_count: 0,
    history_rows: 0, sha256_rollout: "",
  };
  const preview = toSessionSummary(session, "/backup", "antigravity");
  assert.equal(preview.rollout_path, "/backup/antigravity/sessions/fixture.json");
  assert.equal(preview.resume_command, "");
});
