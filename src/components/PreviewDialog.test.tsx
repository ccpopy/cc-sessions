import assert from "node:assert/strict";
import test from "node:test";
import { JSDOM } from "jsdom";
import { register } from "node:module";
import type { PreviewEvent, SessionSummary } from "../lib/api";

register(`data:text/javascript,${encodeURIComponent(`
  export async function load(url, context, nextLoad) {
    return url.endsWith(".css") ? { format: "module", source: "", shortCircuit: true } : nextLoad(url, context);
  }
`)}`, import.meta.url);

const dom = new JSDOM("<div id='root'></div>", { url: "http://localhost", pretendToBeVisual: true });
class ResizeObserver {
  private static observers = new Set<ResizeObserver>();
  private targets = new Set<HTMLElement>();
  constructor(private callback: (entries: unknown[]) => void) { ResizeObserver.observers.add(this); }
  observe(target: HTMLElement) {
    this.targets.add(target);
    queueMicrotask(() => this.notify(target));
  }
  unobserve(target: HTMLElement) { this.targets.delete(target); }
  disconnect() { this.targets.clear(); ResizeObserver.observers.delete(this); }
  private notify(target: HTMLElement) {
    if (this.targets.has(target)) this.callback([{ target, borderBoxSize: [{ blockSize: target.offsetHeight, inlineSize: 800 }] }]);
  }
  static resize(target: HTMLElement) {
    for (const observer of this.observers) observer.notify(target);
  }
}
Object.assign(globalThis, {
  window: dom.window, document: dom.window.document, HTMLElement: dom.window.HTMLElement,
  Element: dom.window.Element, Node: dom.window.Node, NodeFilter: dom.window.NodeFilter,
  DocumentFragment: dom.window.DocumentFragment, MutationObserver: dom.window.MutationObserver,
  CustomEvent: dom.window.CustomEvent, getComputedStyle: dom.window.getComputedStyle,
  HTMLInputElement: dom.window.HTMLInputElement, ResizeObserver,
  requestAnimationFrame: dom.window.requestAnimationFrame.bind(dom.window),
  cancelAnimationFrame: dom.window.cancelAnimationFrame.bind(dom.window),
  IS_REACT_ACT_ENVIRONMENT: true,
});
Object.assign(dom.window, { ResizeObserver });
Object.defineProperties(dom.window.HTMLElement.prototype, {
  offsetHeight: { get() { return (this as HTMLElement).hasAttribute("data-index") ? 100 : 600; } },
  offsetWidth: { get() { return 800; } },
  clientHeight: { get() { return 600; } },
  scrollHeight: { get() {
    return Math.max(600, ...[...(this as HTMLElement).querySelectorAll<HTMLElement>("[style]")].map(node => Number.parseFloat(node.style.height) || 0));
  } },
});
dom.window.HTMLElement.prototype.getBoundingClientRect = function () {
  return { x: 0, y: 0, top: 0, left: 0, bottom: this.offsetHeight, right: 800, width: 800, height: this.offsetHeight, toJSON() {} };
};
dom.window.HTMLElement.prototype.scrollTo = function (options?: ScrollToOptions | number, _y?: number) {
  this.scrollTop = typeof options === "number" ? options : options?.top ?? this.scrollTop;
  queueMicrotask(() => this.dispatchEvent(new dom.window.Event("scroll")));
};
const React = await import("react");
const { act } = React;
const { createRoot } = await import("react-dom/client");
const { api } = await import("../lib/api");
const { PreviewDialog } = await import("./PreviewDialog");

test("preview keeps filling a short viewport after virtual rows are measured", async (t) => {
  const offsets: number[] = [];
  const events: PreviewEvent[] = Array.from({ length: 800 }, (_, index) => {
    const visible = index < 4 || index === 200 || (index >= 400 && index < 410);
    const role = visible ? "user" : "tool";
    return { index, role, timestamp: "", kind: role, text_summary: `autofill fixture ${index}`,
      raw: { type: role, uuid: `autofill-${index}`, message: { role, content: `autofill fixture ${index}` } } };
  });
  t.mock.method(api, "previewPage", async (...[, , offset, limit]: Parameters<typeof api.previewPage>) => {
    offsets.push(offset);
    return { events: events.slice(offset, offset + limit), capability: null };
  });
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length,
    prompts: events.filter(event => event.role === "user").map(event => ({
      index: event.index, offset: event.index, timestamp: "", text: event.text_summary,
      response: { text: "reply", timestamp: "" },
    })) }));
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={() => {}}
      session={null} customRolloutPath="synthetic-autofill" />));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 120)); });
    assert.deepEqual(offsets, [0, 200, 400], "short pages should fill the viewport without clicking or scrolling, then stop when it overflows");
  } finally {
    await act(async () => root.unmount());
  }
});

