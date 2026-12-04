// The first-run setup wizard (#35): agent accounts, remote access, pairing a
// phone, memory, defaults, dictation (#72) and notifications. Every step only asks the daemon;
// it decides and says why it refuses. Signing in happens in a terminal pane
// running the provider's own CLI, so perch never sees a token.

import { useCallback, useEffect, useState } from "react";

import { DictationInstall } from "./dictate-install";
import { Dialog } from "./palette";
import type {
  MemoryMode,
  NotifyStatus,
  PairCode,
  Presets,
  ReplyResult,
  Request,
  SetupStatus,
} from "./protocol";
import { SuggestedProviders } from "./provider-install";
import { Qr, RemoteSetup, useRemote } from "./remote";
import { leaveRemoteWarning, pairOffer, shareablePairUrl, type RemoteChoice } from "./remote-pair";

type Ask = (req: Request) => Promise<ReplyResult>;
type Target = "claude" | "codex" | "tailscale";

export const SETUP_STEPS = [
  "Agent accounts",
  "Remote access",
  "Pair a phone",
  "Memory",
  "Defaults",
  "Dictation",
  "Notifications",
] as const;
export type SetupStep = (typeof SETUP_STEPS)[number];

const DONE_KEY = "perch.setup.done";

/** Whether this browser finished or skipped the wizard. */
export function setupDone(): boolean {
  try {
    return localStorage.getItem(DONE_KEY) === "1";
  } catch {
    return true;
  }
}

function markDone() {
  try {
    localStorage.setItem(DONE_KEY, "1");
  } catch {
    // Private mode: the wizard shows again next time, nothing breaks.
  }
}

/** `{ok, error}` replies come inside `Ok`; a refused request is `Err`. */
function unwrap<T>(result: ReplyResult): { value: T } | { error: string } {
  if ("Err" in result) return { error: result.Err };
  const value = result.Ok as { ok?: boolean; error?: string };
  if (value?.ok !== true) return { error: value?.error ?? "perch did not answer" };
  return { value: result.Ok as T };
}

function useSetupStatus(request: Ask, live: boolean) {
  const [status, setStatus] = useState<SetupStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const check = useCallback(async () => {
    setChecking(true);
    const reply = unwrap<SetupStatus>(await request({ op: "setup_status" }));
    setChecking(false);
    if ("error" in reply) setError(reply.error);
    else {
      setError(null);
      setStatus(reply.value);
    }
  }, [request]);
  useEffect(() => {
    if (live) void check();
  }, [live, check]);
  return { status, error, checking, check };
}

function Foot({
  onBack,
  onNext,
  next = "Continue",
  disabled,
}: {
  onBack?(): void;
  onNext(): void;
  next?: string;
  disabled?: boolean;
}) {
  return (
    <div className="wz-foot">
      {onBack && (
        <button type="button" className="button quiet" onClick={onBack}>
          Back
        </button>
      )}
      <span className="spacer" />
      <button type="button" className="button primary" disabled={disabled} onClick={onNext}>
        {next}
      </button>
    </div>
  );
}

