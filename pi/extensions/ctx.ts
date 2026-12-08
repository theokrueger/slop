/**
 * Editable context: the conversation as an editable JSON file, plus a budget tick.
 *
 * The mirror lives beside the session and is rebuilt from the newest `ctx`
 * state on the branch, so pruning survives resume and branch switches. Accepted
 * edits are appended as custom state entries, not compaction summaries. The tick
 * is measured on the mirror, primed in the system prompt, and appended to a real
 * tool result, so it arrives where the model is working and reads as tool output
 * it can prune like any other message.
 */

import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { tmpdir } from "node:os";
import { estimateTokens } from "@earendil-works/pi-coding-agent";
import type {
  ExtensionAPI,
  ExtensionContext,
} from "@earendil-works/pi-coding-agent";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import type { TextContent, Usage } from "@earendil-works/pi-ai";

const SUFFIX = ".ctx.json";
const REJECT_TYPE = "ctx-reject";
const STATE_TYPE = "ctx";
const STATE_VERSION = 1;
const SECTION = "ctx";
const TICK_FRACTION = 0.2; // context growth between ticks, as a share of the window
const TICK_FLOOR = 15_000; // ...but never fewer tokens than this
const WARN_FRACTION = 0.95; // past this the line stops reporting and asks for a prune

/** Openings of the prompt text. A mirror copy of either would reach the model twice. */
const GUIDE_OPENER = "Your editable context is the JSON message array at";
const PRIME_OPENER = "Some tool results end with a `[context use]` line";

/** Path and edit instructions; everything else stays in SYSTEM.md. */
const guide = (path: string) =>
  `${GUIDE_OPENER} ${path}. If the file changes, the new version takes over the context. To view an image, add it as an image block, {"type": "image", "data": "<base64>", "mimeType": "image/png"}, to a user message in that file. Be cache-aware when you perform edits, and only perform them at turn boundaries.`

/** Names the tick before it appears, so the line reads as a budget signal, not output. */
const prime = (path: string) =>
  `${PRIME_OPENER} reporting the share of the context window in use. Prune ${path} when it climbs; a line only arrives after another step of growth, so a prune buys quiet. Past ${Math.round(WARN_FRACTION * 100)}% the line asks for a prune outright.`

/** Beside the session file; ephemeral sessions use a temp path. */
function transcriptPath(ctx: ExtensionContext): string {
  const { sessionManager } = ctx;
  const file = sessionManager.getSessionFile();
  if (file) return `${file.replace(/\.jsonl$/, "")}${SUFFIX}`;
  return join(tmpdir(), "pi-ctx", `${sessionManager.getSessionId()}${SUFFIX}`);
}

type Loose = Record<string, unknown>;

const isRecord = (value: unknown): value is Loose =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const isText = (block: Loose) => block.type === "text" && typeof block.text === "string";
const isImage = (block: Loose) =>
  block.type === "image" &&
  typeof block.data === "string" &&
  typeof block.mimeType === "string";
const isThinking = (block: Loose) =>
  block.type === "thinking" && typeof block.thinking === "string";
const isToolCall = (block: Loose) =>
  block.type === "toolCall" &&
  typeof block.id === "string" &&
  typeof block.name === "string" &&
  isRecord(block.arguments);
const isBlock = (block: Loose) => isText(block) || isImage(block);

/** Text of a string or block-array content; image and other blocks contribute nothing. */
function textOf(value: unknown): string {
  if (typeof value === "string") return value;
  if (!Array.isArray(value)) return "";
  const parts: string[] = [];
  for (const block of value)
    if (isRecord(block) && typeof block.text === "string") parts.push(block.text);
  return parts.join("\n");
}

/** A copy of the prompt, which the system message already carries; keeping it sends it twice. */
const echoesPrompt = (entry: Loose): boolean => {
  const text = textOf(entry.content).trimStart();
  return text.startsWith(GUIDE_OPENER) || text.startsWith(PRIME_OPENER);
};

const timestamp = (value: unknown) =>
  typeof value === "number" && Number.isFinite(value) && value > 0 ? value : Date.now();