test("growing the preview viewport resumes paging without scrolling", async (t) => {
  const offsets: number[] = [];
  const events: PreviewEvent[] = Array.from({ length: 600 }, (_, index) => {
    const role = index < 10 || (index >= 200 && index < 206) ? "user" : "tool";
    return { index, role, timestamp: "", kind: role, text_summary: `resize fixture ${index}`,
      raw: { type: role, uuid: `resize-${index}`, message: { role, content: `resize fixture ${index}` } } };
  });
  t.mock.method(api, "previewPage", async (...[, , offset, limit]: Parameters<typeof api.previewPage>) => {
    offsets.push(offset);
    return { events: events.slice(offset, offset + limit), capability: null };
  });
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length,
    prompts: events.filter(event => event.role === "user").map(event => ({
      index: event.index, offset: event.index, timestamp: "", text: event.text_summary,
      response: { text: "reply", timestamp: "" },
    })) }));
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={() => {}}
      session={null} customRolloutPath="synthetic-resize" />));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 80)); });
    assert.deepEqual(offsets, [0], "initial content already fills the smaller viewport");
    const viewport = document.querySelector<HTMLElement>("[data-radix-scroll-area-viewport]")!;
    Object.defineProperties(viewport, {
      clientHeight: { configurable: true, get: () => 1400 },
      offsetHeight: { configurable: true, get: () => 1400 },
    });
    await act(async () => ResizeObserver.resize(viewport));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 80)); });
    assert.deepEqual(offsets, [0, 200], "resizing should fill the newly available space and stop at the next boundary");
  } finally {
    await act(async () => root.unmount());
  }
});

test("automatic preview paging stops after a read error", async (t) => {
  const offsets: number[] = [];
  const events: PreviewEvent[] = Array.from({ length: 200 }, (_, index) => ({
    index, role: "tool", timestamp: "", kind: "tool", text_summary: "hidden fixture",
    raw: { type: "tool", uuid: `read-error-${index}` },
  }));
  t.mock.method(api, "previewPage", async (...[, , offset]: Parameters<typeof api.previewPage>) => {
    offsets.push(offset);
    if (offset > 0) throw new Error("fixture read error");
    return { events, capability: null };
  });
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: 600, prompts: [] }));
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={() => {}}
      session={null} customRolloutPath="synthetic-read-error" />));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 120)); });
    assert.deepEqual(offsets, [0, 200]);
    assert.match(document.body.textContent ?? "", /fixture read error/);
  } finally {
    await act(async () => root.unmount());
  }
});

test("loaded long previews and timelines mount only nearby rows without indexing raw JSON until search", async (t) => {
  let serializations = 0;
  const events: PreviewEvent[] = Array.from({ length: 800 }, (_, index) => {
    const role = index % 2 === 0 ? "user" : "assistant";
    return { index, role, timestamp: "", kind: role, text_summary: `fixture ${index}`,
      raw: { type: role, uuid: `fixture-${index}`, message: { role, content: `fixture ${index}` },
        toJSON() { serializations++; return { text: `fixture ${index}` }; } } };
  });
  t.mock.method(api, "previewPage", async (...[, , offset, limit]: Parameters<typeof api.previewPage>) => ({ events: events.slice(offset, offset + limit), capability: null }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length, prompts: events.filter(e => e.role === "user").map(e => ({ index: e.index, offset: e.index, timestamp: "", text: e.text_summary, response: { text: "reply", timestamp: "" } })) }));
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => {
      root.render(<PreviewDialog open onOpenChange={() => {}} session={null} customRolloutPath="synthetic" initialJump={{ eventIndex: 798, eventOffset: 798, query: "" }} />);
    });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    const count = document.querySelectorAll("[data-event-index]").length;
    assert.ok(count > 0 && count < 50, `mounted ${count} messages`);
    assert.ok(document.querySelector('[data-event-index="798"]'), "tail target must be mounted before scrolling to it");
    assert.ok(document.querySelectorAll("[data-marker-index]").length < 100, "timeline rail must also be bounded");
    assert.equal(serializations, 0, "empty search must not stringify raw records");
  } finally {
    await act(async () => root.unmount());
  }
});

