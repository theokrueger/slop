/**
 * `/loop` — keep working until an independent evaluation agrees the goal is met.
 *
 *   /loop on               evaluate against the last user prompt
 *   /loop goal <target>    evaluate against this target
 *   /loop off              stop now
 *   /loop                  current state
 *
 * Always non-interactive: ask_user is blocked while a loop runs.
 *
 * After the agent stops, a judge reads the current attempt and returns
 * met / not_yet / impossible. "met" needs an exact quote from a successful tool
 * result, so the agent's own claim is not enough. The loop stops at the cap,
 * after repeated text-only attempts, on abort/error, or when the judge fails.
 */

import type {
  ExtensionAPI,
  ExtensionContext,
  SessionEntry,
} from "@earendil-works/pi-coding-agent";
import type { Message, ToolResultMessage } from "@earendil-works/pi-ai";

const STATUS_KEY = "20loop";
const QUESTION_TOOL = "ask_user";
const GOAL_TYPE = "loop-goal";
const ACTIONS = ["on", "off", "goal"];

const MAX_ATTEMPTS = 10; // attempts before the loop gives up
const GOAL_LIMIT = 4000; // a condition, not an essay
const JUDGE_MESSAGES = 40; // recent messages carry the evidence
const JUDGE_MAX_TOKENS = 500;
const IDLE_LIMIT = 2; // text-only attempts after a failed evaluation
const EVIDENCE_MIN = 16; // characters of quoted tool output

const USAGE = `  /loop on              evaluate against the last user prompt
  /loop goal <target>   evaluate against this target
  /loop off             stop now
  /loop                 current state`;

interface Judgment {
  verdict: "met" | "not_yet" | "impossible";
  reason: string;
  evidence?: string;
}

const clip = (text: string, max: number) =>
  text.length > max ? `${text.slice(0, max - 1)}…` : text;

const tail = (text: string, max: number) =>
  text.length > max ? `…${text.slice(-max)}` : text;

const oneLine = (text: string, max: number) =>
  clip(text.replace(/\s+/g, " ").trim(), max);

const normalizeSpace = (text: string) => text.replace(/\s+/g, " ").trim();

const stripAnsi = (text: string) =>
  text.replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "").replace(/\r/g, "");

const lastUserIndex = (messages: readonly Message[]) =>
  messages.findLastIndex((message) => message.role === "user");

const textParts = (content: readonly { type: string; text?: string }[]) =>
  content
    .filter((part) => part.type === "text")
    .map((part) => part.text ?? "")
    .join("\n");

/** The last user text on the branch: the `/loop on` goal. */
function lastUserText(entries: readonly SessionEntry[]): string {
  const entry = entries.findLast(
    (item) => item.type === "message" && item.message.role === "user",
  );
  if (!entry || entry.type !== "message" || entry.message.role !== "user") return "";
  const content = entry.message.content;
  return (typeof content === "string" ? content : textParts(content)).trim();
}

const isToolResult = (message: Message): message is ToolResultMessage =>
  message.role === "toolResult";

const toolText = (message: ToolResultMessage) => textParts(message.content);

/** The current attempt, plus the only tool output that may count as proof. */
function judgeInput(messages: readonly Message[]) {
  const full = messages.filter((message) => message.role !== "system");
  const after = full.slice(lastUserIndex(full) + 1);
  let begin = Math.max(0, after.length - JUDGE_MESSAGES);
  // A tool result needs the assistant tool call before it; don't cut between them.
  while (begin < after.length && after[begin].role === "toolResult") begin += 1;
  const transcript = after.slice(begin);
  const lastFailure = transcript.findLastIndex(
    (message) => message.role === "toolResult" && message.isError,
  );
  // A later failure invalidates an earlier pass, so only results after it count.
  const corpus = transcript
    .slice(lastFailure + 1)
    .filter(isToolResult)
    .filter((message) => !message.isError)
    .flatMap((message) => {
      const text = toolText(message);
      return text.trim() ? [text, stripAnsi(text)] : [];
    });
  return { transcript, corpus };
}

const JUDGE_PROMPT = `Decide whether the agent has achieved the goal, using only the transcript. You cannot run commands or read files.
Answer with JSON only:
{"verdict":"met"|"not_yet"|"impossible","reason":"one sentence","evidence":"exact quote from a tool result"}

Rules:
- "met" needs an exact quote from a successful tool result that shows the goal achieved.
- The agent's statements, plans, and summaries are not evidence.
- If the quote is missing, generic, or does not show success, answer "not_yet".
- "impossible" only when the goal cannot hold as written: contradictory requirements or missing access. Difficulty is not impossibility.
- reason says what evidence is missing or what state to reach.`;

