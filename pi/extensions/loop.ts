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
 * After the agent stops, an evaluator sees only the goal, the agent's latest
 * message, and the pass/fail tool calls of that attempt. It answers by calling
 * `loop_pass` or `loop_fail`, each with a reason. A pass needs a successful tool
 * result, so the agent's own claim is not enough. The loop stops at the cap,
 * after repeated text-only attempts, on abort/error, or when the evaluator does
 * not answer.
 */

import type {
  ExtensionAPI,
  ExtensionContext,
  SessionEntry,
} from "@earendil-works/pi-coding-agent";
import type {
  AssistantMessage,
  Message,
  Tool,
  ToolResultMessage,
} from "@earendil-works/pi-ai";

const STATUS_KEY = "20loop";
const QUESTION_TOOL = "ask_user";
const GOAL_TYPE = "loop-goal";
const ACTIONS = ["on", "off", "goal"];
const PASS_TOOL = "loop_pass";
const FAIL_TOOL = "loop_fail";

const MAX_LOOPS = 10; // evaluations before the loop gives up
const GOAL_LIMIT = 4000; // a condition, not an essay
const MESSAGE_CHARS = 4000; // the agent's latest message, trimmed
const RESULT_COUNT = 12; // recent tool calls carry the evidence
const RESULT_CHARS = 1200; // per tool result
const JUDGE_MAX_TOKENS = 10_000; // doubled on the retry
const IDLE_LIMIT = 2; // text-only attempts after a failed evaluation

const USAGE = `  /loop on              evaluate against the last user prompt
  /loop goal <target>   evaluate against this target
  /loop off             stop now
  /loop                 current state`;

interface Judgment {
  verdict: "met" | "not_yet" | "impossible";
  reason: string;
}

/** One pass/fail tool call from the latest attempt. */
interface AttemptCall {
  ok: boolean;
  name: string;
  text: string;
}

/** Everything the evaluator may see: goal, latest claim, pass/fail calls. */
interface JudgeInput {
  goal: string;
  message: string;
  calls: AttemptCall[];
}

const clip = (text: string, max: number) =>
  text.length > max ? `${text.slice(0, max - 1)}…` : text;

const oneLine = (text: string, max: number) =>
  clip(text.replace(/\s+/g, " ").trim(), max);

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

/** The agent's latest claim. Tool calls are represented by their results. */
function latestMessage(messages: readonly Message[]): string {
  const message = messages.findLast((item) => item.role === "assistant");
  if (message?.role !== "assistant") return "";
  return clip(textParts(message.content).trim(), MESSAGE_CHARS);
}

/** The pass/fail tool calls of the current attempt, oldest first. */
function attemptCalls(messages: readonly Message[]): AttemptCall[] {
  return messages
    .slice(lastUserIndex(messages) + 1)
    .filter(isToolResult)
    .slice(-RESULT_COUNT)
    .map((message) => ({
      ok: !message.isError,
      name: message.toolName,
      text: clip(stripAnsi(toolText(message)).trim(), RESULT_CHARS) || "(no output)",
    }));
}

function judgeInput(goal: string, messages: readonly Message[]): JudgeInput {
  return {
    goal,
    message: latestMessage(messages),
    calls: attemptCalls(messages),
  };
}

/** A pass needs a successful call after the last failure, not an earlier one. */
function hasPass(input: JudgeInput): boolean {
  const lastFailure = input.calls.findLastIndex((call) => !call.ok);
  return input.calls.slice(lastFailure + 1).some((call) => call.ok);
}

function renderInput(input: JudgeInput): string {
  const calls = input.calls.length
    ? input.calls
        .map(
          (call, index) =>
            `[${index + 1}] ${call.ok ? "PASS" : "FAIL"} ${call.name}\n${call.text}`,
        )
        .join("\n\n")
    : "No tool calls in this attempt.";
  return [
    `GOAL:\n${input.goal}`,
    `AGENT'S MOST RECENT MESSAGE:\n${input.message || "(no text)"}`,
    `TOOL CALLS IN THIS ATTEMPT:\n${calls}`,
  ].join("\n\n");
}

/** Both answer tools require a reason, so every verdict explains itself. */
const ANSWER_TOOLS: Tool[] = [
  {
    name: PASS_TOOL,
    description:
      "Answer that the goal is met. Call this only when a PASS tool call in the input shows the goal achieved.",
    parameters: {
      type: "object",
      properties: {
        reason: {
          type: "string",
          description:
            "One or two sentences: which PASS output shows the goal, and what it shows.",
        },
      },
      required: ["reason"],
      additionalProperties: false,
    },
  },
  {
    name: FAIL_TOOL,
    description:
      "Answer that the goal is not met yet, or cannot be met. Call this whenever the goal is not demonstrated.",
    parameters: {
      type: "object",
      properties: {
        reason: {
          type: "string",
          description:
            "One sentence: what is missing and which output would prove the goal.",
        },
        impossible: {
          type: "boolean",
          description:
            "True only when the goal cannot hold as written: contradictory requirements or missing access. Difficulty, risk, or more work is not impossibility.",
        },
      },
      required: ["reason"],
      additionalProperties: false,
    },
  },
];