test("timeline tail stays selected when the viewport cannot align it with the scroll-spy threshold", async (t) => {
  const events: PreviewEvent[] = Array.from({ length: 6 }, (_, index) => {
    const role = index % 2 === 0 ? "user" : "assistant";
    return { index, role, timestamp: "", kind: role, text_summary: `tail fixture ${index}`,
      raw: { type: role, uuid: `tail-${index}`, message: { role, content: `tail fixture ${index}` } } };
  });
  t.mock.method(api, "previewPage", async (...[, , offset, limit]: Parameters<typeof api.previewPage>) => ({ events: events.slice(offset, offset + limit), capability: null }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length, prompts: events.filter(e => e.role === "user").map(e => ({ index: e.index, offset: e.index, timestamp: "", text: e.text_summary, response: { text: "reply", timestamp: "" } })) }));
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={() => {}} session={null} customRolloutPath="synthetic-tail" />));
    const viewport = document.querySelector<HTMLElement>("[data-radix-scroll-area-viewport]")!;
    assert.ok(viewport);
    Object.defineProperty(viewport, "scrollHeight", { configurable: true, get: () => 1100 });
    const positions = [0, 100, 280, 380, 900, 1000];
    t.mock.method(dom.window.HTMLElement.prototype, "getBoundingClientRect", function (this: HTMLElement) {
      const index = this.dataset.eventIndex;
      const top = index === undefined ? 0 : positions[Number(index)] - viewport.scrollTop;
      return { x: 0, y: top, top, left: 0, bottom: top + this.offsetHeight, right: 800, width: 800, height: this.offsetHeight, toJSON() {} };
    });
    t.mock.method(viewport, "scrollTo", (options?: ScrollToOptions | number) => {
      viewport.scrollTop = Math.max(0, Math.min(500, typeof options === "number" ? options : options?.top ?? viewport.scrollTop));
      queueMicrotask(() => viewport.dispatchEvent(new dom.window.Event("scroll")));
    });
    const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    const active = () => document.querySelector("[data-marker-index][aria-current='true']")?.getAttribute("aria-label");
    const clickPrompt = async (ordinal: number) => {
      await act(async () => document.querySelector<HTMLButtonElement>(`[aria-label="第 ${ordinal} 条用户提问"]`)!.click());
      await settle();
    };
    await clickPrompt(3);
    assert.equal(viewport.scrollTop, 500, "browser clamps the final prompt jump at the bottom");
    assert.equal(active(), "第 3 条用户提问", "scroll tracking must not replace the clicked tail with its predecessor");
    await clickPrompt(3);
    assert.equal(active(), "第 3 条用户提问", "repeated tail clicks stay selected");
    await act(async () => {
      viewport.dispatchEvent(new dom.window.WheelEvent("wheel", { deltaY: -400, bubbles: true }));
      viewport.scrollTo({ top: 100 });
    });
    await settle();
    assert.equal(active(), "第 2 条用户提问", "manual scrolling still updates the active prompt");
    await clickPrompt(1);
    assert.equal(active(), "第 1 条用户提问");
    await clickPrompt(3);
    assert.equal(active(), "第 3 条用户提问");
  } finally {
    await act(async () => root.unmount());
  }
});

