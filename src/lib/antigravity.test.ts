import assert from "node:assert/strict";
import test from "node:test";
import {
  antigravityBrainDir,
  antigravityDisplayPath,
  antigravityParentId,
  antigravityStoreKind,
  parseAntigravityLocator,
} from "./antigravity";

function encodeLocator(payload: Record<string, unknown>): string {
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  const b64 = btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
  return `antigravity:${b64}`;
}

test("parseAntigravityLocator decodes UTF-8 base64url locators and extracts display/brain paths", () => {
  const locator = encodeLocator({
    store: "app",
    root: "C:\\Users\\测试用户\\.gemini\\antigravity",
    transcript: "C:\\Users\\测试用户\\.gemini\\antigravity\\brain\\sess-1\\transcript_full.jsonl",
    session: "sess-1",
  });
  const parsed = parseAntigravityLocator(locator);
  assert.deepEqual(parsed, {
    store: "app",
    root: "C:\\Users\\测试用户\\.gemini\\antigravity",
    transcript: "C:\\Users\\测试用户\\.gemini\\antigravity\\brain\\sess-1\\transcript_full.jsonl",
    session: "sess-1",
  });
  assert.equal(
    antigravityDisplayPath(locator),
    "C:\\Users\\测试用户\\.gemini\\antigravity\\brain\\sess-1\\transcript_full.jsonl",
  );
  assert.equal(
    antigravityBrainDir(locator),
    "C:\\Users\\测试用户\\.gemini\\antigravity\\brain\\sess-1",
  );
});

test("parseAntigravityLocator handles fallback brain dir from transcript and rejects invalid locators", () => {
  const transcriptOnly = encodeLocator({
    store: "cli",
    transcript: "/home/dev/.gemini/antigravity/brain/conv-42/.system_generated/logs/transcript.jsonl",
  });
  assert.equal(antigravityBrainDir(transcriptOnly), "/home/dev/.gemini/antigravity/brain/conv-42");
  assert.equal(parseAntigravityLocator("/plain/path.jsonl"), null);
  assert.equal(parseAntigravityLocator("antigravity:not-valid-base64!!!"), null);
  assert.equal(antigravityDisplayPath("/plain/path.jsonl"), "/plain/path.jsonl");
});

test("antigravityStoreKind and antigravityParentId resolve store origin and subagent parents", () => {
  const cliLocator = encodeLocator({ store: "cli", root: "/ag", session: "child-1" });
  assert.equal(
    antigravityStoreKind({ provider: "antigravity", source: "app", rollout_path: cliLocator }),
    "app",
  );
  assert.equal(
    antigravityStoreKind({ provider: "antigravity", source: "parent:root-1", rollout_path: cliLocator }),
    "cli",
  );
  assert.equal(
    antigravityStoreKind({ provider: "codex", source: "cli", rollout_path: cliLocator }),
    null,
  );
  assert.equal(antigravityParentId("parent:root-123"), "root-123");
  assert.equal(antigravityParentId("cli"), null);
  assert.equal(antigravityParentId(null), null);
});