const ZERO_USAGE: Usage = {
  input: 0,
  output: 0,
  cacheRead: 0,
  cacheWrite: 0,
  totalTokens: 0,
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};

const zeroUsage = (): Usage => ({ ...ZERO_USAGE, cost: { ...ZERO_USAGE.cost } });

const USAGE_NUMBERS = ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] as const;
const USAGE_COSTS = ["input", "output", "cacheRead", "cacheWrite", "total"] as const;

function isUsage(value: unknown): value is Usage {
  if (!isRecord(value)) return false;
  const cost = value.cost;
  if (!isRecord(cost)) return false;
  return (
    USAGE_NUMBERS.every((key) => typeof value[key] === "number") &&
    USAGE_COSTS.every((key) => typeof cost[key] === "number")
  );
}

/** User/toolResult/custom content: a string, or text/image blocks. */
function plainContent(value: unknown): unknown {
  if (value == null) return "";
  if (typeof value === "string") return value;
  if (!Array.isArray(value) || !value.every((block) => isRecord(block) && isBlock(block)))
    return undefined;
  return value;
}

/** Assistant content must be blocks; a string becomes one text block. */
function assistantContent(value: unknown): unknown[] | undefined {
  if (value == null) return [];
  if (typeof value === "string") return [{ type: "text", text: value }];
  if (!Array.isArray(value)) return undefined;
  const blocks: unknown[] = [];
  for (const block of value) {
    if (!isRecord(block)) return undefined;
    if (!isText(block) && !isThinking(block) && !isToolCall(block)) return undefined;
    blocks.push(block);
  }
  return blocks;
}

const STOP_REASONS = new Set([
  "pending",
  "stop",
  "length",
  "toolUse",
  "error",
  "aborted",
  "deferred",
]);

type Normalized = { message: AgentMessage } | { error: string };

/** Rebuild one message, rejecting shapes pi's converters cannot handle. */
function normalizeMessage(value: unknown): Normalized {
  if (!isRecord(value)) return { error: "entry is not an object" };
  if (typeof value.role !== "string") return { error: "`role` must be a string" };
  const ts = timestamp(value.timestamp);

  switch (value.role) {
    case "user": {
      const content = plainContent(value.content);
      if (content === undefined)
        return { error: "`content` must be a string or an array of text/image blocks" };
      return { message: { role: "user", content, timestamp: ts } as AgentMessage };
    }
    case "assistant": {
      const content = assistantContent(value.content);
      if (!content)
        return {
          error: "`content` must be an array of text, thinking or toolCall blocks",
        };
      const stopReason =
        typeof value.stopReason === "string" && STOP_REASONS.has(value.stopReason)
          ? value.stopReason
          : "stop";
      return {
        message: {
          role: "assistant",
          content,
          api: typeof value.api === "string" ? value.api : "ctx",
          provider: typeof value.provider === "string" ? value.provider : "ctx",
          model: typeof value.model === "string" ? value.model : "ctx",
          usage: isUsage(value.usage) ? value.usage : zeroUsage(),
          stopReason,
          timestamp: ts,
        } as AgentMessage,
      };
    }
    case "toolResult": {
      const content = plainContent(value.content);
      if (content === undefined)
        return { error: "`content` must be a string or an array of text/image blocks" };
      if (typeof value.toolCallId !== "string" || typeof value.toolName !== "string")
        return { error: "`toolCallId` and `toolName` must be strings" };
      return {
        message: {
          role: "toolResult",
          toolCallId: value.toolCallId,
          toolName: value.toolName,
          content: typeof content === "string" ? [{ type: "text", text: content }] : content,
          isError: value.isError === true,
          timestamp: ts,
        } as AgentMessage,
      };
    }
    case "custom": {
      const content = plainContent(value.content);
      if (content === undefined)
        return { error: "`content` must be a string or an array of text/image blocks" };
      if (typeof value.customType !== "string")
        return { error: "`customType` must be a string" };
      return {
        message: {
          role: "custom",
          customType: value.customType,
          content,
          display: value.display === true,
          timestamp: ts,
        } as AgentMessage,
      };
    }
    case "branchSummary":
      if (typeof value.summary !== "string") return { error: "`summary` must be a string" };
      return {
        message: {
          role: "branchSummary",
          summary: value.summary,
          fromId: typeof value.fromId === "string" ? value.fromId : null,
          timestamp: ts,
        } as AgentMessage,
      };
    case "compactionSummary":
      if (typeof value.summary !== "string") return { error: "`summary` must be a string" };
      return {
        message: {
          role: "compactionSummary",
          summary: value.summary,
          tokensBefore: typeof value.tokensBefore === "number" ? value.tokensBefore : 0,
          timestamp: ts,
        } as AgentMessage,
      };
    case "bashExecution":
      if (typeof value.command !== "string" || typeof value.output !== "string")
        return { error: "`command` and `output` must be strings" };
      return {
        message: {
          role: "bashExecution",
          command: value.command,
          output: value.output,
          exitCode: typeof value.exitCode === "number" ? value.exitCode : undefined,
          cancelled: value.cancelled === true,
          truncated: value.truncated === true,
          ...(typeof value.fullOutputPath === "string"
            ? { fullOutputPath: value.fullOutputPath }
            : {}),
          ...(typeof value.fullOutputError === "string"
            ? { fullOutputError: value.fullOutputError }
            : {}),
          ...(value.excludeFromContext === true ? { excludeFromContext: true } : {}),
          timestamp: ts,
        } as AgentMessage,
      };
    default:
      return { error: `unknown role \`${value.role}\`` };
  }
}