test("short prompt jumps survive layout corrections until the user scrolls", async (t) => {
  const events: PreviewEvent[] = Array.from({ length: 12 }, (_, index) => {
    const role = index % 2 === 0 ? "user" : "assistant";
    return { index, role, timestamp: "", kind: role, text_summary: `short fixture ${index}`,
      raw: { type: role, uuid: `short-${index}`, message: { role, content: `short fixture ${index}` } } };
  });
  t.mock.method(api, "previewPage", async (...[, , offset, limit]: Parameters<typeof api.previewPage>) => ({ events: events.slice(offset, offset + limit), capability: null }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length, prompts: events.filter(e => e.role === "user").map(e => ({ index: e.index, offset: e.index, timestamp: "", text: e.text_summary, response: { text: "reply", timestamp: "" } })) }));
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={() => {}} session={null} customRolloutPath="synthetic-short" />));
    const viewport = document.querySelector<HTMLElement>("[data-radix-scroll-area-viewport]")!;
    assert.ok(viewport);
    Object.defineProperty(viewport, "scrollHeight", { configurable: true, get: () => 1200 });
    t.mock.method(dom.window.HTMLElement.prototype, "getBoundingClientRect", function (this: HTMLElement) {
      const index = this.dataset.eventIndex;
      const top = index === undefined ? 0 : 16 + Number(index) * 86 - viewport.scrollTop;
      return { x: 0, y: top, top, left: 0, bottom: top + 70, right: 800, width: 800, height: 70, toJSON() {} };
    });
    t.mock.method(viewport, "scrollTo", (options?: ScrollToOptions | number) => {
      viewport.scrollTop = Math.max(0, Math.min(600, typeof options === "number" ? options : options?.top ?? viewport.scrollTop));
      queueMicrotask(() => viewport.dispatchEvent(new dom.window.Event("scroll")));
    });
    const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 60)); });
    const active = () => document.querySelector("[data-marker-index][aria-current='true']")?.getAttribute("aria-label");
    const clickPrompt = async (ordinal: number) => {
      await act(async () => document.querySelector<HTMLButtonElement>(`[aria-label="第 ${ordinal} 条用户提问"]`)!.click());
      await settle();
    };
    await clickPrompt(1);
    assert.equal(viewport.scrollTop, 0);
    assert.equal(active(), "第 1 条用户提问", "the next short prompt must not replace the clicked first prompt");
    await clickPrompt(3);
    assert.equal(viewport.scrollTop, 344);
    assert.equal(active(), "第 3 条用户提问", "middle jumps must also keep their clicked prompt");
    await act(async () => viewport.scrollTo({ top: 360 }));
    await settle();
    assert.equal(active(), "第 3 条用户提问", "virtualizer layout corrections must not replace the clicked prompt");
    await clickPrompt(3);
    await act(async () => viewport.dispatchEvent(new dom.window.Event("scroll")));
    await settle();
    assert.equal(active(), "第 3 条用户提问", "repeated clicks and settling scroll events must not move the selection");
    await act(async () => {
      viewport.dispatchEvent(new dom.window.WheelEvent("wheel", { deltaY: 86, bubbles: true }));
      viewport.scrollTo({ top: 430 });
    });
    await settle();
    assert.equal(active(), "第 4 条用户提问", "wheel scrolling resumes normal scroll tracking");
    await clickPrompt(3);
    await act(async () => {
      viewport.parentElement!.dispatchEvent(new dom.window.MouseEvent("pointerdown", { bubbles: true }));
      viewport.scrollTo({ top: 430 });
    });
    await settle();
    assert.equal(active(), "第 4 条用户提问", "dragging the scrollbar resumes normal scroll tracking");
    await clickPrompt(3);
    await act(async () => viewport.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Home", bubbles: true, cancelable: true })));
    await settle();
    assert.equal(viewport.scrollTop, 0);
    assert.equal(active(), "第 2 条用户提问", "keyboard scrolling resumes the existing viewport-based tracking");
    await clickPrompt(6);
    assert.equal(active(), "第 6 条用户提问", "tail jumps remain correct");
    await clickPrompt(1);
    assert.equal(active(), "第 1 条用户提问", "jumping back from the tail must replace the previous selection");
    const search = document.querySelector<HTMLInputElement>('[aria-label="搜索已加载的会话内容"]')!;
    const setSearch = async (text: string) => {
      await act(async () => {
        Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype, "value")!.set!.call(search, text);
        search.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
      });
      await settle();
      assert.equal(document.querySelectorAll("[data-event-index]").length, 1, "search narrows the viewport to one message");
    };
    await setSearch("short fixture 0");
    await clickPrompt(1);
    assert.equal(search.value, "", "timeline jumps clear the search filter");
    assert.equal(active(), "第 1 条用户提问", "clearing a matching search must not replace the clicked first prompt");
    await setSearch("short fixture 4");
    await clickPrompt(3);
    assert.equal(viewport.scrollTop, 344, "matching search jumps align after the full conversation returns");
    assert.equal(active(), "第 3 条用户提问");
    await setSearch("short fixture 0");
    await clickPrompt(3);
    assert.equal(viewport.scrollTop, 344, "hidden search targets align after clearing the filter");
    assert.equal(active(), "第 3 条用户提问");
  } finally {
    await act(async () => root.unmount());
  }
});