const JUDGE_PROMPT = `You evaluate a goal for an autonomous agent loop. The input contains the goal, the agent's most recent message, and the tool calls of the latest attempt, marked PASS (the call succeeded) or FAIL (the call errored). That is all you know: you cannot run commands, read files, or ask questions.

Answer by calling exactly one answer tool. Never answer in prose.
- ${PASS_TOOL}: the goal is met. Pass only when a PASS tool call shows the goal achieved. The agent's message is a claim, not proof.
- ${FAIL_TOOL}: the goal is not met yet, or cannot be met. Set impossible only when the goal cannot hold as written: contradictory requirements or missing access. Difficulty is not impossibility.

Judging rules:
- Judge the goal as written, not the effort. Ignore extra polish, untested edge cases, and work nobody asked for.
- One PASS output that shows the requested result is enough. Do not demand more proof than the goal needs.
- A FAIL call is a problem only when it concerns the goal; unrelated failures do not block a pass.
- A later FAIL can invalidate an earlier PASS. Use the latest state.
- If the agent claims success but no PASS call shows it, fail and say what output is missing.
- Keep the reason short, concrete, and about the goal.`;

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
  if (
    flat.includes("_met_") ||
    flat.includes("_done_") ||
    flat.includes("_pass_") ||
    flat.includes("_passed_") ||
    flat.includes("_complete_") ||
    flat.includes("_completed_")
  )
    return "met";
  return undefined;
}

/** An explicit first-line verdict, e.g. "met: 5 tests pass". */
function parseLine(text: string): Judgment | undefined {
  const [head = "", ...rest] = text.trim().split(/\n+/);
  const match =
    /^(not\s+yet|not\s+met|impossible|blocked|incomplete|met|pass(?:ed)?|done|complete(?:d)?|fail(?:ed)?)\b(?:\s*[:—-]\s*|\s+)?(.*)$/i.exec(
      head.trim(),
    );
  if (!match) return undefined;
  const token = match[1] ?? "";
  const verdict = /^(impossible|blocked)$/i.test(token)
    ? "impossible"
    : /^(not\s+yet|not\s+met|incomplete|fail(?:ed)?)$/i.test(token)
      ? "not_yet"
      : "met";
  if (!verdict) return undefined;
  const suffix = [match[2] ?? "", ...rest].join(" ").trim();
  return { verdict, reason: oneLine(suffix || head, 240) };
}

/** A text answer is only a fallback; the tools are the intended channel. */
function parseJudge(text: string): Judgment | undefined {
  const trimmed = text.trim();
  const start = trimmed.indexOf("{");
  const end = trimmed.lastIndexOf("}");
  if (start >= 0 && end > start) {
    try {
      const parsed = JSON.parse(trimmed.slice(start, end + 1)) as Record<string, unknown>;
      const verdict = normalizeVerdict(parsed.verdict);
      if (verdict) {
        return {
          verdict,
          reason:
            oneLine(typeof parsed.reason === "string" ? parsed.reason : "", 240) ||
            "No reason given.",
        };
      }
    } catch {
      // Fall through to the line form.
    }
  }
  return parseLine(trimmed);
}