type Parsed = { messages: AgentMessage[] } | { error: string };

/** Parse the model's edit, or identify the entry that stopped it. */
function parseTranscript(json: string): Parsed {
  let edited: unknown;
  try {
    edited = JSON.parse(json);
  } catch {
    return { error: "the file is not valid JSON" };
  }
  if (!Array.isArray(edited)) return { error: "the top level must be an array of messages" };
  if (edited.length === 0) return { error: "the array is empty; keep at least one message" };

  const messages: AgentMessage[] = [];
  for (const [index, entry] of edited.entries()) {
    // The prompt arrives as the leading system message; a copy in the mirror would repeat it.
    if (isRecord(entry) && (entry.role === "system" || echoesPrompt(entry))) continue;
    const result = normalizeMessage(entry);
    if ("error" in result) {
      const role = isRecord(entry) && typeof entry.role === "string" ? entry.role : "?";
      return { error: `entry ${index} (${role}): ${result.error}` };
    }
    messages.push(result.message);
  }
  if (messages.length === 0)
    return { error: "no messages left after dropping system entries and prompt copies" };
  return { messages };
}

/** The context as the model left it. `base` and `last` locate the branch seam. */
interface Snapshot {
  version: typeof STATE_VERSION;
  messages: AgentMessage[];
  base: number;
  last?: string;
}

const isSnapshot = (value: unknown): value is Snapshot =>
  isRecord(value) &&
  value.version === STATE_VERSION &&
  Array.isArray(value.messages) &&
  value.messages.every((message) => isRecord(message) && typeof message.role === "string") &&
  typeof value.base === "number" &&
  Number.isInteger(value.base) &&
  value.base >= 0 &&
  (value.last === undefined || typeof value.last === "string");

/** The newest ctx state on the current branch, if any. */
function snapshotOf(ctx: ExtensionContext): Snapshot | undefined {
  let found: Snapshot | undefined;
  for (const entry of ctx.sessionManager.getBranch()) {
    if (entry.type !== "custom" || entry.customType !== STATE_TYPE) continue;
    if (isSnapshot(entry.data)) found = entry.data;
  }
  return found;
}

/** Cheap identity for a session message, used to notice a rewritten branch. */
function messageKey(message: AgentMessage): string {
  const m = message as unknown as Loose;
  const content = m.content;
  const size =
    typeof content === "string" ? content.length : Array.isArray(content) ? content.length : -1;
  return [
    m.role,
    m.timestamp ?? "",
    m.toolCallId ?? "",
    m.customType ?? "",
    m.toolName ?? "",
    size,
  ].join("\u0000");
}

