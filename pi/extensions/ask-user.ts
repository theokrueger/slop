/**
 * ask_user — ask the user one question, with optional short choices.
 *
 * The whole surface is `question` plus an optional list of option strings. The
 * TUI dialog always has a freeform line and always allows multi-select (space),
 * so there is nothing to configure and no way to construct a dead end: the user
 * can ignore the options and type anything. RPC has no custom components, so it
 * uses a single-select dialog with a freeform row. Escape cancels the call.
 */

import type {
  ExtensionAPI,
  ExtensionContext,
  ExtensionUIContext,
} from "@earendil-works/pi-coding-agent";
import {
  Input,
  Key,
  matchesKey,
  Text,
  truncateToWidth,
  visibleWidth,
  wrapTextWithAnsi,
} from "@earendil-works/pi-tui";
import { Type } from "typebox";

const FREEFORM_LABEL = "Type your own answer...";
/** RPC fallback row; `ui.select` only returns strings. */
const RPC_FREEFORM_LABEL = "Other (type your own answer)";

/** What the user picked. */
type Response =
  | { kind: "selection"; selections: string[] }
  | { kind: "text"; text: string };

interface AskDetails {
  cancelled: boolean;
  answer?: string;
}

/** One row of the dialog: an option or the inline freeform field. */
type Row = { kind: "option"; index: number } | { kind: "freeform" };

const describe = (question: string, options: string[]): string =>
  options.length > 0
    ? `${question}\n\nOptions:\n${options.map((o) => `- ${o}`).join("\n")}`
    : question;

/** Accept plain strings, and tolerate `{title, description}` objects from models. */
function toOptions(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((option) => {
    if (typeof option === "string") {
      const text = option.trim();
      return text ? [text] : [];
    }
    if (option && typeof option === "object" && "title" in option) {
      const { title, description } = option as {
        title?: unknown;
        description?: unknown;
      };
      const name = typeof title === "string" ? title.trim() : "";
      if (!name) return [];
      const detail = typeof description === "string" ? description.trim() : "";
      return [detail ? `${name} — ${detail}` : name];
    }
    return [];
  });
}

/**
 * One dialog for a question with choices. Options and the freeform field share
 * one list: space toggles an option, enter submits (or picks the highlighted
 * option when nothing is toggled), and typing jumps into the freeform field.
 */
