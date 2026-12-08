/**
 * Subagents — delegate work to a child agent with its own context window.
 *
 *   subagent({ agent: "scout", task: "Map how session persistence works." })
 *       → ▶ scout-1 dispatched
 *   subagent({ ids: ["scout-1"] })
 *       → the summary, once that run finishes
 *
 * Dispatch returns a handle immediately, so the parent keeps working and awaits
 * only when it needs a result. Awaiting claims the results, so they are not also
 * delivered as messages; a run nobody awaits reports back on its own. Sibling
 * calls in one message run in parallel.
 *
 * Agents are markdown files in ./agents and ~/.pi/agent/agents; a user file
 * replaces a built-in with the same name. An agent names a model tier, and the
 * tier decides the model (`/subagent select`):
 *
 *   /subagent                          current tier models
 *   /subagent select                   pick each tier with a filterable list
 *   /subagent select cheap <model>     set one tier directly
 *   /subagent select cheap inherit     back to the session's model
 *   /subagent select reset             every tier inherits
 */

import type {
  ExtensionAPI,
  ExtensionContext,
} from "@earendil-works/pi-coding-agent";
import type { SelectItem } from "@earendil-works/pi-tui";
import { Type } from "typebox";

import { discoverAgents, formatCatalog } from "./agents.ts";
import { type Outcome, runSubagent } from "./dispatch.ts";
import { FilterList } from "./picker.ts";
import {
  TIERS,
  type Tier,
  type TierModels,
  loadTiers,
  modelId,
  parseTier,
  saveTiers,
} from "./tiers.ts";

const STATUS_KEY = "30subagents";
/** Session bus channel the TPS footer listens on (see tokens-per-sec.ts). */
const TPS_EVENT = "tps:tokens";
const RESULT_TYPE = "subagent-result";
const ICON = { completed: "✓", aborted: "■", failed: "✗" };
/** Settled summaries stay readable by handle, but a long session must not keep all of them. */
const MAX_KEPT = 100;
/** Answers a picker can return besides a tier or model id. */
const INHERIT = "inherit";
const RESET = "reset";
const MANUAL = "type a model id…";
const USAGE = `/subagent select <${TIERS.join("|")}> <provider/model|inherit>\n/subagent select reset`;
/** First-word completions, and the reason each exists. */
const SUBCOMMANDS = [
  { value: "status", description: "tier models and running subagents" },
  { value: "select", description: "set the model for each tier" },
];

/** One dispatched child, from spawn to summary. */
interface Run {
  id: string;
  agent: string;
  tier?: Tier;
  model?: string;
  controller: AbortController;
  /** Resolves when the child exits; never rejects, because runSubagent reports failures. */
  promise: Promise<Outcome>;
  settled: boolean;
  outcome?: Outcome;
  /** A waiter claimed the result, so it must not also arrive as a message. */
  awaited: boolean;
  /** Whether the summary went out as a message, so an interrupted wait can finish the job. */
  delivered: boolean;
}

