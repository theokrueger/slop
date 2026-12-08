/**
 * Model tiers.
 *
 * An agent names a tier (`cheap`, `standard`, `deep`) instead of a model, and
 * the tier decides which model its child process runs on. One mapping therefore
 * moves every agent on that tier, which is why it lives in a JSON file and not
 * in eight markdown files. Precedence per dispatch is:
 *
 *   agent's `model:` frontmatter → its tier's model → the session's model
 *
 * A tier with no model configured inherits, so the extension changes nothing
 * until models are chosen with `/subagent select`.
 */

import * as fs from "node:fs";
import * as path from "node:path";

import { getAgentDir } from "@earendil-works/pi-coding-agent";

export const TIERS = ["cheap", "standard", "deep"] as const;
export type Tier = (typeof TIERS)[number];
/** Configured models by tier; a missing tier inherits the session's model. */
export type TierModels = Partial<Record<Tier, string>>;

const FILE = "subagent-tiers.json";

/** `provider/model`, the form `--model` and the model pickers both use. */
export const modelId = (model: { provider: string; id: string }): string =>
  `${model.provider}/${model.id}`;

/** The canonical tier for a name, case-insensitively, or undefined. */
export function parseTier(value: unknown): Tier | undefined {
  if (typeof value !== "string") return undefined;
  const name = value.trim().toLowerCase();
  return TIERS.find((tier) => tier === name);
}

/** Read on demand, so `/subagent select` applies to the next dispatch. */
export function loadTiers(): TierModels {
  let raw: unknown;
  try {
    raw = JSON.parse(fs.readFileSync(file(), "utf8"));
  } catch {
    // Missing or malformed: every tier inherits rather than failing a dispatch.
    return {};
  }
  if (typeof raw !== "object" || raw === null) return {};

  const tiers: TierModels = {};
  for (const tier of TIERS) {
    const model = (raw as Record<string, unknown>)[tier];
    if (typeof model === "string" && model.trim()) tiers[tier] = model.trim();
  }
  return tiers;
}

export function saveTiers(tiers: TierModels): void {
  const target = file();
  fs.mkdirSync(path.dirname(target), { recursive: true });
  // Write then rename: a half-written file would read back as "all inherit".
  const tmp = `${target}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, `${JSON.stringify(tiers, null, 2)}\n`);
  fs.renameSync(tmp, target);
}

function file(): string {
  return path.join(getAgentDir(), FILE);
}
