/**
 * `/retry` — continue the session after an abort.
 *
 *   /retry   re-issue the model request without adding anything to the conversation
 *
 * Escape aborts a run but leaves the partial response in context. /retry starts a
 * new run with a hidden trigger message (the only way the extension API can start
 * a run). The request that the trigger starts cannot be altered before it is sent,
 * so a `context` handler strips the trigger from that one request. `turn_end` then
 * records a context edit that omits the trigger from every later request, without
 * rewriting the transcript or replaying the prompt. The model sees the same
 * messages as the previous attempt — no nudge, no duplicate entries, a plain retry.
 */

import type { AgentMessage } from "@earendil-works/pi-agent-core";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const CUSTOM_TYPE = "retry-continue";

const TRIGGER = "/retry";

function isRetryTrigger(message: AgentMessage): boolean {
  return (
    message.role === "custom" &&
    (message as { customType?: string }).customType === CUSTOM_TYPE
  );
}

export default function (pi: ExtensionAPI) {
  // Hide the trigger from the request it starts. Returning the same list when
  // nothing was removed keeps Pi from replaying the prompt and tool declarations.
  pi.on("context", (event) => {
    const messages = event.messages.filter(
      (message) => !isRetryTrigger(message),
    );
    return messages.length === event.messages.length ? undefined : { messages };
  });

  // Once the trigger has started its run, a context edit omits it from future
  // requests. This is the native replacement for keeping every request filtered.
  pi.on("turn_end", (event, ctx) => {
    const branch = ctx.sessionManager.getBranch();
    const edited = new Set<string>();
    for (const entry of branch)
      if (entry.type === "context_edit") edited.add(entry.targetId);
    for (const draft of event.entries)
      if (draft.type === "context_edit") edited.add(draft.targetId);

    const triggers = branch.filter(
      (entry) =>
        entry.type === "custom_message" &&
        entry.customType === CUSTOM_TYPE &&
        !edited.has(entry.id),
    );
    if (triggers.length === 0) return;

    return {
      entries: [
        ...event.entries,
        ...triggers.map((entry) => ({
          type: "context_edit" as const,
          targetId: entry.id,
          replacement: null,
        })),
      ],
    };
  });

  pi.registerCommand("retry", {
    description: "Retry the last request.",
    handler: async (_args, ctx) => {
      if (!ctx.isIdle()) {
        ctx.ui.notify(
          "Still running: /retry only continues an idle session.",
          "warning",
        );
        return;
      }
      pi.sendMessage(
        { customType: CUSTOM_TYPE, content: TRIGGER, display: false },
        { triggerTurn: true },
      );
    },
  });
}
