import type { SessionSummary } from "./api.ts";

const LOCATOR_PREFIX = "antigravity:";

export type AntigravityLocator = {
  store: string;
  root: string;
  transcript: string;
  session: string;
};

export type AntigravityStoreKind = "cli" | "app";

function decodeBase64UrlUtf8(encoded: string): string | null {
  if (!encoded) return null;
  const normalized = encoded.replace(/-/g, "+").replace(/_/g, "/");
  const padding = normalized.length % 4 === 0 ? "" : "=".repeat(4 - (normalized.length % 4));
  try {
    const binary = atob(normalized + padding);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i);
    }
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

export function parseAntigravityLocator(locator: string | null | undefined): AntigravityLocator | null {
  if (!locator || !locator.startsWith(LOCATOR_PREFIX)) return null;
  const payload = decodeBase64UrlUtf8(locator.slice(LOCATOR_PREFIX.length).trim());
  if (!payload) return null;
  try {
    const parsed = JSON.parse(payload) as Record<string, unknown>;
    if (!parsed || typeof parsed !== "object") return null;
    const store = typeof parsed.store === "string" ? parsed.store : "";
    const root = typeof parsed.root === "string" ? parsed.root : "";
    const transcript = typeof parsed.transcript === "string" ? parsed.transcript : "";
    const session = typeof parsed.session === "string" ? parsed.session : "";
    if (!transcript && !root && !session) return null;
    return { store, root, transcript, session };
  } catch {
    return null;
  }
}

export function antigravityDisplayPath(rolloutPath: string): string {
  const parsed = parseAntigravityLocator(rolloutPath);
  return parsed?.transcript || rolloutPath;
}

export function antigravityBrainDir(rolloutPath: string): string | null {
  const parsed = parseAntigravityLocator(rolloutPath);
  if (!parsed) return null;
  if (parsed.root && parsed.session) {
    const sep = parsed.root.includes("\\") ? "\\" : "/";
    const base = parsed.root.replace(/[\\/]+$/, "");
    return `${base}${sep}brain${sep}${parsed.session}`;
  }
  if (parsed.transcript) {
    const match = parsed.transcript.match(/^(.*?[\\/]brain[\\/][^\\/]+)(?:[\\/]|$)/i);
    if (match?.[1]) return match[1];
  }
  return null;
}

export function antigravityParentId(source: string | null | undefined): string | null {
  const match = source?.trim().match(/^parent\s*:\s*(.+)$/i);
  const parentId = match?.[1]?.trim();
  return parentId || null;
}

export function antigravityStoreKind(
  session: Pick<SessionSummary, "provider" | "source" | "rollout_path">,
): AntigravityStoreKind | null {
  if (session.provider !== "antigravity") return null;
  const normalizedSource = session.source?.trim().toLowerCase();
  if (normalizedSource === "cli" || normalizedSource === "app") {
    return normalizedSource;
  }
  const locatorStore = parseAntigravityLocator(session.rollout_path)?.store.trim().toLowerCase();
  if (locatorStore === "cli" || locatorStore === "app") {
    return locatorStore;
  }
  return null;
}
