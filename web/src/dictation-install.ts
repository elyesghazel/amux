// Installing the dictation engine and a model (#72): what the daemon answers
// and how it is put into words. The daemon alone knows the URLs and hashes.

import type { ModelSize } from "./dictation.ts";

export interface SetupModel {
  id: ModelSize;
  bytes: number | null;
  installed: boolean;
  /** perch downloaded it, so perch may remove it. */
  removable: boolean;
}

export interface SetupJob {
  model: ModelSize;
  what: "engine" | "model";
  state: "downloading" | "checking" | "done" | "failed" | "cancelled";
  received: number;
  total: number;
  error: string | null;
}

export interface DictationSetup {
  ok: true;
  enabled: boolean;
  engine: {
    source: "config" | "path" | "perch" | "none";
    path: string | null;
    version: string | null;
    installable: boolean;
  };
  needs_model: boolean;
  models_dir: string | null;
  models: SetupModel[];
  job: SetupJob | null;
  /** Counts finished installs and removals. */
  changes: number;
}

export interface InstallItem {
  what: "engine" | "model";
  name: string;
  url: string;
  bytes: number;
  sha256: string;
  to: string;
}

export interface DictationPlan {
  ok: true;
  plan: { model: ModelSize; items: InstallItem[]; bytes: number; notes: string[] };
  confirm: string;
}

export function size(bytes: number): string {
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1)} GB`;
  if (bytes >= 1e6) return `${Math.round(bytes / 1e6)} MB`;
  return `${Math.max(1, Math.round(bytes / 1e3))} KB`;
}

export function working(job: SetupJob | null): boolean {
  return job?.state === "downloading" || job?.state === "checking";
}

export function percent(job: SetupJob): number {
  if (job.total <= 0) return 0;
  return Math.max(0, Math.min(100, Math.floor((job.received / job.total) * 100)));
}

export function progressText(job: SetupJob): string {
  const what = job.what === "engine" ? "the engine" : `the ${job.model} model`;
  if (job.state === "checking") return `Checking ${what}...`;
  return `Downloading ${what}: ${size(job.received)} of ${size(job.total)} (${percent(job)}%)`;
}

/** Whether installing with `model` would get anything. */
export function missing(setup: DictationSetup, model: ModelSize): boolean {
  const engine = setup.engine.source === "none";
  if (engine && !setup.engine.installable) return false;
  const has = setup.models.some((m) => m.id === model && m.installed);
  return engine || (setup.needs_model && !has);
}

/** Where the engine comes from, in words. */
export function engineText(setup: DictationSetup): string {
  const { source, version, installable } = setup.engine;
  if (source === "perch") return `whisper.cpp ${version ?? ""}, installed by perch`.replace(" ,", ",");
  if (source === "path") return "whisper-cli found on the server's PATH";
  if (source === "config") return "the command set in the server's config.toml";
  return installable
    ? "none on the server yet"
    : "none, and perch has no build for this machine: install whisper.cpp on the server";
}