function normalizeVerdict(value: unknown): Judgment["verdict"] | undefined {
  if (typeof value !== "string") return undefined;
  const lower = value.toLowerCase();
  // Underscore padding makes "met" become "_met_", so "unmet" cannot match.
  const flat = `_${lower.replace(/[^a-z]+/g, "_")}_`;
  if (flat.includes("impossible") && !/\bnot\b/.test(lower)) return "impossible";
  // Negations win over positive substrings: "not done yet" is not "done".
  if (
    flat.includes("not_yet") ||
    flat.includes("not_met") ||
    flat.includes("incomplete") ||
    /\b(not|never|no|none|unmet|failed|failing|failure|partial|partly|partially|mostly|almost)\b/.test(lower)
  )
    return "not_yet";
  if (flat.includes("_met_") || flat.includes("_done_") || flat.includes("_pass_"))
    return "met";
  return undefined;
}

/** JSON first; a first-line verdict is accepted, but "met" still needs evidence. */
function parseJudge(text: string): Judgment | undefined {
  const trimmed = text.trim();
  const start = trimmed.indexOf("{");
  const end = trimmed.lastIndexOf("}");
  if (start >= 0 && end > start) {
    try {
      const parsed = JSON.parse(trimmed.slice(start, end + 1)) as Record<string, unknown>;
      const verdict = normalizeVerdict(parsed.verdict);
      if (verdict) {
        const reason = oneLine(typeof parsed.reason === "string" ? parsed.reason : "", 240);
        return {
          verdict,
          reason: reason || "No reason given.",
          evidence: typeof parsed.evidence === "string" ? parsed.evidence : undefined,
        };
      }
    } catch {
      // Fall through to the line form.
    }
  }

  const [head = "", ...rest] = trimmed.split(/\n+/);
  const verdict = normalizeVerdict(head);
  if (!verdict) return undefined;
  return {
    verdict,
    reason: oneLine(rest.join(" ") || head, 240),
  };
}

function evidenceIn(evidence: string | undefined, corpus: readonly string[]): boolean {
  const raw = (evidence ?? "").trim();
  if (!raw) return false;
  // Models often wrap a quote in a code fence; accept the inner text too.
  const inner = raw.replace(/^```[a-z0-9_-]*\s*/i, "").replace(/\s*```$/, "");
  const quotes = [...new Set([raw, inner])]
    .map(normalizeSpace)
    .filter((quote) => quote.length >= EVIDENCE_MIN);
  return quotes.some((quote) =>
    corpus.some((text) => normalizeSpace(text).includes(quote)),
  );
}