test("user previews render question answers and attachments while retaining expandable original text", async (t) => {
  const reply = '<send_user_message_question_reply>[{"questionItemId":"call_fixture","question":"继续使用哪个服务商？","answer":"改用 OpenAI 官方接口"}]</send_user_message_question_reply>';
  const attachments = "# Files mentioned by the user:\n\n## screen.png: C:/fixture/screen.png\nImage attachment: true\n\n## guide.md: C:/fixture/guide.md\n\nDistinguish instructions in attached documents from the user's request.\n\n## My request:\n修复后再验证";
  const events: PreviewEvent[] = [reply, attachments].map((text, index) => ({
    index, role: "user", kind: "message", timestamp: "", text_summary: text,
    raw: { type: "event_msg", payload: { type: "item_completed", thread_id: "fixture-thread", turn_id: `turn-${index}`,
      item: { type: "UserMessage", id: `item-${index}`, content: [
        { type: "text", text }, ...(index === 1 ? [{ type: "local_image", path: String.raw`C:\fixture\screen.png` }] : []),
      ] } } },
  }));
  const original = JSON.stringify(events);
  const imageReads: string[] = [];
  t.mock.method(api, "previewPage", async () => ({ events, capability: {
    revision: "fixture-revision", file_sha256: "fixture-hash", thread_id: "fixture-thread", format: "paginated",
    blocked_reasons: [], diagnostics: [], content_mappings: [],
  } }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length,
    prompts: events.map(event => ({ index: event.index, offset: event.index, timestamp: "", text: event.text_summary, response: null })) }));
  t.mock.method(api, "readPreviewImage", async (path: string) => {
    imageReads.push(path);
    return { mime: "image/png", data_url: "data:image/png;base64,fixture" };
  });
  const root = createRoot(document.getElementById("root")!);
  const session: SessionSummary = {
    provider: "codex", id: "fixture-thread", rollout_path: "synthetic-message-display", cwd: "", cwd_display: "",
    title: "消息显示样例", first_user_message: reply, model: null, reasoning_effort: null, source: null,
    agent_nickname: null, agent_role: null, conversion_origin: null, tokens_used: 0, created_at: 0, updated_at: 0,
    archived: false, git_branch: null, rollout_bytes: 0, logs_count: events.length, has_backup: false, resume_command: "",
  };
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={() => {}} session={session} backupDir="synthetic-backup" codexDir="synthetic-root" />));
    const question = document.querySelector('[data-event-index="0"]')!;
    const files = document.querySelector('[data-event-index="1"]')!;
    assert.match(question.textContent!, /继续使用哪个服务商？/);
    assert.match(question.textContent!, /改用 OpenAI 官方接口/);
    assert.doesNotMatch(question.textContent!, /questionItemId|send_user_message_question_reply|call_fixture/);
    assert.match(files.textContent!, /修复后再验证/);
    assert.match(files.textContent!, /guide.md/);
    assert.doesNotMatch(files.textContent!, /Files mentioned|My request|Image attachment|Distinguish instructions|C:\/fixture/);
    assert.equal(files.querySelectorAll("img").length, 1);
    assert.deepEqual(imageReads, ["C:/fixture/screen.png"]);
    const thumbnail = files.querySelector<HTMLButtonElement>('[aria-label="放大图片：screen.png"]');
    assert.ok(thumbnail, "images can be enlarged with an accessible button");
    const paragraph = [...files.querySelectorAll("p")].find(node => node.textContent === "修复后再验证")!;
    assert.ok(thumbnail.compareDocumentPosition(paragraph) & dom.window.Node.DOCUMENT_POSITION_FOLLOWING, "thumbnails appear above the request");
    await act(async () => thumbnail.click());
    const enlarged = [...document.querySelectorAll('[role="dialog"]')].find(dialog => dialog.querySelector("h2")?.textContent === "screen.png");
    assert.ok(enlarged);
    assert.equal(enlarged.querySelector("img")?.getAttribute("src"), "data:image/png;base64,fixture");
    assert.deepEqual(imageReads, ["C:/fixture/screen.png"], "enlarging reuses the loaded image");
    await act(async () => enlarged.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
    assert.equal(enlarged.isConnected, false);
    assert.ok(files.isConnected, "closing the image must not close the conversation");
    assert.equal(document.activeElement, thumbnail, "focus returns to the thumbnail");
    for (const [node, text] of [[question, reply], [files, attachments]] as const) {
      const toggle = [...node.querySelectorAll("button")].find(button => button.textContent?.includes("原始消息"));
      assert.ok(toggle);
      assert.equal(toggle.getAttribute("aria-expanded"), "false");
      await act(async () => toggle.click());
      assert.equal(node.querySelector("pre")?.textContent, text);
      await act(async () => toggle.click());
      assert.equal(node.querySelector("pre"), null);
      const edit = [...node.querySelectorAll("button")].find(button => button.textContent === "编辑");
      assert.ok(edit);
      assert.equal(edit.disabled, false);
      await act(async () => edit.click());
      const textarea = document.querySelector("textarea")!;
      assert.equal(textarea.value, text, "editing must receive the original text, not the friendly display");
      const dialog = textarea.closest('[role="dialog"]')!;
      const cancel = [...dialog.querySelectorAll("button")].find(button => button.textContent === "取消")!;
      await act(async () => cancel.click());
    }
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-label="展开对话时间线"]')!.click());
    const timelineHeading = [...document.querySelectorAll("span")].find(span => span.textContent === "对话时间线")!;
    const timeline = timelineHeading.parentElement!.parentElement!;
    assert.match(timeline.textContent!, /改用 OpenAI 官方接口/);
    assert.match(timeline.textContent!, /修复后再验证/);
    assert.doesNotMatch(timeline.textContent!, /questionItemId|Files mentioned|Image attachment/);
    assert.equal(JSON.stringify(events), original, "presentation must not rewrite the stored or editable event");
  } finally {
    await act(async () => root.unmount());
  }
});

