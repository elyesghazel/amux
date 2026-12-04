// Dictation (#63): what the page keeps and sends. A recording is turned into
// the one format the daemon takes (16 kHz mono 16-bit WAV) in memory, sent
// to this page's own daemon and dropped; nothing of it is stored here.

export type ModelSize = "tiny" | "base" | "small" | "medium" | "large-v3";
export type Language = "auto" | "de" | "en";

export interface DictationPrefs {
  model: ModelSize;
  language: Language;
  /** Send the text at once instead of leaving it in the box. */
  send: boolean;
}

export const SIZES: ModelSize[] = ["tiny", "base", "small", "medium", "large-v3"];
export const LANGUAGES: Language[] = ["auto", "de", "en"];
export const SAMPLE_RATE = 16000;
const KEY = "perch.dictation";
export const defaultPrefs: DictationPrefs = { model: "small", language: "auto", send: false };

export function readPrefs(raw: string | null): DictationPrefs {
  try {
    const saved = JSON.parse(raw ?? "null") as Partial<DictationPrefs> | null;
    return {
      model: SIZES.find((s) => s === saved?.model) ?? defaultPrefs.model,
      language: LANGUAGES.find((l) => l === saved?.language) ?? defaultPrefs.language,
      send: saved?.send === true,
    };
  } catch {
    return defaultPrefs;
  }
}

const listeners = new Set<() => void>();
let current: DictationPrefs | null = null;

export const dictationPrefs = {
  get(): DictationPrefs {
    if (!current) {
      try {
        current = readPrefs(localStorage.getItem(KEY));
      } catch {
        current = defaultPrefs;
      }
    }
    return current;
  },
  set(change: Partial<DictationPrefs>) {
    current = { ...dictationPrefs.get(), ...change };
    try {
      localStorage.setItem(KEY, JSON.stringify(current));
    } catch {
      // Not saved; still applied for this page.
    }
    listeners.forEach((l) => l());
  },
  subscribe(listener: () => void) {
    listeners.add(listener);
    return () => void listeners.delete(listener);
  },
};

let version = 0;
const watchers = new Set<() => void>();

/** What the server can do changed (#72): whoever shows it asks again. */
export const dictationServer = {
  version: () => version,
  changed() {
    version += 1;
    watchers.forEach((l) => l());
  },
  subscribe(listener: () => void) {
    watchers.add(listener);
    return () => void watchers.delete(listener);
  },
};

export interface Status {
  available: boolean;
  reason: string | null;
  engine: string;
  models: { id: ModelSize; installed: boolean }[];
  maxSeconds: number;
  /** The server can be given what it is missing (#72). */
  installable: boolean;
}

/** What `GET /dictate` answered, or null when this device may not dictate
 * (view scope, not paired, an older daemon). */
export function parseStatus(body: unknown): Status | null {
  const b = body as Record<string, unknown> | null;
  if (!b || b.ok !== true || !Array.isArray(b.models)) return null;
  return {
    available: b.available === true,
    reason: typeof b.reason === "string" ? b.reason : null,
    engine: typeof b.engine === "string" ? b.engine : "Whisper",
    models: (b.models as { id?: unknown; installed?: unknown }[]).flatMap((m) => {
      const id = SIZES.find((s) => s === m.id);
      return id ? [{ id, installed: m.installed === true }] : [];
    }),
    installable: b.installable === true,
    maxSeconds: typeof b.max_seconds === "number" && b.max_seconds > 0 ? b.max_seconds : 300,
  };
}

export async function fetchStatus(): Promise<Status | null> {
  try {
    const response = await fetch("/dictate", { cache: "no-store" });
    return response.ok ? parseStatus(await response.json()) : null;
  } catch {
    return null;
  }
}

/** The chosen model if the server has it, else the nearest one it has. */
export function pickModel(status: Status, wanted: ModelSize): ModelSize {
  const has = (id: ModelSize) => status.models.some((m) => m.id === id && m.installed);
  if (has(wanted)) return wanted;
  const others: ModelSize[] = ["small", "base", "medium", "tiny", "large-v3"];
  return others.find(has) ?? wanted;
}

/** 16 kHz mono samples as a WAV file with a plain 44-byte header. */
export function encodeWav(samples: Float32Array): ArrayBuffer {
  const data = samples.length * 2;
  const out = new ArrayBuffer(44 + data);
  const view = new DataView(out);
  const text = (at: number, value: string) => {
    for (let i = 0; i < value.length; i++) view.setUint8(at + i, value.charCodeAt(i));
  };
  text(0, "RIFF");
  view.setUint32(4, 36 + data, true);
  text(8, "WAVEfmt ");
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, 1, true);
  view.setUint32(24, SAMPLE_RATE, true);
  view.setUint32(28, SAMPLE_RATE * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  text(36, "data");
  view.setUint32(40, data, true);
  for (let i = 0; i < samples.length; i++) {
    const s = Math.max(-1, Math.min(1, samples[i] || 0));
    view.setInt16(44 + i * 2, Math.round(s < 0 ? s * 0x8000 : s * 0x7fff), true);
  }
  return out;
}

export type Transcript = { Ok: string } | { Err: string };

export async function transcribe(
  wav: ArrayBuffer,
  model: ModelSize,
  language: Language,
  signal: AbortSignal,
): Promise<Transcript> {
  try {
    const response = await fetch(`/dictate?model=${model}&language=${language}`, {
      method: "PUT",
      body: wav,
      signal,
      cache: "no-store",
    });
    const answer = (await response.json().catch(() => null)) as
      | { ok?: boolean; text?: unknown; error?: unknown }
      | null;
    if (response.ok && answer?.ok && typeof answer.text === "string") return { Ok: answer.text };
    return {
      Err: typeof answer?.error === "string" ? answer.error : `perch refused the recording (${response.status})`,
    };
  } catch {
    return { Err: signal.aborted ? "cancelled" : "transcription failed: not connected" };
  }
}

/** The box after dictating: the new text after what was there. */
export function appended(box: string, spoken: string): string {
  if (!box.trim()) return spoken;
  return `${box.replace(/\s+$/, "")} ${spoken}`;
}

export function clock(seconds: number): string {
  const s = Math.floor(seconds);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}