export default function (pi: ExtensionAPI) {
  let active = false;
  let current: string | undefined;
  let iterations = 0;
  let idleTurns = 0;
  let phase: "run" | "eval" = "run";
  let lastJudgment: Judgment | undefined;
  let evalAbort: AbortController | undefined; // stops an in-flight judge on off/restart
  let generation = 0; // invalidates an evaluation racing with stop/start
  let settledGeneration = -1; // the loop that owned the last settle boundary

  const progress = () => {
    if (!current) return "";
    // Attempts are zero-based; `iterations` counts completed evaluations.
    return phase === "eval" ? `loop ${iterations} (eval)` : `loop ${iterations}`;
  };

  const renderStatus = (ctx: ExtensionContext) =>
    ctx.ui.setStatus(STATUS_KEY, active && current ? progress() : undefined);

  const clearCounters = () => {
    iterations = 0;
    idleTurns = 0;
  };

  const stop = (ctx: ExtensionContext, notice?: string) => {
    active = false;
    current = undefined;
    evalAbort?.abort();
    evalAbort = undefined;
    clearCounters();
    generation += 1;
    renderStatus(ctx);
    if (notice) ctx.ui.notify(notice, "info");
  };

  const start = (ctx: ExtensionContext, goal: string) => {
    evalAbort?.abort();
    evalAbort = new AbortController();
    active = true;
    current = goal;
    generation += 1;
    clearCounters();
    phase = "run";
    lastJudgment = undefined;
    renderStatus(ctx);
    ctx.ui.notify(`Loop started (max ${MAX_ATTEMPTS}, non-interactive).`, "info");
    if (!ctx.isIdle()) {
      ctx.ui.notify("The current turn is still running; steering the goal into it.", "info");
      pi.sendUserMessage(
        `${goal}\n\nWork until this is true. Show the tool output that proves it. Do not ask the user.`,
        { deliverAs: "steer" },
      );
      return;
    }
    pi.sendUserMessage(goal);
  };

  /** Tie the loop's abort controller to the current run's abort signal. */
  const bindAbort = (ctx: ExtensionContext, controller: AbortController) => {
    const onAbort = () => controller.abort();
    if (ctx.signal?.aborted) controller.abort();
    else ctx.signal?.addEventListener("abort", onAbort, { once: true });
    return () => ctx.signal?.removeEventListener("abort", onAbort);
  };

  const entry = (content: string) => ({
    type: "custom_message" as const,
    customType: GOAL_TYPE,
    content,
    display: true,
  });

  const nudge = (goal: string, judgment: Judgment): string =>
    [
      `The goal is not met: ${judgment.reason}`,
      "",
      `Goal: ${oneLine(goal, 400)}`,
      "",
      "Keep working. Show the tool output that proves the goal.",
      "Do not ask the user; decide, note the assumption, and keep working.",
    ].join("\n");

  /** One judge call: the goal, the current attempt, a verdict. */
  const judge = async (
    ctx: ExtensionContext,
    transcript: readonly Message[],
    corpus: readonly string[],
  ): Promise<Judgment | undefined> => {
    if (!ctx.model || !current) return undefined;
    const controller = evalAbort ?? new AbortController();
    evalAbort = controller;
    const unbind = bindAbort(ctx, controller);
    try {
      const reply = await ctx.modelRegistry.complete(
        ctx.model,
        {
          systemPrompt: JUDGE_PROMPT,
          messages: [
            ...transcript,
            {
              role: "user",
              content: `GOAL: ${current}\n\nReturn the JSON verdict.`,
              timestamp: Date.now(),
            },
          ],
        },
        { maxTokens: JUDGE_MAX_TOKENS, temperature: 0, signal: controller.signal },
      );
      if (
        reply.stopReason === "error" ||
        reply.stopReason === "aborted" ||
        reply.stopReason === "deferred"
      )
        return undefined;
      const text = reply.content
        .filter((part) => part.type === "text")
        .map((part) => part.text)
        .join("\n");
      const parsed = parseJudge(text);
      if (!parsed) return undefined;
      if (parsed.verdict === "met" && !evidenceIn(parsed.evidence, corpus))
        return {
          verdict: "not_yet",
          reason: "No matching tool output was found.",
        };
      return parsed;
    } catch {
      return undefined;
    } finally {
      unbind();
    }
  };

  const applyTarget = (ctx: ExtensionContext, target: string) => {
    if (!target) return ctx.ui.notify("Use /loop goal <target> or /loop on.", "warning");
    start(ctx, clip(target, GOAL_LIMIT));
  };

  pi.registerCommand("loop", {
    description: "Loop until an independent evaluation agrees the goal is met.",
    getArgumentCompletions: (prefix) =>
      ACTIONS.filter((value) => value.startsWith(prefix)).map((value) => ({
        value,
        label: value,
      })),
    handler: async (args, ctx) => {
      const text = args.trim();

      if (!text) {
        if (!active || !current) {
          const last = lastJudgment
            ? `\nLast: ${lastJudgment.verdict} — ${oneLine(lastJudgment.reason, 160)}`
            : "";
          return ctx.ui.notify(`Loop is off.${last}\n\n${USAGE}`, "info");
        }
        const verdict = lastJudgment
          ? `\nLast: ${lastJudgment.verdict} — ${oneLine(lastJudgment.reason, 200)}`
          : "";
        return ctx.ui.notify(
          `${progress()}\nGoal: ${oneLine(current, 400)}${verdict}`,
          "info",
        );
      }

      if (text === "off") {
        if (active) return stop(ctx, `Loop stopped manually after ${iterations} attempt(s).`);
        return ctx.ui.notify("Loop is not running.", "info");
      }

      if (text === "on") {
        const request = lastUserText(ctx.sessionManager.getBranch());
        if (!request)
          return ctx.ui.notify(
            "No user message to evaluate against yet. Use /loop goal <target>.",
            "warning",
          );
        return start(ctx, clip(request, GOAL_LIMIT));
      }

      const goalAction = /^goal(?:\s+|$)/.exec(text);
      if (goalAction) return applyTarget(ctx, text.slice(goalAction[0].length).trim());

      return ctx.ui.notify(
        `Unknown action. Use /loop on, /loop goal <target>, or /loop off.\n\n${USAGE}`,
        "warning",
      );
    },
  });

  // Always non-interactive: refuse the question tool so the loop cannot stall.
  pi.on("tool_call", (event) => {
    if (!active) return;
    if (event.toolName !== QUESTION_TOOL) return;
    return {
      block: true,
      reason: `${event.toolName} is unavailable. Decide yourself, note the assumption, and keep working.`,
    };
  });

  // Prompt rules live here because this fires once per run, so the goal text is
  // stable and stays on the cached prefix; the per-turn nudge restates it.
  pi.on("before_agent_start", (event) => {
    if (!active || !current) return;
    event.systemPromptOptions.promptGuidelines.push(
      `Work until this is true: ${current}`,
      "Show the tool output that proves the goal. Your own statement is not proof.",
      "Do not ask the user: decide, state the assumption, and keep working.",
    );
  });

  // The whole loop: fires only when the run would otherwise end.
  pi.on("agent_before_settle", async (event, ctx) => {
    if (!active || !current) return;
    const runId = generation;
    settledGeneration = runId;

    // Aborted runs normally skip this boundary; treat a late abort as a stop.
    if (event.outcome === "aborted") return stop(ctx, "Loop stopped: the run was aborted.");
    if (event.outcome === "error")
      return stop(ctx, "Loop stopped: the run ended with an error.");

    const goal = current;
    phase = "eval";
    renderStatus(ctx);

    const { transcript, corpus } = judgeInput(event.context.llmMessages);
    const judgment = await judge(ctx, transcript, corpus);
    if (runId !== generation) return;

    // There is no claim to fall back on, so a failed judge ends the loop.
    if (!judgment)
      return stop(
        ctx,
        ctx.signal?.aborted
          ? "Loop stopped: the run was aborted."
          : "Loop stopped: the evaluator did not answer.",
      );

    lastJudgment = judgment;
    iterations += 1;

    const conclude = (text: string, notice: string) => {
      stop(ctx, notice);
      const content = judgment.evidence
        ? `${text}\n\n${tail(judgment.evidence, 1200)}`
        : text;
      return { entries: [...event.entries, entry(content)] };
    };

    if (judgment.verdict === "met")
      return conclude(
        `**Goal met.** ${judgment.reason}`,
        `Goal met after ${iterations} attempt(s).`,
      );

    if (judgment.verdict === "impossible")
      return conclude(
        `**Goal cannot be met.** ${judgment.reason}`,
        `Goal cannot be met: ${oneLine(judgment.reason, 160)}`,
      );

    if (iterations >= MAX_ATTEMPTS)
      return conclude(
        `**Loop stopped at the ${MAX_ATTEMPTS}-attempt cap.** Last: ${judgment.reason}`,
        `Loop stopped at the ${MAX_ATTEMPTS}-attempt cap.`,
      );

    phase = "run";
    renderStatus(ctx);

    // A turn that only talked is a turn the loop cannot build on. Check the whole
    // iteration: a productive turn may end with a prose summary after its tools.
    const start = lastUserIndex(event.context.llmMessages);
    const acted = event.context.llmMessages
      .slice(start + 1)
      .some(
        (message) =>
          message.role === "assistant" &&
          message.content.some((part) => part.type === "toolCall"),
      );
    idleTurns = acted ? 0 : idleTurns + 1;
    if (idleTurns >= IDLE_LIMIT)
      return conclude(
        `**Loop stopped.** ${IDLE_LIMIT} consecutive attempts without a tool call. Last: ${judgment.reason}`,
        `Loop stopped: ${IDLE_LIMIT} attempts with no tool call.`,
      );

    return {
      entries: [...event.entries, entry(nudge(goal, judgment))],
      continue: true,
    };
  });

  // Aborted runs skip the boundary above; settle is the last chance to stop.
  // If this fires for the loop that owned the boundary, the continuation did not happen.
  pi.on("agent_settled", (event, ctx) => {
    if (!active) return;
    if (event.aborted) return stop(ctx, "Loop stopped: the run was aborted.");
    if (generation !== settledGeneration) return; // a newer loop owns the next run
    stop(ctx, "Loop stopped: the run settled without continuing.");
  });

  // Don't leak loop state across /new, /resume, /fork or /reload.
  pi.on("session_start", (_event, ctx) => {
    lastJudgment = undefined;
    stop(ctx);
  });
}