function Accounts({
  setup,
  request,
  live,
  onSignIn,
  onNext,
}: {
  setup: ReturnType<typeof useSetupStatus>;
  request: Ask;
  live: boolean;
  onSignIn(target: Target): void;
  onNext(): void;
}) {
  const { status, error, checking, check } = setup;
  return (
    <div className="wzd-m">
      <h2>Agent accounts</h2>
      <p className="muted">
        perch runs the agent CLIs installed on this machine. Logging in opens a terminal pane with the CLI&apos;s own
        sign-in: follow the link and code there, then check again.
      </p>
      <div className="set-g">
        {!status && <p className="muted small">{error ?? "Checking this machine..."}</p>}
        {status?.providers.map((p) => (
          <div key={p.id} className="wzd-row">
            <span>
              <b>{p.name}</b>
              <span className="faint">
                {!p.installed
                  ? (p.error ?? "not installed")
                  : [p.version, p.signed_in ? (p.plan ?? "signed in") : p.signed_in === false ? "not signed in" : p.error]
                      .filter(Boolean)
                      .join(" · ")}
              </span>
            </span>
            {p.installed && p.signed_in ? (
              <span className="wzd-ok">Signed in</span>
            ) : (
              <button type="button" className="button" disabled={!p.installed} onClick={() => onSignIn(p.id)}>
                Log in
              </button>
            )}
          </div>
        ))}
        {status && error && (
          <p className="remote-error" role="alert">
            {error}
          </p>
        )}
      </div>
      <div>
        <button type="button" className="button quiet" disabled={checking} onClick={() => void check()}>
          {checking ? "Checking..." : "Check again"}
        </button>
      </div>
      <SuggestedProviders request={request} live={live} />
      <Foot onNext={onNext} />
    </div>
  );
}

function Pair({
  request,
  live,
  picked,
  onRemote,
  onBack,
  onNext,
}: {
  request: Ask;
  live: boolean;
  /** What the remote step had picked, to warn when it was left without turning it on. */
  picked: RemoteChoice | null;
  onRemote(): void;
  onBack(): void;
  onNext(): void;
}) {
  const remote = useRemote(request, live);
  const [code, setCode] = useState<PairCode | null>(null);
  const status = remote.status;
  const offer = status ? pairOffer(status) : null;
  const warning = picked && status ? leaveRemoteWarning(picked, status) : null;
  // A code whose link points at this machine is useless on a phone: never show it as a QR.
  const shown = code && shareablePairUrl(code.pair_url) ? code : null;
  const pair = async () => {
    const next = await remote.pair("full");
    setCode(next);
  };
  return (
    <div className="wzd-m">
      <h2>Pair your phone</h2>
      {!status || !offer ? (
        <p className="muted small">{remote.error ?? "Loading..."}</p>
      ) : offer.kind === "off" ? (
        <>
          <p className={warning ? "remote-error" : "muted"} role={warning ? "alert" : undefined}>
            {warning ?? offer.reason} Turn it on in the remote access step, or skip this.
          </p>
          <div>
            <button type="button" className="button" onClick={onRemote}>
              Set up remote access
            </button>
          </div>
        </>
      ) : (
        <>
          <p className="muted">
            Scan the code with the phone&apos;s camera or open the link on it. The code works once and expires in 5
            minutes. The phone gets full access; pair view-only devices in Settings, Remote access.
          </p>
          <div className="pair-row">
            {shown?.qr ? (
              <Qr qr={shown.qr} label={`Pairing QR code for ${shown.pair_url}`} />
            ) : (
              <div className="qr qr-empty" aria-hidden="true" />
            )}
            <div className="pair-c">
              {shown && (
                <>
                  <div className="pair-code">
                    <b className="mono">{shown.code}</b>
                  </div>
                  <span className="faint mono small wzd-url">{shown.pair_url}</span>
                </>
              )}
              {code && !shown && (
                <p className="remote-error" role="alert">
                  perch answered with a link only this machine can open. Check remote access, then try again.
                </p>
              )}
              <div className="pair-act">
                <button
                  type="button"
                  className="button primary"
                  disabled={!status.can_control}
                  onClick={() => void pair()}
                >
                  {code ? "New code" : "Show a pairing code"}
                </button>
              </div>
              {!status.can_control && <p className="set-note">{status.control_error}</p>}
            </div>
          </div>
          {status.devices.length > 0 && (
            <p className="muted small">Paired: {status.devices.map((d) => d.label).join(", ")}</p>
          )}
        </>
      )}
      {remote.error && (
        <p className="remote-error" role="alert">
          {remote.error}
        </p>
      )}
      <Foot onBack={onBack} onNext={onNext} next={shown ? "Continue" : "Skip"} />
    </div>
  );
}