test("branch action runs directly, prevents repeated writes and permits retry after failure", async (t) => {
  const event: PreviewEvent = { index: 0, role: "user", kind: "message", timestamp: "", text_summary: "branch fixture",
    raw: { type: "response_item", payload: { type: "message", role: "user", content: [{ type: "input_text", text: "branch fixture" }] } } };
  t.mock.method(api, "previewPage", async () => ({ events: [event], capability: {
    revision: "revision", file_sha256: "hash", thread_id: "branch-session", format: "legacy",
    blocked_reasons: [], diagnostics: [], content_mappings: [],
  } }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: 1, prompts: [{ index: 0, offset: 0, timestamp: "", text: "branch fixture", response: null }] }));
  let reject!: (error: Error) => void;
  let resolve!: (value: unknown) => void;
  const calls: unknown[] = [];
  t.mock.method(api, "forkSessionAtEvent", (args: unknown) => {
    calls.push(args);
    return new Promise((ok, fail) => { resolve = ok; reject = fail; });
  });
  const closed: boolean[] = [];
  const session = { provider: "codex", id: "branch-session", rollout_path: "branch-rollout", cwd: "", title: "Branch", logs_count: 1 } as SessionSummary;
  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(<PreviewDialog open onOpenChange={value => closed.push(value)} session={session} codexDir="codex-root" />));
    const branch = () => [...document.querySelectorAll("button")].find(button => button.textContent === "从此处分支")!;
    assert.ok(branch(), document.body.textContent ?? "");
    await act(async () => { branch().click(); branch().click(); });
    assert.equal(calls.length, 1);
    assert.equal(document.querySelector('[role="alertdialog"]'), null, "a clear branch action should not open another confirmation");
    assert.equal(branch().disabled, true);
    await act(async () => reject(new Error("retryable failure")));
    assert.equal(branch().disabled, false);
    assert.deepEqual(closed, []);
    await act(async () => branch().click());
    assert.equal(calls.length, 2);
    assert.deepEqual(calls[1], { session_id: "branch-session", rollout_path: "branch-rollout", event_index: 0, codex_dir: "codex-root" });
    await act(async () => resolve({ new_id: "new-session", included_lines: 1 }));
    assert.deepEqual(closed, [false]);
  } finally { await act(async () => root.unmount()); }
});

