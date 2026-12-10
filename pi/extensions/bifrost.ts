/**
 * Bifrost provider for Pi.
 *
 * `/login bifrost` asks for the gateway URL and API key, then discovers the
 * model catalog through Bifrost's OpenAI-compatible `GET /models` endpoint.
 * The URL is stored with the key, so logging in again repoints Pi at a
 * different gateway. BIFROST_URL / BIFROST_API_KEY also work without a login.
 */

import {
  createProvider,
  type Model,
  openAICompletionsApi,
  type ThinkingLevelMap,
} from "@earendil-works/pi-ai/compat";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const PROVIDER = "bifrost";
const DEFAULT_BASE_URL = "http://localhost:8080/openai/v1";
const DISCOVERY_TIMEOUT_MS = 20_000;
const DEFAULT_CONTEXT_WINDOW = 128_000;
const DEFAULT_MAX_TOKENS = 8_192;

interface RemoteModel {
  id?: string;
  name?: string;
  normalized_name?: string;
  context_window?: number;
  context_length?: number;
  max_output_tokens?: number;
  architecture?: { output_modalities?: string[] };
  /** Capability flags Bifrost does not send today; honored if a gateway starts sending them. */
  reasoning?: boolean;
  supports_reasoning?: boolean;
  capabilities?: { reasoning?: boolean };
}

/**
 * Families that reason. Bifrost's `GET /models` reports no capability flags, so the id is the
 * only signal; keep the patterns narrow so models that reject `reasoning_effort` stay off.
 */
const REASONING_ID_PATTERNS: readonly RegExp[] = [
  /gpt-[5-9](?:[-.]|$)/u,
  /(?:^|[/-])o[1-9](?:$|[-.])/u,
  /claude/u,
  /kimi-k/iu,
  /deepseek-(?:r\d|v[4-9])/iu,
  /glm-5/iu,
  /qwen3/iu,
  /mimo/iu,
  /grok-4/iu,
  /gemini-(?:2\.5|3)/iu,
  /minimax-m/iu,
];

/**
 * Level maps verified against a live gateway. `off` is left unmapped where disabling is not
 * portable: OpenRouter answers "Reasoning is mandatory for this endpoint" for some models, and no
 * `off` value sends nothing, which every route accepts. `openai` stays unmapped because its
 * accepted efforts could not be verified here.
 */