const MEMORY_MODES: { key: MemoryMode; name: string; text: string }[] = [
  { key: "off", name: "Off", text: "Agents remember nothing between threads." },
  {
    key: "ask",
    name: "Ask",
    text: "After a turn with a preference, decision or fact, perch suggests saving it. Nothing is saved without you.",
  },
  { key: "automatic", name: "Automatic", text: "perch saves such facts after the turn and offers Undo." },
];

function Memory({ request, live, onBack, onNext }: { request: Ask; live: boolean; onBack(): void; onNext(): void }) {
  const [mode, setMode] = useState<MemoryMode | null>(null);
  const [available, setAvailable] = useState(true);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (!live) return;
    void request({ op: "memory", action: "list" }).then((reply) => {
      const body = "Ok" in reply ? (reply.Ok as { mode?: MemoryMode; available?: boolean; error?: string }) : null;
      if (body?.mode) {
        setMode(body.mode);
        setAvailable(body.available !== false);
      } else setError("Err" in reply ? reply.Err : (body?.error ?? "perch did not answer"));
    });
  }, [live, request]);
  const pick = async (next: MemoryMode) => {
    if (!mode || next === mode) return;
    const reply = await request({ op: "memory", action: "set_mode", mode: next, expect: mode });
    const body = "Ok" in reply ? (reply.Ok as { mode?: MemoryMode; error?: string }) : null;
    if (body?.mode) {
      setMode(body.mode);
      setError(null);
    } else setError("Err" in reply ? reply.Err : (body?.error ?? "perch did not answer"));
  };
  return (
    <div className="wzd-m">
      <h2>Memory</h2>
      <p className="muted">
        Memory is a folder with one file per fact. Saved memories go to the provider with future prompts from the same
        folder. You can search, edit and delete them in Settings, Memory.
      </p>
      <div className="set-g">
        {MEMORY_MODES.map((m) => (
          <label key={m.key} className={`set-opt${mode === m.key ? " is-on" : ""}${!available ? " is-off" : ""}`}>
            <input
              type="radio"
              name="memory-mode"
              value={m.key}
              checked={mode === m.key}
              disabled={!available || !mode}
              onChange={() => void pick(m.key)}
            />
            <span>
              <b>
                {m.name}
                {m.key === "off" && <span className="rec">default</span>}
              </b>
              <span>{m.text}</span>
            </span>
          </label>
        ))}
      </div>
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
      <Foot onBack={onBack} onNext={onNext} />
    </div>
  );
}

/** Modes a new agent may start in from the wizard; never bypass or auto. */
const SAFE_MODES: Record<string, { key: string; name: string }[]> = {
  claude: [
    { key: "default", name: "Ask before edits" },
    { key: "acceptEdits", name: "Accept edits" },
    { key: "plan", name: "Plan first" },
  ],
  codex: [
    { key: "default", name: "Ask when needed" },
    { key: "untrusted", name: "Ask for everything" },
    { key: "read-only", name: "Read only" },
  ],
};