export default function (pi: ExtensionAPI) {
  /** Every run this session dispatched, by handle, including settled ones. */
  const runs = new Map<string, Run>();
  /** Runs outlive the turn that started them, so they own a controller to stop them. */
  const running = new Set<AbortController>();
  /** Runs in flight; its value is the footer count. */
  let inflight = 0;
  let seq = 0;
  // Runs finish outside a tool call, so keep the newest context for the footer.
  let lastCtx: ExtensionContext | undefined;

  // Extension statuses render in the footer's default (light) text color, so the
  // label is passed through unwrapped — no dim/bold.
  const paint = () => {
    if (!lastCtx) return;
    try {
      lastCtx.ui.setStatus(
        STATUS_KEY,
        inflight > 0 ? `${inflight} subagent(s)` : undefined,
      );
    } catch {
      // Session replaced mid-flight: there is no footer left to update.
    }
  };

  const end = () => {
    inflight = Math.max(0, inflight - 1);
    paint();
  };

  /** Hand a finished run that nobody awaited back to the session as a message. */
  const deliver = (run: Run) => {
    if (!run.outcome) return;
    run.delivered = true;
    try {
      pi.sendMessage(
        {
          customType: RESULT_TYPE,
          content: `Subagent ${run.id} finished.\n\n${summarize(run.id, run.outcome)}`,
          display: true,
          details: { ...run.outcome, id: run.id },
        },
        // Start a turn when idle; queue behind the current one when busy.
        { triggerTurn: true, deliverAs: "followUp" },
      );
    } catch {
      // Session replaced or shutting down: the result has nowhere to go.
    }
  };

  /** Watch a dispatched run to its end: delivery and the footer follow from it. */
  const launch = (run: Run) => {
    void run.promise
      .then((outcome) => {
        run.outcome = outcome;
        run.settled = true;
        // A waiter takes ownership of the result; everyone else gets a message.
        if (!run.awaited) deliver(run);
      })
      .finally(() => {
        running.delete(run.controller);
        end();
      });
  };

  /** Forget the oldest settled handles first, never a run still in flight. */
  const prune = () => {
    if (runs.size <= MAX_KEPT) return;
    for (const [id, run] of runs) {
      if (runs.size <= MAX_KEPT) break;
      if (run.settled) runs.delete(id);
    }
  };

  /** Mode 1: spawn a child and return its handle. */
  const dispatch = (params: { agent?: string; task?: string }, ctx: ExtensionContext) => {
    const agents = discoverAgents();
    const name = typeof params.agent === "string" ? params.agent.trim() : "";
    const agent = agents.find((candidate) => candidate.name === name);
    if (!agent) {
      const known = agents.map((entry) => entry.name).join(", ") || "(none)";
      return failure(`Unknown subagent "${name}". Available: ${known}.`);
    }
    const task = typeof params.task === "string" ? params.task.trim() : "";
    if (!task) return failure("`task` must be a non-empty string when dispatching.");

    // Precedence: the agent's own pin, its tier's model, then the session's.
    const tiers = loadTiers();
    const tiered = agent.tier ? tiers[agent.tier] : undefined;
    const model =
      agent.model ?? tiered ?? (ctx.model ? modelId(ctx.model) : undefined);
    // A pinned or tiered model may not support the parent's thinking level.
    const thinking =
      agent.thinking ??
      (agent.model || tiered ? undefined : ctx.thinkingLevel);

    const id = `${agent.name}-${++seq}`;
    const controller = new AbortController();
    const promise = runSubagent({
      agent,
      task,
      cwd: ctx.cwd,
      model,
      thinking,
      // The run outlives this tool call; Esc on the parent turn does not kill it.
      signal: controller.signal,
      // The child is another process with its own (disabled) bus, so forward
      // its output tokens here for the session-wide TPS footer.
      onTokens: (tokens: number) =>
        pi.events.emit(TPS_EVENT, { tokens, source: `subagent:${agent.name}` }),
    });
    const run: Run = {
      id,
      agent: agent.name,
      tier: agent.tier,
      model,
      controller,
      promise,
      settled: false,
      awaited: false,
      delivered: false,
    };

    runs.set(id, run);
    prune();
    running.add(controller);
    inflight += 1;
    paint();
    launch(run);

    const route = [agent.name, run.tier, run.model].filter(Boolean).join(" · ");
    return {
      content: [
        {
          type: "text" as const,
          text: `▶ ${id} dispatched (${route})\n\nRunning asynchronously. Call subagent with { "ids": ["${id}"] } to wait for the summary; otherwise it arrives as a message.`,
        },
      ],
      details: {
        id,
        agent: agent.name,
        status: "running" as const,
        tier: run.tier,
        model: run.model,
      },
    };
  };

  /** Mode 2: claim the results of dispatched runs and wait for them. */
  const awaitRuns = async (ids: string[], signal: AbortSignal | undefined) => {
    const selected: Run[] = [];
    const unknown: string[] = [];
    for (const id of ids) {
      const run = runs.get(id);
      if (run) selected.push(run);
      else unknown.push(id);
    }

    if (selected.length === 0) {
      const known = [...runs.keys()].join(", ") || "(none)";
      return failure(
        `Nothing to await. ${unknown.length > 0 ? `Unknown handle: ${unknown.join(", ")}.` : "No handles were given."} Dispatched: ${known}.`,
      );
    }

    // Claim before waiting: a fast run must not also deliver a message.
    for (const run of selected) run.awaited = true;

    const finished = await waitFor(selected, signal);
    if (!finished) {
      // Esc ends the wait, not the children: those still running go back to
      // message delivery, and a run that settled mid-abort is delivered now.
      for (const run of selected) {
        if (run.settled) {
          if (!run.delivered) deliver(run);
        } else {
          run.awaited = false;
        }
      }
      return {
        content: [
          {
            type: "text" as const,
            text: `⏸ Stopped waiting for ${selected.map((run) => run.id).join(", ")}\n\nThe subagents keep running; their summaries will arrive as messages.`,
          },
        ],
        details: { ids, status: "running" as const },
      };
    }

    const failed = finished.some(({ outcome }) => outcome.status !== "completed");
    const missing =
      unknown.length > 0
        ? `Unknown handle(s) ignored: ${unknown.join(", ")}.\n\n`
        : "";
    return {
      content: [
        {
          type: "text" as const,
          text:
            missing +
            finished
              .map(({ run, outcome }) => summarize(run.id, outcome))
              .join("\n\n---\n\n"),
        },
      ],
      details: {
        results: finished.map(({ run, outcome }) => ({
          id: run.id,
          agent: run.agent,
          status: outcome.status,
        })),
      },
      isError: failed,
    };
  };

  pi.registerTool({
    name: "subagent",
    label: "Subagent",
    description: [
      "Delegate work to a specialized subagent in one of two modes:",
      "",
      "- Dispatch: pass `agent` and `task`. Returns a handle immediately and keeps working in the background.",
      "- Await: pass `ids` from dispatch. Blocks until those runs finish and returns their summaries.",
      "",
      "A run you never await reports back as a message when it finishes; awaiting claims the result so it is not delivered twice.",
      "Call this tool several times in one message to dispatch subagents in parallel.",
      "Give each subagent a self-contained task: it cannot see this conversation.",
      "",
      "Available subagents:",
      formatCatalog(discoverAgents()),
    ].join("\n"),
    promptGuidelines: [
      "Dispatch when you can keep working, and await the handles when you need the results before continuing.",
    ],
    parameters: Type.Object({
      agent: Type.Optional(
        Type.String({ description: "Dispatch mode: name of the subagent to run." }),
      ),
      task: Type.Optional(
        Type.String({
          description:
            "Dispatch mode: self-contained instruction for the subagent. Include the files or symbols to start from, constraints, and the exact shape of the answer you need back.",
        }),
      ),
      ids: Type.Optional(
        Type.Array(Type.String(), {
          description:
            'Await mode: handles returned by dispatch, for example ["scout-1", "worker-2"].',
        }),
      ),
    }),

    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      lastCtx = ctx;
      const ids = Array.isArray(params.ids)
        ? [
            ...new Set(
              params.ids
                .filter((id): id is string => typeof id === "string")
                .map((id) => id.trim()),
            ),
          ].filter(Boolean)
        : [];
      if (ids.length > 0) return awaitRuns(ids, signal);
      return dispatch(params, ctx);
    },
  });

  // ── `/subagent` — tiers ───────────────────────────────────────────────────

  /** Model ids the pickers and completions offer. Completions get no context, so this is cached. */
  let known: string[] = [];
  const catalogue = (ctx: ExtensionContext): string[] => {
    const models = ctx.scopedModels.length
      ? ctx.scopedModels.map((entry) => entry.model)
      : ctx.modelRegistry.getAvailable();
    // A tier may name a model the catalogue does not list (a virtual model).
    const configured = Object.values(loadTiers()).filter(
      (id): id is string => Boolean(id),
    );
    return [...new Set([...models.map(modelId), ...configured])].sort((a, b) =>
      a.localeCompare(b),
    );
  };
  pi.on("session_start", (_event, ctx) => {
    known = catalogue(ctx);
  });

  /**
   * A dialog list: filterable in the TUI, the plain selector elsewhere, because
   * `ctx.ui.custom()` needs a terminal component.
   */
  const pick = (
    title: string,
    items: SelectItem[],
    ctx: ExtensionContext,
  ): Promise<string | undefined> =>
    ctx.mode === "tui"
      ? ctx.ui.custom<string | undefined>(
          (_tui, theme, keybindings, done) =>
            new FilterList(title, items, theme, keybindings, done),
        )
      : ctx.ui.select(
          title,
          items.map((item) => item.value),
        );

  /** Ask which tier to configure; undefined when cancelled or already reset. */
  const askTier = async (ctx: ExtensionContext): Promise<Tier | undefined> => {
    const tiers = loadTiers();
    const picked = await pick(
      "Subagent tiers",
      [
        ...TIERS.map((tier) => ({
          value: tier,
          label: tier,
          description: tiers[tier] ?? "inherit (session model)",
        })),
        { value: RESET, label: "Reset all tiers" },
      ],
      ctx,
    );
    if (picked !== RESET) return parseTier(picked);

    saveTiers({});
    ctx.ui.notify("Every tier inherits the session's model again.", "info");
    return undefined;
  };

  /** Ask which model a tier should use; undefined when cancelled. */
  const askModel = async (
    tier: Tier,
    ctx: ExtensionContext,
  ): Promise<string | undefined> => {
    const picked = await pick(
      `${tier}: which model?`,
      [
        { value: INHERIT, label: "inherit (session model)" },
        ...known.map((id) => ({ value: id, label: id })),
        { value: MANUAL, label: MANUAL },
      ],
      ctx,
    );
    if (picked !== MANUAL) return picked;

    const typed = (
      await ctx.ui.input(`provider/model for ${tier}`, "anthropic/claude-sonnet-4-5")
    )?.trim();
    return typed || undefined;
  };

  /** Persist one tier's model; undefined clears it back to inherit. */
  const save = (tier: Tier, model: string | undefined, ctx: ExtensionContext) => {
    const tiers = loadTiers();
    if (model) tiers[tier] = model;
    else delete tiers[tier];
    saveTiers(tiers);
    ctx.ui.notify(`Tier ${tier} → ${model ?? "inherit (session model)"}`, "info");
  };

  /**
   * `/subagent select` — one model per tier.
   *
   * Naming both the tier and the model settles it without a dialog, which is
   * also the only form available when the session has no dialog-capable UI.
   */
  const select = async (rest: string[], ctx: ExtensionContext) => {
    const [name, value] = rest;

    if (name === RESET) {
      saveTiers({});
      ctx.ui.notify("Every tier inherits the session's model again.", "info");
      return;
    }

    const named = parseTier(name);
    if (name && !named) {
      ctx.ui.notify(`Unknown tier "${name}".\n\n${USAGE}`, "warning");
      return;
    }

    if (named && value !== undefined) {
      save(named, value === INHERIT ? undefined : value, ctx);
      return;
    }

    if (!ctx.hasUI) {
      ctx.ui.notify(`This mode needs the model spelled out.\n\n${USAGE}`, "warning");
      return;
    }

    const tier = named ?? (await askTier(ctx));
    if (!tier) return;

    const model = await askModel(tier, ctx);
    if (model === undefined) return;
    save(tier, model === INHERIT ? undefined : model, ctx);
  };

  pi.registerCommand("subagent", {
    description:
      "Subagent tiers: /subagent status · /subagent select [tier] [model]",
    getArgumentCompletions: (prefix) => {
      const [word, tier, ...rest] = prefix.trimStart().split(/\s+/);

      // Still typing the subcommand; accepting one adds the space for its arguments.
      if (tier === undefined) {
        return SUBCOMMANDS.filter(({ value }) =>
          value.startsWith(word ?? ""),
        ).map(({ value, description }) => ({
          value: `${value} `,
          label: value,
          description,
        }));
      }

      if (word !== "select") return null;

      if (rest.length === 0) {
        const tiers = loadTiers();
        return TIERS.filter((name) => name.startsWith(tier)).map((name) => ({
          value: `select ${name} `,
          label: name,
          description: tiers[name] ?? "inherit (session model)",
        }));
      }

      // The third word is the model; parseTier rejects anything but a tier there.
      if (rest.length > 1 || !parseTier(tier)) return null;
      const query = rest[0].toLowerCase();
      return [INHERIT, ...known]
        .filter((id) => id.toLowerCase().includes(query))
        .map((id) => ({ value: `select ${tier} ${id}`, label: id }));
    },
    handler: async (args, ctx) => {
      known = catalogue(ctx);
      const [verb, ...rest] = args.trim().split(/\s+/).filter(Boolean);

      if (!verb || verb === "status") {
        ctx.ui.notify(status(ctx, inflight), "info");
        return;
      }

      if (verb === "select") {
        await select(rest, ctx);
        return;
      }

      ctx.ui.notify(
        `Unknown subcommand "${verb}".\n\nUse /subagent status or /subagent select [tier] [model].`,
        "warning",
      );
    },
  });

  // Runs are not tied to the turn that started them.
  pi.on("session_shutdown", () => {
    for (const controller of running) controller.abort();
    running.clear();
    runs.clear();
    inflight = 0;
    seq = 0;
    paint();
  });
}

