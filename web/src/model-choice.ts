// Model and reasoning effort per thread (#77): what each provider offers,
// and the last choice per provider, remembered in this browser. The daemon
// checks both again; these lists only feed the pickers.

export interface ModelChoice {
  /** null: the provider's (or preset's) default model. */
  model: string | null;
  /** null: the provider's default effort. */
  effort: string | null;
}

export interface ModelOption {
  id: string;
  label: string;
  note: string;
}

const MODELS: Record<string, ModelOption[]> = {
  claude: [
    { id: "opus", label: "Opus", note: "most capable" },
    { id: "sonnet", label: "Sonnet", note: "balanced" },
    { id: "haiku", label: "Haiku", note: "fastest" },
  ],
  codex: [],
};

/** The levels each provider takes, as the daemon checks them. */
const EFFORTS: Record<string, string[]> = {
  claude: ["low", "medium", "high", "xhigh", "max"],
  codex: ["minimal", "low", "medium", "high", "xhigh"],
};

const own = (o: object, key: string) => Object.prototype.hasOwnProperty.call(o, key);

export function modelOptions(provider: string): ModelOption[] {
  return own(MODELS, provider) ? MODELS[provider] : [];
}

export function effortOptions(provider: string): string[] {
  return own(EFFORTS, provider) ? EFFORTS[provider] : [];
}

/** A model id the daemon accepts: letters, digits and . _ - [ ], at most
 * 100, not starting with -. */
export function validModel(model: string): boolean {
  return /^[A-Za-z0-9._\-[\]]{1,100}$/.test(model) && !model.startsWith("-");
}

/** `choice` with anything the provider doesn't take dropped. */
export function cleanChoice(provider: string, choice: Partial<ModelChoice> | null | undefined): ModelChoice {
  const model = typeof choice?.model === "string" && validModel(choice.model) ? choice.model : null;
  const effort =
    typeof choice?.effort === "string" && effortOptions(provider).includes(choice.effort) ? choice.effort : null;
  return { model, effort };
}

/** Short text for a chip: "Default", "opus", "opus · high". */
export function choiceLabel(choice: ModelChoice): string {
  const model = choice.model ?? "Default";
  return choice.effort ? `${model} · ${choice.effort}` : model;
}

const KEY = "perch.models";

type Store = Pick<Storage, "getItem" | "setItem">;

function storage(): Store | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

function readAll(store: Store | null): Record<string, unknown> {
  try {
    const raw = JSON.parse(store?.getItem(KEY) ?? "null");
    return raw && typeof raw === "object" && !Array.isArray(raw) ? raw : {};
  } catch {
    return {};
  }
}

/** The last model and effort picked for `provider`, or the defaults. */
export function lastChoice(provider: string, store: Store | null = storage()): ModelChoice {
  const all = readAll(store);
  return cleanChoice(provider, own(all, provider) ? (all[provider] as Partial<ModelChoice>) : null);
}

/** Remember `choice` as the last one for `provider`. */
export function rememberChoice(provider: string, choice: ModelChoice, store: Store | null = storage()) {
  if (!own(EFFORTS, provider)) return;
  const all = readAll(store);
  all[provider] = cleanChoice(provider, choice);
  try {
    store?.setItem(KEY, JSON.stringify(all));
  } catch {
    // Not saved; the choice still applies to this start.
  }
}