function Defaults({
  request,
  presets,
  onSaved,
  onBack,
  onNext,
}: {
  request: Ask;
  presets: Presets | null;
  onSaved(): void;
  onBack(): void;
  onNext(): void;
}) {
  const [preset, setPreset] = useState(presets?.default ?? "");
  const [model, setModel] = useState("");
  const [mode, setMode] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const chosen = presets?.presets.find((p) => p.name === preset);
  const modes = chosen?.agent ? (SAFE_MODES[chosen.agent] ?? []) : [];
  useEffect(() => {
    if (!preset && presets) setPreset(presets.default);
  }, [presets, preset]);
  useEffect(() => {
    setModel(chosen?.model ?? "");
    const current = chosen?.permission_mode ?? "";
    setMode(modes.some((m) => m.key === current) ? current : "");
  }, [chosen?.name]);
  const save = async () => {
    setBusy(true);
    const reply = unwrap<{ default: string }>(
      await request({
        op: "setup_defaults",
        preset,
        ...(chosen?.agent && model.trim() ? { model: model.trim() } : {}),
        ...(chosen?.agent && mode ? { mode } : {}),
      }),
    );
    setBusy(false);
    if ("error" in reply) {
      setError(reply.error);
      return;
    }
    setError(null);
    onSaved();
    onNext();
  };
  return (
    <div className="wzd-m">
      <h2>Defaults</h2>
      <p className="muted">
        What a new workspace starts with. perch writes this to config.toml; edit it there for anything more.
      </p>
      {!presets ? (
        <p className="muted small">Loading presets...</p>
      ) : (
        <div className="wzd-fields">
          <label className="set-field">
            <span>Start new workspaces with</span>
            <select value={preset} onChange={(e) => setPreset(e.target.value)}>
              {presets.presets.map((p) => (
                <option key={p.name} value={p.name}>
                  {p.name}
                </option>
              ))}
            </select>
          </label>
          {chosen?.agent && (
            <>
              <label className="set-field">
                <span>Model</span>
                <input
                  className="mono"
                  value={model}
                  maxLength={64}
                  placeholder="the CLI's default"
                  onChange={(e) => setModel(e.target.value)}
                />
              </label>
              <label className="set-field">
                <span>Permission mode</span>
                <select value={mode} onChange={(e) => setMode(e.target.value)}>
                  <option value="">The CLI&apos;s default</option>
                  {modes.map((m) => (
                    <option key={m.key} value={m.key}>
                      {m.name}
                    </option>
                  ))}
                </select>
              </label>
            </>
          )}
        </div>
      )}
      {chosen?.agent && (
        <p className="muted small">Bypass and auto modes are never a default: pick them per thread when you need them.</p>
      )}
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
      <Foot onBack={onBack} onNext={() => void save()} next={busy ? "Saving..." : "Save"} disabled={busy || !preset} />
    </div>
  );
}

function bytes(b64url: string): Uint8Array<ArrayBuffer> {
  const b64 = b64url.replace(/-/g, "+").replace(/_/g, "/");
  const raw = atob(b64 + "=".repeat((4 - (b64.length % 4)) % 4));
  const out = new Uint8Array(new ArrayBuffer(raw.length));
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
  return out;
}

/** Whether this browser can take Web Push here (secure context, PWA APIs). */
function pushSupported(): boolean {
  return window.isSecureContext && "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
}

/** Register the service worker and subscribe it with the daemon's VAPID key. */
async function subscribePush(request: Ask, key: string): Promise<string | null> {
  if ((await Notification.requestPermission()) !== "granted") return "Notifications are blocked in this browser.";
  const reg = await navigator.serviceWorker.register("/sw.js", { scope: "/" });
  await navigator.serviceWorker.ready;
  const want = bytes(key);
  let sub = await reg.pushManager.getSubscription();
  // A subscription made for an older key of the daemon gets every push refused.
  const had = sub?.options.applicationServerKey;
  if (sub && (!had || new Uint8Array(had).join() !== want.join())) {
    await sub.unsubscribe().catch(() => undefined);
    sub = null;
  }
  sub ??= await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: want });
  const json = sub.toJSON();
  const p256dh = json.keys?.p256dh;
  const auth = json.keys?.auth;
  if (!json.endpoint || !p256dh || !auth) return "The browser gave no push subscription.";
  const reply = unwrap<unknown>(await request({ op: "push_subscribe", endpoint: json.endpoint, p256dh, auth }));
  if ("error" in reply) {
    await sub.unsubscribe().catch(() => undefined);
    return reply.error;
  }
  return null;
}