const failure = (text: string) => ({
  content: [{ type: "text" as const, text: `✗ subagent failed\n\n${text}` }],
  details: { status: "failed" as const },
  isError: true,
});

/**
 * The awaited outcomes, or undefined when the turn was interrupted first.
 * Interruption only ends the wait: the runs themselves are left alone.
 */
function waitFor(
  runs: Run[],
  signal?: AbortSignal,
): Promise<{ run: Run; outcome: Outcome }[] | undefined> {
  const done = Promise.all(
    runs.map(async (run) => ({ run, outcome: await run.promise })),
  );
  if (!signal) return done;
  if (signal.aborted) return Promise.resolve(undefined);

  return new Promise<{ run: Run; outcome: Outcome }[] | undefined>((resolve) => {
    const onAbort = () => resolve(undefined);
    signal.addEventListener("abort", onAbort, { once: true });
    void done.then((results) => {
      signal.removeEventListener("abort", onAbort);
      resolve(results);
    });
  });
}

/** Header plus body: the whole result in one string, for tool results and messages. */
function summarize(id: string, outcome: Outcome): string {
  const turns = `${outcome.turns} ${outcome.turns === 1 ? "turn" : "turns"}`;
  const header = `${ICON[outcome.status]} ${id} ${outcome.status} · ${duration(
    outcome.durationMs,
  )} · ${turns} · $${outcome.cost.toFixed(4)}`;
  // A run that failed late still shows what it managed to say.
  const body =
    [outcome.error, outcome.output].filter(Boolean).join("\n\n") ||
    "(no output)";
  return `${header}\n\n${body}`;
}

function duration(ms: number): string {
  if (ms < 1_000) return `${ms}ms`;
  if (ms < 60_000) return `${(ms / 1_000).toFixed(1)}s`;
  return `${Math.floor(ms / 60_000)}m${Math.round((ms % 60_000) / 1_000)}s`;
}

/** The tier mapping, plus how many children are running right now. */
function status(ctx: ExtensionContext, inflight: number): string {
  const tiers: TierModels = loadTiers();
  const width = Math.max(...TIERS.map((tier) => tier.length));
  const inherit = `inherit${ctx.model ? ` (${modelId(ctx.model)})` : ""}`;
  return [
    `Subagent tiers${inflight > 0 ? ` · ${inflight} running` : ""}`,
    ...TIERS.map(
      (tier) => `${tier.padEnd(width + 2)}${tiers[tier] ?? inherit}`,
    ),
  ].join("\n");
}