const THINKING_LEVEL_MAPS: readonly { route: RegExp; map: ThinkingLevelMap }[] = [
  { route: /^deepinfra-openai\//u, map: { off: "none", xhigh: "xhigh", max: "max" } },
  { route: /^anthropic\//u, map: { off: "none", xhigh: "xhigh", max: "max" } },
  { route: /^openrouter\//u, map: { xhigh: "xhigh", max: "max" } },
];

function thinkingLevelMapFor(id: string): ThinkingLevelMap | undefined {
  return THINKING_LEVEL_MAPS.find(({ route }) => route.test(id))?.map;
}

/** Accept bare host:port and append Bifrost's OpenAI mount unless a `/v1` URL is given. */
function normalizeBaseUrl(value: string): string {
  let input = value.trim();
  if (!input) throw new Error("Bifrost URL is required");
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(input)) input = `http://${input}`;

  const url = new URL(input);
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error("Bifrost URL must use http:// or https://");
  }
  let path = url.pathname.replace(/\/+$/u, "").replace(/\/(?:chat\/completions|models)$/u, "");
  if (!/\/v1$/u.test(path)) {
    path = /\/openai$/u.test(path) ? `${path}/v1` : `${path}/openai/v1`;
  }
  url.pathname = path;
  return url.toString().replace(/\/$/u, "");
}

function isChatModel(value: RemoteModel): boolean {
  const outputs = value.architecture?.output_modalities;
  if (!outputs || outputs.length === 0) return true;
  return outputs.some((output) => {
    const normalized = output.toLowerCase();
    return normalized === "text" || normalized === "chat";
  });
}

function positive(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : undefined;
}

/** Prefer a capability flag if the gateway ever sends one, otherwise fall back to the id. */
function isReasoningModel(value: RemoteModel, id: string): boolean {
  const hinted = value.reasoning ?? value.supports_reasoning ?? value.capabilities?.reasoning;
  if (typeof hinted === "boolean") return hinted;
  return REASONING_ID_PATTERNS.some((pattern) => pattern.test(id));
}

function toModel(value: RemoteModel, baseUrl: string): Model<"openai-completions"> | undefined {
  const id = value.id?.trim();
  if (!id || !isChatModel(value)) return undefined;
  const contextWindow =
    positive(value.context_window) ?? positive(value.context_length) ?? DEFAULT_CONTEXT_WINDOW;
  const reasoning = isReasoningModel(value, id);
  const thinkingLevelMap = reasoning ? thinkingLevelMapFor(id) : undefined;
  return {
    id,
    name: value.normalized_name ?? value.name ?? id,
    provider: PROVIDER,
    api: "openai-completions",
    baseUrl,
    reasoning,
    ...(thinkingLevelMap ? { thinkingLevelMap } : {}),
    input: ["text"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow,
    maxTokens: Math.min(contextWindow, positive(value.max_output_tokens) ?? DEFAULT_MAX_TOKENS),
  };
}

async function discoverModels(
  baseUrl: string,
  apiKey: string,
  signal: AbortSignal,
): Promise<Model<"openai-completions">[]> {
  const response = await fetch(`${baseUrl}/models`, {
    headers: { accept: "application/json", authorization: `Bearer ${apiKey}` },
    signal: AbortSignal.any([signal, AbortSignal.timeout(DISCOVERY_TIMEOUT_MS)]),
  });
  if (!response.ok) {
    throw new Error(`Bifrost model discovery failed (${response.status})`);
  }
  const body = (await response.json()) as { data?: RemoteModel[] } | null;
  if (!body || !Array.isArray(body.data)) {
    throw new Error("Bifrost model discovery returned an invalid response");
  }
  const models = body.data
    .map((value) => toModel(value, baseUrl))
    .filter((model): model is Model<"openai-completions"> => model !== undefined);
  return [...new Map(models.map((model) => [model.id, model])).values()];
}

export default function (pi: ExtensionAPI) {
  const provider = createProvider<"openai-completions">({
    id: PROVIDER,
    name: "Bifrost",
    baseUrl: DEFAULT_BASE_URL,
    auth: {
      apiKey: {
        name: "Bifrost connection",
        async login({ prompt }) {
          const url = normalizeBaseUrl(
            await prompt({
              type: "text",
              message: "Bifrost URL",
              placeholder: DEFAULT_BASE_URL,
            }),
          );
          const apiKey = (await prompt({ type: "secret", message: "API key" })).trim();
          return { type: "api_key", key: apiKey || "none", env: { BIFROST_URL: url } };
        },
        async resolve({ ctx, credential }) {
          const url = credential?.env?.BIFROST_URL ?? (await ctx.env("BIFROST_URL"));
          if (!url) return undefined;
          const baseUrl = normalizeBaseUrl(url);
          const apiKey =
            credential?.key ?? (await ctx.env("BIFROST_API_KEY")) ?? "none";
          return {
            auth: { apiKey, baseUrl },
            env: { BIFROST_URL: baseUrl },
            source: credential ? "stored Bifrost connection" : "BIFROST_URL",
          };
        },
      },
    },
    models: [],
    async fetchModels(context) {
      const credential =
        context.credential?.type === "api_key" ? context.credential : undefined;
      const url = credential?.env?.BIFROST_URL ?? process.env.BIFROST_URL;
      if (!url) return [];
      const apiKey = credential?.key ?? process.env.BIFROST_API_KEY ?? "none";
      return discoverModels(normalizeBaseUrl(url), apiKey, context.signal);
    },
    api: openAICompletionsApi(),
  });

  pi.registerProvider(provider);
}