function choiceDialog(
  ui: ExtensionUIContext,
  question: string,
  options: string[],
  signal: AbortSignal | undefined,
): Promise<Response | null> {
  // `ui.custom()` snapshots the editor text when the dialog opens and writes it
  // back when the dialog closes, which discards edits made while it was open
  // (for example an external editor opened with C-g that saves mid-dialog).
  // Remember the draft at close time and put it back over the stale snapshot.
  let draftAtClose: string | undefined;
  return ui.custom<Response | null>(
    (tui, theme, keybindings, done) => {
      const input = new Input({
        prompt: "",
        placeholder: FREEFORM_LABEL,
        placeholderStyle: (text) => theme.fg("dim", text),
      });
      const rows: Row[] = options.map((_, index) => ({
        kind: "option",
        index,
      }));
      rows.push({ kind: "freeform" });

      const freeformRow = rows.length - 1;
      const chosen = new Set<number>();

      let cursor = 0;
      let message: string | undefined;
      let focused = false;
      let closed = false;
      let cache: { width: number; lines: string[] } | undefined;

      const row = () => rows[cursor];
      const refresh = () => {
        cache = undefined;
        tui.requestRender();
      };
      const close = (result: Response | null) => {
        if (closed) return;
        closed = true;
        signal?.removeEventListener("abort", onAbort);
        draftAtClose = ui.getEditorText();
        done(result);
      };
      const onAbort = () => close(null);

      const syncFocus = () => {
        input.focused = focused && row()?.kind === "freeform";
      };
      const move = (delta: number) => {
        cursor = (cursor + delta + rows.length) % rows.length;
        message = undefined;
        syncFocus();
        refresh();
      };
      const toggle = (index: number) => {
        if (chosen.has(index)) chosen.delete(index);
        else chosen.add(index);
        refresh();
      };
      const submitSelections = () =>
        close({
          kind: "selection",
          selections: options.filter((_, index) => chosen.has(index)),
        });
      const submit = () => {
        const current = row();
        if (current?.kind === "freeform") {
          const text = input.getValue().trim();
          if (text) return close({ kind: "text", text });
        }
        if (chosen.size > 0) return submitSelections();
        if (current?.kind === "option") {
          const choice = options[current.index];
          if (choice) return close({ kind: "selection", selections: [choice] });
        }
        message = "Type an answer, or select an option.";
        refresh();
      };

      /** Printable input jumps into the freeform field instead of requiring Enter. */
      const typeInto = (data: string) => {
        if (data === " " || /^[\x00-\x1f\x7f]/.test(data)) return;
        cursor = freeformRow;
        message = undefined;
        syncFocus();
        input.handleInput(data);
        refresh();
      };

      const handleInput = (data: string) => {
        if (keybindings.matches(data, "tui.select.up")) return move(-1);
        if (keybindings.matches(data, "tui.select.down")) return move(1);
        if (keybindings.matches(data, "tui.select.confirm") || data === "\n") {
          return submit();
        }
        if (matchesKey(data, Key.escape)) {
          if (row()?.kind === "freeform" && input.getValue()) {
            input.setValue("");
            return refresh();
          }
          return close(null);
        }
        if (keybindings.matches(data, "tui.select.cancel")) return close(null);

        const current = row();
        if (current?.kind === "freeform") {
          input.handleInput(data);
          return refresh();
        }
        if (data === " " && current?.kind === "option") {
          return toggle(current.index);
        }
        typeInto(data);
      };

      const render = (width: number): string[] => {
        if (cache?.width === width) return cache.lines;

        const lines: string[] = [];
        const add = (prefix: string, text: string) => {
          const indent = visibleWidth(prefix);
          const wrapped = wrapTextWithAnsi(text, Math.max(1, width - indent));
          const pad = " ".repeat(indent);
          wrapped.forEach((line, index) =>
            lines.push(`${index === 0 ? prefix : pad}${line}`),
          );
        };

        lines.push(theme.fg("dim", "─".repeat(width)));
        add(" ", theme.fg("accent", theme.bold(question)));
        lines.push("");

        rows.forEach((item, index) => {
          const active = index === cursor;
          const prefix = active ? theme.fg("accent", "→ ") : "  ";

          if (item.kind === "option") {
            const choice = options[item.index];
            if (!choice) return;
            const box = chosen.has(item.index)
              ? theme.fg("success", "[x] ")
              : theme.fg("muted", "[ ] ");
            add(prefix, box + theme.fg(active ? "accent" : "text", choice));
            return;
          }

          const indent = visibleWidth(prefix);
          if (active) {
            const [line = ""] = input.render(Math.max(1, width - indent));
            lines.push(prefix + line);
          } else {
            const value = input.getValue();
            const label = value
              ? theme.fg("text", value)
              : theme.fg("dim", FREEFORM_LABEL);
            lines.push(
              prefix + truncateToWidth(label, Math.max(1, width - indent)),
            );
          }
        });

        lines.push("");
        add(
          " ",
          theme.fg("dim", "↑↓ move • space toggle • enter submit • esc cancel"),
        );
        if (message) add(" ", theme.fg("warning", message));
        lines.push(theme.fg("dim", "─".repeat(width)));

        cache = { width, lines };
        return lines;
      };

      if (signal?.aborted) close(null);
      else signal?.addEventListener("abort", onAbort, { once: true });

      return {
        get focused() {
          return focused;
        },
        set focused(value: boolean) {
          focused = value;
          syncFocus();
        },
        render,
        handleInput,
        invalidate() {
          cache = undefined;
        },
        dispose() {
          signal?.removeEventListener("abort", onAbort);
        },
      };
    },
    { blocked: { kind: "question", message: question } },
  ).then((result) => {
    // The host has restored the pre-dialog snapshot by now; re-apply a draft that
    // changed while the dialog was open (cancel and abort count too).
    if (draftAtClose !== undefined && ui.getEditorText() !== draftAtClose) {
      ui.setEditorText(draftAtClose);
    }
    return result;
  });
}

