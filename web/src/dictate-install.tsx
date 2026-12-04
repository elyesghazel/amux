// Install the dictation engine and a Whisper model on the server (#72), from
// the composer's offer, Settings and the setup wizard. The daemon's plan
// (URLs, sizes, pinned hashes, folders) is shown first; confirming sends its
// hash back. Progress is asked for while the install runs.

import { useCallback, useEffect, useRef, useState } from "react";
import { visible } from "./agent";
import { type ModelSize, SIZES, dictationPrefs, dictationServer } from "./dictation";
import {
  type DictationPlan,
  type DictationSetup,
  engineText,
  missing,
  percent,
  progressText,
  size,
  working,
} from "./dictation-install";
import { usePrefsDictation } from "./dictate";
import type { ReplyResult, Request } from "./protocol";

type Ask = (req: Request) => Promise<ReplyResult>;

const POLL_MS = 700;

function unwrap<T>(result: ReplyResult): { value: T } | { error: string } {
  if ("Err" in result) return { error: result.Err };
  const value = result.Ok as { ok?: boolean; error?: string };
  if (value?.ok !== true) return { error: value?.error ?? "perch did not answer" };
  return { value: result.Ok as T };
}

export function DictationInstall({
  request,
  live,
  manage = false,
}: {
  request: Ask;
  live: boolean;
  /** Also list the models, to use or remove them. */
  manage?: boolean;
}) {
  const prefs = usePrefsDictation();
  const [setup, setSetup] = useState<DictationSetup | null>(null);
  const [model, setModel] = useState<ModelSize>(prefs.model);
  const [plan, setPlan] = useState<DictationPlan | null>(null);
  const [removing, setRemoving] = useState<ModelSize | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const seen = useRef<number | null>(null);

  const take = useCallback((next: DictationSetup) => {
    // Something was installed or removed: composers ask what works now.
    if (seen.current !== null && seen.current !== next.changes) dictationServer.changed();
    seen.current = next.changes;
    setSetup(next);
  }, []);
  const send = useCallback(
    async (req: Request) => {
      const reply = unwrap<DictationSetup>(await request(req));
      if ("error" in reply) setError(reply.error);
      else {
        setError(null);
        take(reply.value);
      }
      return !("error" in reply);
    },
    [request, take],
  );

  useEffect(() => {
    if (live) void send({ op: "dictation_setup" });
  }, [live, send]);
  const running = working(setup?.job ?? null);
  useEffect(() => {
    if (!live || !running) return;
    const timer = window.setTimeout(() => void send({ op: "dictation_setup" }), POLL_MS);
    return () => window.clearTimeout(timer);
  }, [live, running, setup, send]);

  if (!setup) {
    return <p className={error ? "remote-error" : "muted small"}>{error ? visible(error) : "Asking the server..."}</p>;
  }

  const job = setup.job;
  const review = async () => {
    setBusy(true);
    const reply = unwrap<DictationPlan>(await request({ op: "dictation_install", model }));
    setBusy(false);
    if ("error" in reply) setError(reply.error);
    else {
      setError(null);
      setPlan(reply.value);
    }
  };
  const confirm = async () => {
    if (!plan) return;
    setBusy(true);
    const wanted = plan.plan.model;
    if (await send({ op: "dictation_install", model: wanted, confirm: plan.confirm })) {
      dictationPrefs.set({ model: wanted });
    }
    setPlan(null);
    setBusy(false);
  };
  const remove = async (id: ModelSize) => {
    setRemoving(null);
    await send({ op: "dictation_remove", model: id });
  };
  const bytes = (id: ModelSize) => setup.models.find((m) => m.id === id)?.bytes;
  const have = setup.models.filter((m) => m.installed);

  return (
    <div className="dict-install">
      <p className="muted small">Engine: {engineText(setup)}.</p>
      {manage && setup.needs_model && have.length > 0 && (
        <ul className="dict-models" aria-label="Models on the server">
          {have.map((m) => (
            <li key={m.id}>
              <span>
                <b>{m.id}</b>
                {m.bytes ? <span className="faint"> {size(m.bytes)}</span> : null}
              </span>
              <span className="spacer" />
              {prefs.model === m.id ? (
                <span className="faint">In use</span>
              ) : (
                <button type="button" className="button quiet" onClick={() => dictationPrefs.set({ model: m.id })}>
                  Use
                </button>
              )}
              {!m.removable ? (
                <span className="faint" title="perch did not download this file: remove it on the server">
                  added by hand
                </span>
              ) : removing === m.id ? (
                <>
                  <button type="button" className="button quiet" onClick={() => setRemoving(null)}>
                    Keep
                  </button>
                  <button type="button" className="button" disabled={!live} onClick={() => void remove(m.id)}>
                    Delete {m.id}
                  </button>
                </>
              ) : (
                <button type="button" className="button quiet" disabled={!live || running} onClick={() => setRemoving(m.id)}>
                  Remove
                </button>
              )}
            </li>
          ))}
        </ul>
      )}
      {job && running ? (
        <div className="dict-progress">
          <p className="small" role="status">
            {progressText(job)}
          </p>
          <progress max={100} value={job.state === "checking" ? undefined : percent(job)} aria-label="Install progress" />
          <div className="dict-act">
            <button type="button" className="button quiet" disabled={!live} onClick={() => void send({ op: "dictation_cancel" })}>
              Cancel
            </button>
          </div>
        </div>
      ) : (
        <>
          {job?.state === "done" && <p className="small">Installed. The mic works now.</p>}
          {job?.state === "cancelled" && <p className="small muted">Install cancelled; nothing was kept.</p>}
          {job?.state === "failed" && (
            <p className="remote-error" role="alert">
              Install failed: {visible(job.error ?? "unknown reason")}
            </p>
          )}
          {setup.enabled && setup.needs_model && (setup.engine.source !== "none" || setup.engine.installable) && (
            <div className="dict-act">
              <label className="set-sub">
                Model
                <select
                  value={model}
                  onChange={(e) => {
                    setModel(e.target.value as ModelSize);
                    setPlan(null);
                  }}
                >
                  {SIZES.map((id) => (
                    <option key={id} value={id}>
                      {id}
                      {bytes(id) ? `, ${size(bytes(id)!)}` : ""}
                      {setup.models.some((m) => m.id === id && m.installed) ? " (on the server)" : ""}
                    </option>
                  ))}
                </select>
              </label>
              {!plan && missing(setup, model) && (
                <button type="button" className="button" disabled={!live || busy} onClick={() => void review()}>
                  Install...
                </button>
              )}
            </div>
          )}
          {setup.enabled && !setup.needs_model && missing(setup, model) && !plan && (
            <div className="dict-act">
              <button type="button" className="button" disabled={!live || busy} onClick={() => void review()}>
                Install...
              </button>
            </div>
          )}
          {!setup.enabled && <p className="muted small">Dictation is turned off in the server's config.toml.</p>}
        </>
      )}
      {plan && !running && (
        <div className="prov-plan" aria-label="Install plan">
          <p className="small">
            perch downloads {size(plan.plan.bytes)} to the server and keeps a file only if its size and SHA-256 match:
          </p>
          <ul className="dict-plan">
            {plan.plan.items.map((item) => (
              <li key={item.what}>
                <b>
                  {visible(item.name)}, {size(item.bytes)}
                </b>
                <code>{visible(item.url)}</code>
                <span className="faint">
                  SHA-256 <code>{item.sha256}</code>
                </span>
                <span className="faint">
                  to <code>{visible(item.to)}</code>
                </span>
              </li>
            ))}
          </ul>
          {plan.plan.notes.map((note) => (
            <p key={note} className="small muted">
              {visible(note)}
            </p>
          ))}
          <div className="dict-act">
            <button type="button" className="button quiet" disabled={busy} onClick={() => setPlan(null)}>
              Cancel
            </button>
            <button type="button" className="button primary" disabled={!live || busy} onClick={() => void confirm()}>
              Download and install
            </button>
          </div>
        </div>
      )}
      {error && (
        <p className="remote-error" role="alert">
          {visible(error)}
        </p>
      )}
    </div>
  );
}