/** Told to the model when its edit does not parse; the file is reverted when possible. */
const rejected = (problem: string, reverted: boolean): AgentMessage =>
  ({
    role: "custom",
    customType: REJECT_TYPE,
    content: reverted
      ? `[ctx] Edit rejected: ${problem}. The file was reverted to the previous working context; re-read it before retrying.`
      : `[ctx] Edit rejected: ${problem}. Previous context applies, but the file could not be reverted; restore it before retrying.`,
    display: true,
    timestamp: Date.now(),
  }) as AgentMessage;

/** Tokens of growth between ticks: a tenth of the window, but never fewer than the floor. */
const tickStep = (window: number) =>
  Math.max(Math.round(window * TICK_FRACTION), TICK_FLOOR);

const short = (count: number) =>
  count >= 1_000_000
    ? `${Math.round(count / 1_000_000)}M`
    : count >= 1000
      ? `${Math.floor(count / 1000)}k`
      : `${count}`;

/** The line appended to a tool result; `prime` has already said what it means. */
const tickText = (used: number, window: number, path: string, warn: boolean): TextContent => ({
  type: "text",
  text: `\n\n[context use] ${Math.round((used / window) * 100)}% used (${short(used)}/${short(window)} est.)${warn ? ` — prune ${path} now` : ""}`,
});