/** Ask one question. Returns null when the user cancels or the call aborts. */
function askOne(
  ui: ExtensionUIContext,
  mode: ExtensionContext["mode"],
  question: string,
  options: string[],
  signal: AbortSignal | undefined,
): Promise<Response | null> {
  if (signal?.aborted) return Promise.resolve(null);

  if (options.length > 0) {
    // custom() is TUI-only and returns undefined in RPC mode, so use the
    // native dialog and append a freeform row to keep the same contract.
    if (mode !== "tui") {
      return ui
        .select(question, [...options, RPC_FREEFORM_LABEL], { signal })
        .then(async (choice) => {
          if (choice === undefined) return null;
          if (choice !== RPC_FREEFORM_LABEL) {
            return { kind: "selection" as const, selections: [choice] };
          }
          const text = (
            await ui.input(question, "Type your answer...", { signal })
          )?.trim();
          return text ? { kind: "text" as const, text } : null;
        });
    }
    return choiceDialog(ui, question, options, signal);
  }

  // No options: the dialog is just one text field, so use the built-in input.
  return ui.input(question, "Type your answer...", { signal }).then((text) => {
    const value = text?.trim();
    return value ? { kind: "text", text: value } : null;
  });
}

export default function askUser(pi: ExtensionAPI) {
  const parameters = Type.Object({
    question: Type.String({
      description:
        "The question to ask, including any context the user needs to answer it.",
    }),
    options: Type.Optional(
      Type.Array(Type.String(), {
        description:
          'Optional short choices, e.g. ["Postgres", "SQLite"]. Omit for an open-ended question; the user can always type a custom answer.',
      }),
    ),
  });

  pi.registerTool({
    name: "ask_user",
    label: "Ask User",
    // Asks the user, so only the model may call it; codemode scripts cannot open prompts.
    exposure: "model-only",
    description:
      "Ask the user one question. Include the context they need in the question text. Options are plain strings and are only a convenience: the user can always ignore them and type a freeform answer.",
    promptSnippet:
      "Ask the user one focused question, with optional short choices and always a freeform answer",
    promptGuidelines: [
      "Ask one question per call; fold the context needed to answer into the question text.",
      "Pass options as short plain strings, and only when a small set of choices is genuinely useful. Omit them for open-ended questions.",
    ],
    // Block other tool calls in the same turn until the user answers, so
    // side-effecting tools cannot run before the prompt is seen.
    executionMode: "sequential",
    parameters,

    async execute(_toolCallId, params, signal, onUpdate, ctx) {
      const question =
        typeof params.question === "string" ? params.question.trim() : "";
      if (!question) throw new Error("ask_user needs a non-empty `question`.");
      const options = toOptions(params.options);

      if (!ctx.hasUI)
        throw new Error(
          `ask_user requires interactive mode. Ask the user directly:\n\n${describe(question, options)}`,
        );
      if (signal?.aborted) {
        return {
          content: [{ type: "text", text: "Cancelled" }],
          details: { cancelled: true } satisfies AskDetails,
        };
      }

      onUpdate?.({
        content: [{ type: "text", text: "Waiting for user input..." }],
        details: { cancelled: false } satisfies AskDetails,
      });

      const response = await askOne(ctx.ui, ctx.mode, question, options, signal);
      if (!response) {
        return {
          content: [{ type: "text", text: "User cancelled the question" }],
          details: { cancelled: true } satisfies AskDetails,
        };
      }

      const answer =
        response.kind === "text"
          ? response.text
          : response.selections.join(", ");
      return {
        content: [{ type: "text", text: `User answered: ${answer}` }],
        details: { cancelled: false, answer } satisfies AskDetails,
      };
    },

    // One muted line instead of the generic `ask_user question="…"` header.
    renderCall(args, theme) {
      const question =
        typeof args.question === "string" ? args.question.trim() : "";
      return new Text(question ? theme.fg("muted", question) : "", 0, 0);
    },
  });
}