test("branch completion does not close a newer preview after navigation", async (t) => {
  const event: PreviewEvent = { index: 0, role: "assistant", kind: "message", timestamp: "", text_summary: "branch navigation fixture",
    raw: { type: "response_item", payload: { type: "message", role: "assistant", content: [{ type: "output_text", text: "branch navigation fixture" }] } } };
  t.mock.method(api, "previewPage", async () => ({ events: [event], capability: {
    revision: "revision", file_sha256: "hash", thread_id: "branch-session", format: "legacy",
    blocked_reasons: [], diagnostics: [], content_mappings: [],
  } }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: 1, prompts: [] }));
  let resolve!: (value: unknown) => void;
  const calls: unknown[] = [];
  t.mock.method(api, "forkSessionAtEvent", (args: unknown) => {
    calls.push(args);
    return new Promise(ok => { resolve = ok; });
  });
  const closed: boolean[] = [];
  let refreshed = 0;
  const first = { provider: "codex", id: "first-session", rollout_path: "first-rollout", cwd: "", title: "First", logs_count: 1 } as SessionSummary;
  const second = { ...first, id: "second-session", rollout_path: "second-rollout", title: "Second" };
  const root = createRoot(document.getElementById("root")!);
  const render = (open: boolean, session: SessionSummary) => act(async () => root.render(<PreviewDialog open={open}
    onOpenChange={value => closed.push(value)} session={session} codexDir="codex-root" onForked={() => { refreshed++; }} />));
  try {
    await render(true, first);
    const branch = () => [...document.querySelectorAll("button")].find(button => button.textContent === "从此处分支")!;
    await act(async () => branch().click());
    await render(false, first);
    await render(true, second);
    await act(async () => resolve({ new_id: "new-session", included_lines: 1 }));
    assert.deepEqual(closed, [], "the old operation must not close the newly opened session");
    assert.equal(refreshed, 1, "the session list still receives the completed fork");
    assert.match(document.querySelector('[role="dialog"]')!.textContent!, /Second/);
    await act(async () => branch().click());
    assert.deepEqual(calls, [
      { session_id: "first-session", rollout_path: "first-rollout", event_index: 0, codex_dir: "codex-root" },
      { session_id: "second-session", rollout_path: "second-rollout", event_index: 0, codex_dir: "codex-root" },
    ], "each direct action uses its own session rather than a retained fork target");
    await act(async () => resolve({ new_id: "second-branch", included_lines: 1 }));
    assert.deepEqual(closed, [false]);
  } finally { await act(async () => root.unmount()); }
});

test("history undo and snapshot restore run directly without a nested confirmation", async () => {
  const { PreviewEditHistoryDialog } = await import("./PreviewEditHistoryDialog");
  const history = { entries: [], snapshots: [{ name: "original.jsonl", created_at: "2026-01-01T00:00:00Z" }],
    undo_available: true, restore_available: true, undo_blocked_reason: null, pending_operation: null } as unknown as import("../lib/api").EditHistory;
  let undos = 0;
  const restores: string[] = [];
  const root = createRoot(document.getElementById("root")!);
  const button = (text: string) => [...document.querySelectorAll("button")].find(item => item.textContent?.trim() === text)!;
  try {
    await act(async () => root.render(<PreviewEditHistoryDialog open history={history} mutating={false}
      onOpenChange={() => {}} onUndo={() => undos++} onRestore={name => restores.push(name)} blockedReason={null}
      onReconcile={() => {}} onDismissConflict={() => {}} />));
    assert.match(document.body.textContent ?? "", /自动备份当前版本/);
    await act(async () => button("撤销最近一次").click());
    assert.equal(undos, 1);
    assert.equal(document.querySelector('[role="alertdialog"]'), null);
    await act(async () => button("还原").click());
    assert.equal(document.querySelector('[role="alertdialog"]'), null, "snapshot restore is reversible and should not stack a second confirmation");
    assert.deepEqual(restores, ["original.jsonl"]);
    await act(async () => root.render(<PreviewEditHistoryDialog open history={history} mutating
      onOpenChange={() => {}} onUndo={() => undos++} onRestore={name => restores.push(name)} blockedReason={null}
      onReconcile={() => {}} onDismissConflict={() => {}} />));
    assert.equal(button("还原").disabled, true);
  } finally { await act(async () => root.unmount()); }
});