/** Read the answer tool call, falling back to text for models that ignore tools. */
function parseAnswer(
  reply: AssistantMessage,
  input: JudgeInput,
): Judgment | undefined {
  for (const part of reply.content) {
    if (part.type !== "toolCall") continue;
    if (part.name !== PASS_TOOL && part.name !== FAIL_TOOL) continue;
    const reason = oneLine(
      typeof part.arguments.reason === "string" ? part.arguments.reason : "",
      300,
    );
    if (!reason) continue;
    if (part.name === PASS_TOOL)
      return hasPass(input)
        ? { verdict: "met", reason }
        : {
            verdict: "not_yet",
            reason: `The evaluator passed, but no PASS tool output shows the goal: ${reason}`,
          };
    return {
      verdict: part.arguments.impossible === true ? "impossible" : "not_yet",
      reason,
    };
  }

  const text = textParts(reply.content);
  const fallback = parseJudge(text);
  if (fallback?.verdict === "met" && !hasPass(input))
    return { verdict: "not_yet", reason: "No PASS tool output supports the met verdict." };
  return fallback;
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

  const loopCount = () =>
    `${iterations} loop${iterations === 1 ? "" : "s"}`;

  /** Local completion time, e.g. "2026-12-09 00:31". */
  const localTime = () =>
    new Date().toLocaleString("sv-SE", {
      dateStyle: "short",
      timeStyle: "short",
    });

  const finished = () => `${loopCount()} at ${localTime()}`;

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
    ctx.ui.notify(`Loop started (max ${MAX_LOOPS} loops, non-interactive).`, "info");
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

  /**
   * One judge call: the goal, the latest claim, the pass/fail calls, one answer
   * tool call. A silent model gets one retry with a larger budget.
   */
  const judge = async (
    ctx: ExtensionContext,
    input: JudgeInput,
  ): Promise<Judgment | undefined> => {
    if (!ctx.model || !current) return undefined;
    const controller = evalAbort ?? new AbortController();
    evalAbort = controller;
    const unbind = bindAbort(ctx, controller);
    try {
      for (let attempt = 0; attempt < 2; attempt += 1) {
        if (controller.signal.aborted) return undefined;
        const prompt =
          attempt === 0
            ? renderInput(input)
            : `${renderInput(input)}\n\nYour previous reply did not answer. Call ${PASS_TOOL} or ${FAIL_TOOL} now, with a reason.`;
        const reply = await ctx.modelRegistry.complete(
          ctx.model,
          {
            systemPrompt: JUDGE_PROMPT,
            messages: [{
              role: "user",
              content: prompt,
              timestamp: Date.now(),
            }],
            tools: ANSWER_TOOLS,
          },
          {
            maxTokens: JUDGE_MAX_TOKENS * (attempt + 1),
            temperature: 0,
            // Providers such as opencode-go reject requests without a session id.
            sessionId: ctx.sessionManager.getSessionId(),
            signal: controller.signal,
          },
        );
        if (
          reply.stopReason === "error" ||
          reply.stopReason === "aborted" ||
          reply.stopReason === "deferred"
        )
          return undefined;
        const judgment = parseAnswer(reply, input);
        if (judgment) return judgment;
      }
      return undefined;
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
        if (active)
          return stop(ctx, `Loop stopped after ${finished()} (manual).`);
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
    if (event.outcome === "aborted")
      return stop(ctx, `Loop stopped after ${finished()}: the run was aborted.`);
    if (event.outcome === "error")
      return stop(ctx, `Loop stopped after ${finished()}: the run ended with an error.`);

    const goal = current;
    phase = "eval";
    renderStatus(ctx);

    const input = judgeInput(goal, event.context.llmMessages);
    const judgment = await judge(ctx, input);
    if (runId !== generation) return;

    // There is no claim to fall back on, so a silent judge ends the loop.
    if (!judgment)
      return stop(
        ctx,
        ctx.signal?.aborted
          ? `Loop stopped after ${finished()}: the run was aborted.`
          : `Loop stopped after ${finished()}: the evaluator did not answer.`,
      );

    lastJudgment = judgment;
    iterations += 1;

    const conclude = (text: string, notice: string) => {
      stop(ctx, notice);
      return { entries: [...event.entries, entry(text)] };
    };

    if (judgment.verdict === "met")
      return conclude(
        `**Goal met after ${finished()}.** ${judgment.reason}`,
        `Goal met after ${finished()}.`,
      );

    if (judgment.verdict === "impossible")
      return conclude(
        `**Goal cannot be met after ${finished()}.** ${judgment.reason}`,
        `Goal cannot be met after ${finished()}: ${oneLine(judgment.reason, 160)}`,
      );

    if (iterations >= MAX_LOOPS)
      return conclude(
        `**Loop stopped at the ${MAX_LOOPS}-loop cap after ${finished()}.** Last: ${judgment.reason}`,
        `Loop stopped at the ${MAX_LOOPS}-loop cap after ${finished()}.`,
      );

    phase = "run";
    renderStatus(ctx);

    // A turn that only talked is a turn the loop cannot build on. Check the whole
    // iteration: a productive turn may end with a prose summary after its tools.
    const begin = lastUserIndex(event.context.llmMessages);
    const acted = event.context.llmMessages
      .slice(begin + 1)
      .some(
        (message) =>
          message.role === "assistant" &&
          message.content.some((part) => part.type === "toolCall"),
      );
    idleTurns = acted ? 0 : idleTurns + 1;
    if (idleTurns >= IDLE_LIMIT)
      return conclude(
        `**Loop stopped after ${finished()}.** ${IDLE_LIMIT} attempts in a row without a tool call. Last: ${judgment.reason}`,
        `Loop stopped after ${finished()}: ${IDLE_LIMIT} attempts with no tool call.`,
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
    if (event.aborted)
      return stop(ctx, `Loop stopped after ${finished()}: the run was aborted.`);
    if (generation !== settledGeneration) return; // a newer loop owns the next run
    stop(ctx, `Loop stopped after ${finished()}: the run settled without continuing.`);
  });

  // Don't leak loop state across /new, /resume, /fork or /reload.
  pi.on("session_start", (_event, ctx) => {
    lastJudgment = undefined;
    stop(ctx);
  });
}