function Notifications({
  request,
  live,
  onBack,
  onDone,
}: {
  request: Ask;
  live: boolean;
  onBack(): void;
  onDone(): void;
}) {
  const [status, setStatus] = useState<NotifyStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [subscribed, setSubscribed] = useState(false);
  const [ntfy, setNtfy] = useState("");
  const [token, setToken] = useState("");
  const refresh = useCallback(async () => {
    const reply = unwrap<NotifyStatus>(await request({ op: "notify_status" }));
    if ("error" in reply) setError(reply.error);
    else {
      setStatus(reply.value);
      setNtfy(reply.value.ntfy.url ?? "");
    }
  }, [request]);
  useEffect(() => {
    if (live) void refresh();
  }, [live, refresh]);
  useEffect(() => {
    if (!pushSupported()) return;
    void navigator.serviceWorker
      .getRegistration("/")
      .then((reg) => reg?.pushManager.getSubscription())
      .then((sub) => setSubscribed(!!sub && Notification.permission === "granted"))
      .catch(() => undefined);
  }, []);
  const run = async (work: () => Promise<string | null>, ok: string) => {
    setBusy(true);
    setNote(null);
    let failed: string | null;
    try {
      failed = await work();
    } catch (e) {
      failed = e instanceof Error ? e.message : String(e);
    }
    setBusy(false);
    setError(failed);
    if (!failed) setNote(ok);
    await refresh();
  };
  const enablePush = () =>
    run(async () => {
      const failed = status ? await subscribePush(request, status.push.key) : "perch did not answer";
      if (!failed) setSubscribed(true);
      return failed;
    }, "Web Push is on for this browser.");
  const ntfyOk = ntfy.trim() === "" || /^https:\/\/[^/\s]+\/[^\s]+$/.test(ntfy.trim());
  const saveNtfy = () =>
    run(async () => {
      const url = ntfy.trim() || null;
      const reply = unwrap<unknown>(
        await request({ op: "ntfy_set", url, ...(token.trim() ? { token: token.trim() } : {}) }),
      );
      setToken("");
      return "error" in reply ? reply.error : null;
    }, ntfy.trim() ? "ntfy saved." : "ntfy removed.");
  const test = () =>
    run(async () => {
      const reply = unwrap<{ push: number; ntfy: boolean }>(await request({ op: "notify_test" }));
      if ("error" in reply) return reply.error;
      setNote(`Sent a test to ${reply.value.push} push device(s)${reply.value.ntfy ? " and ntfy" : ""}.`);
      return null;
    }, "");
  return (
    <div className="wzd-m">
      <h2>Notifications</h2>
      <p className="muted">
        perch rings when an agent needs you or finishes. Web Push reaches this browser, an installed app on the phone,
        or the desktop app, even when perch is closed.
      </p>
      <div className="set-g">
        <div className="wzd-row">
          <span>
            <b>Web Push on this device</b>
            <span className="faint">
              {!pushSupported()
                ? "Not available here: needs HTTPS (or localhost) and, on iPhone, perch added to the Home Screen."
                : `${status?.push.subscriptions ?? 0} device(s) subscribed`}
            </span>
          </span>
          {subscribed ? (
            <span className="wzd-ok">On</span>
          ) : (
            <button
              type="button"
              className="button"
              disabled={!pushSupported() || !status || busy}
              onClick={() => void enablePush()}
            >
              Turn on
            </button>
          )}
        </div>
      </div>
      <div className="set-g">
        <div className="set-t">ntfy (optional)</div>
        <div className="wzd-fields">
          <label className="set-field">
            <span>Topic URL</span>
            <input
              className="mono"
              type="url"
              placeholder="https://ntfy.sh/your-topic"
              value={ntfy}
              aria-invalid={!ntfyOk}
              onChange={(e) => setNtfy(e.target.value)}
            />
          </label>
          <label className="set-field">
            <span>Access token {status?.ntfy.token ? "(set)" : "(optional)"}</span>
            <input
              className="mono"
              type="password"
              autoComplete="off"
              value={token}
              onChange={(e) => setToken(e.target.value)}
            />
          </label>
        </div>
        <div className="pair-act">
          <button type="button" className="button" disabled={!ntfyOk || busy || !status} onClick={() => void saveNtfy()}>
            Save ntfy
          </button>
          <button type="button" className="button quiet" disabled={busy || !status} onClick={() => void test()}>
            Send a test
          </button>
        </div>
      </div>
      {note && <p className="muted small">{note}</p>}
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
      <Foot onBack={onBack} onNext={onDone} next="Finish" />
    </div>
  );
}