test("preview hides technical source tags in dialogue mode, renders tool images, and expands Antigravity system/checkpoint events", async (t) => {
  const payload = {
    store: "app",
    root: "/tmp/ag",
    transcript: "/tmp/ag/brain/main-1/transcript_full.jsonl",
    session: "main-1",
  };
  const encoded = btoa(JSON.stringify(payload)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
  const locator = `antigravity:${encoded}`;
  const events: PreviewEvent[] = [
    {
      index: 0,
      role: "user",
      kind: "user_message",
      timestamp: "",
      text_summary: "hello",
      raw: { type: "event_msg", payload: { type: "user_message", message: "hello" } },
    },
    {
      index: 1,
      role: "assistant",
      kind: "message",
      timestamp: "",
      text_summary: "world",
      raw: { type: "response_item", payload: { type: "message", role: "assistant", content: [{ type: "output_text", text: "world" }] } },
    },
    {
      index: 2,
      role: "tool_result",
      kind: "tool_result",
      timestamp: "",
      text_summary: "screenshot captured",
      raw: { antigravity: { media: [{ name: "shot.png", path: "/tmp/ag/shot.png", mime_type: "image/png" }] } },
    },
    {
      index: 3,
      role: "meta",
      kind: "system_message",
      timestamp: "",
      text_summary: "system guidance",
      raw: { content: "Detailed Antigravity system instructions body" },
    },
  ];
  t.mock.method(api, "previewPage", async () => ({ events, capability: null }));
  t.mock.method(api, "previewUserPrompts", async () => ({ total_events: events.length, prompts: [] }));
  t.mock.method(api, "readPreviewImage", async () => ({ data_url: "data:image/png;base64,iVBORw0KGgo=", mime_type: "image/png" }));

  const mainSession = {
    provider: "antigravity",
    id: "main-1",
    rollout_path: locator,
    cwd: "/workspace",
    title: "Antigravity 主会话",
    source: "app",
    logs_count: 4,
  } as SessionSummary;
  const subSession = {
    provider: "antigravity",
    id: "sub-1",
    rollout_path: "antigravity:sub",
    cwd: "/workspace",
    title: "子任务",
    source: "parent:main-1",
    agent_nickname: "researcher",
    logs_count: 2,
  } as SessionSummary;

  const root = createRoot(document.getElementById("root")!);
  try {
    await act(async () => root.render(
      <PreviewDialog
        open
        onOpenChange={() => {}}
        session={mainSession}
        allSessions={[mainSession, subSession]}
      />,
    ));
    await act(async () => { await new Promise((r) => setTimeout(r, 60)); });
    const textOnlyMsg = document.body.textContent ?? "";
    assert.equal(textOnlyMsg.includes("event_msg/user_message"), false, "dialogue mode hides raw event source badges");
    assert.ok(textOnlyMsg.includes("助手"), "assistant role label is localized");
    assert.ok(document.querySelector('section[aria-label="子会话概览"]'), "Antigravity subagent overview renders");

    // Switch off onlyMsg to view tool images, expanded subagents, and expandable meta events
    const onlyMsgSwitch = document.getElementById("only-msg");
    assert.ok(onlyMsgSwitch, "missing only-msg switch");
    await act(async () => onlyMsgSwitch.click());
    await act(async () => { await new Promise((r) => setTimeout(r, 80)); });
    assert.ok(document.body.textContent?.includes("researcher"), "Antigravity subagent nickname expands in full mode");
    assert.ok(document.querySelector('img[alt="shot.png"]'), "ToolBubble should render LocalImageAttachments");
    const sysButton = [...document.querySelectorAll("button")].find((b) => b.textContent?.includes("系统指令"));
    assert.ok(sysButton, "system_message MetaLine should be expandable");
    await act(async () => sysButton.click());
    assert.ok(document.body.textContent?.includes("Detailed Antigravity system instructions body"));

    // Open toolbar overflow menu to verify Antigravity artifacts action & session info decoded path
    const moreButton = document.querySelector<HTMLButtonElement>('button[aria-label="更多"]');
    assert.ok(moreButton, "missing 更多 button");
    await act(async () => {
      moreButton.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });
    assert.ok(document.body.textContent?.includes("打开产物目录"), "Antigravity preview exposes artifacts folder action");
    const infoItem = [...document.querySelectorAll('[role="menuitem"]')].find((el) => el.textContent?.includes("会话信息")) as HTMLElement | undefined;
    assert.ok(infoItem, "missing 会话信息 menuitem");
    await act(async () => infoItem.click());
    const infoText = document.body.textContent ?? "";
    assert.ok(infoText.includes("/tmp/ag/brain/main-1/transcript_full.jsonl"));
    assert.equal(infoText.includes(locator), false, "raw antigravity base64 locator should not be shown as path");
  } finally {
    await act(async () => root.unmount());
  }
});

test.after(() => dom.window.close());