export default function (pi: ExtensionAPI) {
  let edited: AgentMessage[] | null = null; // null until the model edits
  let seenKeys: string[] = []; // session messages already folded into edited
  let stale = false; // file belongs to another branch or session
  let sent = ""; // JSON last written, to tell a model edit from the mirror
  let sentAt = 0; // session messages the mirror already reflects
  let restoring = true; // first request after resume or branch switch
  let marked: number | null = null; // estimated tokens when the last tick landed
  let due: { used: number; window: number; path: string; warn: boolean } | null = null; // awaiting a tool result
  let warned = false; // a warning went out since the context last sat below the line

  const reset = () => {
    edited = null;
    seenKeys = [];
    sent = "";
    sentAt = 0;
    restoring = true;
    stale = true;
    marked = null;
    due = null;
    warned = false;
  };

  /** Adopt the newest state on this branch, if the seam it recorded still exists. */
  const restore = (ctx: ExtensionContext, keys: string[]) => {
    const snapshot = snapshotOf(ctx);
    if (!snapshot || snapshot.messages.length === 0) return;
    let at = snapshot.base;
    if (snapshot.last !== undefined) {
      const index = keys.lastIndexOf(snapshot.last);
      if (index < 0) return;
      at = index + 1;
    }
    if (at > keys.length) return;
    edited = snapshot.messages;
    seenKeys = keys.slice(0, at);
  };

  /** Record the state the model just wrote, as the next node on the branch. */
  const save = (ctx: ExtensionContext, keys: string[]) => {
    if (!edited) return;
    const previous = snapshotOf(ctx);
    if (previous && JSON.stringify(previous.messages) === JSON.stringify(edited)) return;
    const snapshot: Snapshot = {
      version: STATE_VERSION,
      messages: edited,
      base: keys.length,
      last: keys[keys.length - 1],
    };
    try {
      pi.appendEntry(STATE_TYPE, snapshot);
    } catch {
      // A state we cannot persist still applies to this run.
    }
  };

  // Assigned, never appended: Pi diffs these sections against the ones the model
  // already has and patches only what changed, so the section is never re-sent.
  pi.on("before_agent_start", (event, ctx) => {
    const path = transcriptPath(ctx);
    event.systemPromptOptions.sections[SECTION] = `${guide(path)}\n\n${prime(path)}`;
  });

  pi.on("context", async (event, ctx) => {
    const session = event.messages;

    // Fold in new messages. Compaction and branch switches can rewrite the
    // prefix without changing its length, so compare the messages themselves.
    const keys = session.map(messageKey);
    if (restoring) {
      restoring = false;
      restore(ctx, keys);
    }
    const continues =
      seenKeys.length <= keys.length &&
      seenKeys.every((key, index) => key === keys[index]);
    if (!continues) edited = null;
    else if (edited) edited = [...edited, ...session.slice(seenKeys.length)];
    seenKeys = keys;

    const file = transcriptPath(ctx);
    const disk = await readFile(file, "utf8").catch(() => null);

    // A file we did not write is the model's edit. A rejected edit is discarded:
    // the working context is written back below, so a retry starts from clean state.
    let problem: string | undefined;
    if (disk !== null && !stale && disk !== sent) {
      const parsed = parseTranscript(disk);
      if ("error" in parsed) problem = parsed.error;
      else {
        // The file predates this turn's messages, so add back the ones it lacks.
        const from = Math.min(sentAt, session.length);
        const known = new Set(parsed.messages.map(messageKey));
        edited = [
          ...parsed.messages,
          ...session.slice(from).filter((message) => !known.has(messageKey(message))),
        ];
        save(ctx, keys);
      }
    }
    stale = false;

    const messages = edited ?? session;

    // Price what is about to be sent, not the session: the mirror is what the model
    // actually gets, so a prune buys a full step of silence immediately. The mirror
    // carries no system message, so the prompt is priced separately, and
    // `estimateTokens` is the framework's chars/4 heuristic, which errs toward pruning.
    const window = ctx.getContextUsage()?.contextWindow ?? 0;
    const used =
      window > 0
        ? messages.reduce((sum, m) => sum + estimateTokens(m), 0) +
          Math.ceil(ctx.getSystemPrompt().length / 4)
        : 0;
    if (window > 0) {
      const over = used / window >= WARN_FRACTION;
      if (!over) warned = false;
      if (marked === null || used < marked) {
        marked = used;
        due = null;
      }
      if (over && !warned) {
        // Past the warning line the step gate no longer applies: ask once, directly.
        due = { used, window, path: file, warn: true };
      } else if (used - marked >= tickStep(window)) {
        // The mark moves when the line is delivered, so a crossing that finds no tool
        // result to ride on is measured again here instead of arriving turns later.
        due = { used, window, path: file, warn: false };
      }
    }

    const json = JSON.stringify(messages, null, 2);

    if (problem) {
      // Discard the rejected edit rather than leaving invalid JSON on disk.
      // `sent` is only advanced once the revert is durable, so a failed write
      // retries on the next request instead of being mistaken for a model edit.
      let reverted = false;
      try {
        await mkdir(dirname(file), { recursive: true });
        await writeFile(file, json, "utf8");
        sent = json;
        sentAt = session.length;
        reverted = true;
      } catch {
        // Keep the previous `sent`; the next context pass will try again.
      }
      return { messages: [...messages, rejected(problem, reverted)] };
    }

    if (json !== disk) {
      await mkdir(dirname(file), { recursive: true });
      await writeFile(file, json, "utf8");
    }
    sent = json;
    sentAt = session.length;
    return edited ? { messages } : undefined;
  });

  // A tick rides on a real tool result: no message of its own, no extra session
  // entry, and no `sendMessage` (which `agent_end` would steer back into the run).
  // It lands at the tail, where the model is reading, and only one ticks per
  // crossing, so a batch of parallel calls carries a single line.
  pi.on("tool_result", (event) => {
    // Nested calls (a tool invoking another through `executeTool`) never reach the
    // transcript, so a line appended to one would be lost.
    if (due === null || event.parentToolCallId !== undefined) return;
    const { used, window, path, warn } = due;
    due = null;
    if (warn) warned = true;
    // This output is spent the moment the model reads it, so price it into the line
    // rather than reporting a figure that is already a step out of date.
    const spent =
      used + estimateTokens({ role: "toolResult", content: event.content } as AgentMessage);
    marked = spent;
    // Keep structured content: returning `content` alone would drop it.
    return {
      content: [...event.content, tickText(spent, window, path, warn)],
      structuredContent: event.structuredContent,
    };
  });

  pi.on("session_start", () => reset());

  pi.on("session_tree", () => reset());

  pi.on("session_compact", () => {
    stale = true;
    sentAt = 0;
    marked = null;
    due = null;
    warned = false;
  });
}