export function SetupWizard({
  request,
  live,
  env,
  presets,
  start = "Agent accounts",
  onSignIn,
  onDefaults,
  onStep,
  onClose,
}: {
  request: Ask;
  live: boolean;
  env: string;
  presets: Presets | null;
  start?: SetupStep;
  /** Open a terminal pane with the sign-in of `target`; resolves to an error or null. */
  onSignIn(target: Target): Promise<string | null>;
  /** The default preset changed: reload presets. */
  onDefaults(): void;
  /** The shown step, kept by the caller so a remount (phone layout) resumes it. */
  onStep?(step: SetupStep): void;
  onClose(): void;
}) {
  const [step, setStep] = useState(Math.max(0, SETUP_STEPS.indexOf(start)));
  const [signInError, setSignInError] = useState<string | null>(null);
  const [remoteChoice, setRemoteChoice] = useState<RemoteChoice | null>(null);
  const setup = useSetupStatus(request, live);
  useEffect(() => onStep?.(SETUP_STEPS[step]), [step, onStep]);
  const next = () => setStep((s) => Math.min(s + 1, SETUP_STEPS.length - 1));
  const back = () => setStep((s) => Math.max(s - 1, 0));
  const finish = () => {
    markDone();
    onClose();
  };
  const close = () => {
    markDone();
    onClose();
  };
  const signIn = async (target: Target) => {
    setSignInError(await onSignIn(target));
  };
  return (
    <Dialog label="Set up perch" onClose={close} className="settings wizard">
      <div
        className="wzd"
        onKeyDown={(event) => {
          if (event.key === "Escape") close();
        }}
      >
        <ol className="wzd-steps" aria-label="Setup steps">
          {SETUP_STEPS.map((name, i) => (
            <li key={name} className={`wzd-s${i === step ? " is-on" : ""}`} aria-current={i === step ? "step" : undefined}>
              <button type="button" onClick={() => setStep(i)}>
                <span className="n">{i + 1}</span>
                {name}
              </button>
            </li>
          ))}
        </ol>
        <div>
          {signInError && (
            <p className="remote-error wzd-err" role="alert">
              {signInError}
            </p>
          )}
          {step === 0 && <Accounts setup={setup} request={request} live={live} onSignIn={(t) => void signIn(t)} onNext={next} />}
          {step === 1 && (
            <RemoteSetup
              request={request}
              live={live}
              env={env}
              tailscaleState={setup.status?.tailscale?.state}
              onSignIn={() => void signIn("tailscale")}
              onChoice={setRemoteChoice}
              onBack={back}
              onDone={next}
            />
          )}
          {step === 2 && (
            <Pair
              request={request}
              live={live}
              picked={remoteChoice}
              onRemote={() => setStep(1)}
              onBack={back}
              onNext={next}
            />
          )}
          {step === 3 && <Memory request={request} live={live} onBack={back} onNext={next} />}
          {step === 4 && (
            <Defaults request={request} presets={presets} onSaved={onDefaults} onBack={back} onNext={next} />
          )}
          {step === 5 && (
            <div className="wzd-m">
              <h2>Dictation</h2>
              <p className="muted">
                Speak your prompts: the audio goes to {env}, Whisper turns it into text there, and the recording is
                deleted. Install it now, or skip and do it later from the mic or Settings.
              </p>
              <DictationInstall request={request} live={live} />
              <Foot onBack={back} onNext={next} />
            </div>
          )}
          {step === 6 && <Notifications request={request} live={live} onBack={back} onDone={finish} />}
        </div>
      </div>
    </Dialog>
  );
}
