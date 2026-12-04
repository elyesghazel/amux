// Remote access (#64): Settings, Remote access (screen 43), the setup wizard
// step (47), pairing codes with a QR and the paired devices. Only a client on
// this machine with full access may change it; the daemon decides and says
// why in `control_error`, the UI only follows.

import { useCallback, useEffect, useState } from "react";

import { Icon } from "./icons";
import { pairOffer, shareablePairUrl, type RemoteChoice } from "./remote-pair";
import type { PairCode, PairedDevice, RemoteMethod, RemoteStatus, ReplyResult, Request } from "./protocol";

type Ask = (req: Request) => Promise<ReplyResult>;

/** `{ok, error}` replies come inside `Ok`; a refused request is `Err`. */
function unwrap<T>(result: ReplyResult): { value: T } | { error: string } {
  if ("Err" in result) return { error: result.Err };
  const value = result.Ok as { ok?: boolean; error?: string };
  if (value?.ok !== true) return { error: value?.error ?? "perch did not answer" };
  return { value: result.Ok as T };
}

export function useRemote(request: Ask, live: boolean) {
  const [status, setStatus] = useState<RemoteStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const refresh = useCallback(async () => {
    const reply = unwrap<RemoteStatus>(await request({ op: "remote_status" }));
    if ("error" in reply) setError(reply.error);
    else setStatus(reply.value);
  }, [request]);

  useEffect(() => {
    if (live) void refresh();
  }, [live, refresh]);

  const set = useCallback(
    async (enabled: boolean, method?: RemoteMethod, publicUrl?: string) => {
      setBusy(true);
      setError(null);
      const reply = unwrap<RemoteStatus>(
        await request({ op: "remote_set", enabled, method, ...(publicUrl ? { public_url: publicUrl } : {}) }),
      );
      setBusy(false);
      if ("error" in reply) {
        setError(reply.error);
        return false;
      }
      setStatus(reply.value);
      return true;
    },
    [request],
  );

  const pair = useCallback(
    async (scope: "full" | "view") => {
      setError(null);
      const reply = unwrap<PairCode>(await request({ op: "pair", scope }));
      if ("error" in reply) {
        setError(reply.error);
        return null;
      }
      return reply.value;
    },
    [request],
  );

  const revoke = useCallback(
    async (device: string) => {
      setError(null);
      const reply = unwrap<unknown>(await request({ op: "revoke", device }));
      if ("error" in reply) setError(reply.error);
      await refresh();
    },
    [request, refresh],
  );

  return { status, error, busy, set, pair, revoke };
}

/** A QR code from the daemon's modules (`1` dark), with a quiet zone. */
export function Qr({ qr, label }: { qr: NonNullable<PairCode["qr"]>; label: string }) {
  const { size, modules } = qr;
  const rects = [];
  for (let i = 0; i < modules.length; i++) {
    if (modules[i] === "1") rects.push(<rect key={i} x={i % size} y={Math.floor(i / size)} width="1" height="1" />);
  }
  return (
    <svg className="qr" viewBox={`-2 -2 ${size + 4} ${size + 4}`} role="img" aria-label={label} shapeRendering="crispEdges">
      <rect x="-2" y="-2" width={size + 4} height={size + 4} fill="#fff" />
      <g fill="#111">{rects}</g>
    </svg>
  );
}

function ago(seconds: number | null): string {
  if (seconds == null) return "never seen";
  const delta = Math.max(0, Date.now() / 1000 - seconds);
  if (delta < 90) return "last seen now";
  if (delta < 3600) return `last seen ${Math.round(delta / 60)} min ago`;
  if (delta < 86400 * 2) return `last seen ${Math.round(delta / 3600)} h ago`;
  return `last seen ${Math.round(delta / 86400)} days ago`;
}

function host(url: string | null): string {
  if (!url) return "";
  return url.replace(/^https?:\/\//, "");
}

const METHODS: { id: RemoteMethod; name: string; rec?: boolean; text(listen: string): React.ReactNode }[] = [
  {
    id: "tailscale",
    name: "Tailscale",
    rec: true,
    text: () => (
      <>
        Runs <code>tailscale serve</code> with HTTPS on your Tailscale network. Nothing is open to the internet.
      </>
    ),
  },
  {
    id: "loopback",
    name: "Local network only",
    text: (listen) => (
      <>
        Listens on {listen || "127.0.0.1"} for your own reverse proxy. perch never exposes a raw port to the
        internet.
      </>
    ),
  },
];

function Method({
  id,
  name,
  rec,
  children,
  on,
  disabled,
  onPick,
}: {
  id: string;
  name: string;
  rec?: boolean;
  children: React.ReactNode;
  on: boolean;
  disabled: boolean;
  onPick(): void;
}) {
  return (
    <label className={`set-opt${on ? " is-on" : ""}${disabled ? " is-off" : ""}`}>
      <input type="radio" name="remote-method" value={id} checked={on} disabled={disabled} onChange={onPick} />
      <span>
        <b>
          {name}
          {rec && <span className="rec">recommended</span>}
        </b>
        <span>{children}</span>
      </span>
    </label>
  );
}

/** Settings, Remote access (43) and Devices. */
export function RemoteSettings({ request, live, env }: { request: Ask; live: boolean; env: string }) {
  const remote = useRemote(request, live);
  const { status } = remote;
  const [method, setMethod] = useState<RemoteMethod>("tailscale");
  const [scope, setScope] = useState<"full" | "view">("full");
  const [code, setCode] = useState<PairCode | null>(null);
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (status?.method) setMethod(status.method);
  }, [status?.method]);
  // Turning remote access off cancels the code on the daemon; a new address makes it useless.
  useEffect(() => setCode(null), [status?.enabled, status?.url]);

  if (!status) {
    return <p className="muted small">{remote.error ?? "Loading remote access..."}</p>;
  }
  const control = status.can_control && !remote.busy;
  const offer = pairOffer(status);
  const shown = code && code.url === status.url && shareablePairUrl(code.pair_url) ? code : null;
  const pick = (next: RemoteMethod) => {
    setMethod(next);
    if (status.enabled) void remote.set(true, next);
  };
  const copy = (text: string) => {
    void navigator.clipboard?.writeText(text).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  };
  return (
    <div className="remote">
      <div className="set-g">
        <label className="set-r set-sw">
          <span>
            Let other devices connect to this machine
            <span className="faint">phones, laptops and browsers reach perch on {env || "this machine"}</span>
          </span>
          <input
            type="checkbox"
            className="a-switch"
            checked={status.enabled}
            disabled={!control}
            aria-label="Let other devices connect to this machine"
            onChange={(e) => void remote.set(e.target.checked, method)}
          />
        </label>
        <p className="set-note">
          <Icon name="lock" />
          {status.can_control
            ? "Only a client on this machine with full access can turn this on or change the method."
            : (status.control_error ?? "Only a client on this machine with full access can change this.")}
        </p>
        {(status.still_reachable ?? []).map((note) => (
          <p key={note} className="set-note still">
            <Icon name="globe" />
            {note}
          </p>
        ))}
        {remote.busy && <p className="muted small">Working...</p>}
        {remote.error && (
          <p className="remote-error" role="alert">
            {remote.error}
          </p>
        )}
      </div>
      <div className="set-g">
        <div className="set-t">How they reach it</div>
        {METHODS.map((m) => (
          <Method
            key={m.id}
            id={m.id}
            name={m.name}
            rec={m.rec}
            on={method === m.id}
            disabled={!control}
            onPick={() => pick(m.id)}
          >
            {m.text(status.listen ?? "")}
          </Method>
        ))}
        {method === "tailscale" && !status.tailscale.found && (
          <p className="muted small">{status.tailscale.error}</p>
        )}
        {status.enabled && status.url && (
          <div className="set-url">
            <Icon name="link" />
            <span className="mono">{status.url}</span>
            <button type="button" className="button small-btn" onClick={() => copy(status.url ?? "")}>
              {copied ? "Copied" : "Copy"}
            </button>
          </div>
        )}
      </div>
      {offer.kind === "off" ? (
        <div className="set-g">
          <div className="set-t">Pair a device</div>
          <p className="muted small">
            {offer.reason} Turn remote access on above to pair a phone; on this machine, <code>perch pair</code>{" "}
            still prints a local code.
          </p>
        </div>
      ) : (
        <div className="set-g">
          <div className="set-t">Pair a device</div>
          <div className="pair-row">
            {shown?.qr ? (
              <Qr qr={shown.qr} label={`Pairing QR code for ${shown.pair_url}`} />
            ) : (
              <div className="qr qr-empty" aria-hidden="true" />
            )}
            <div className="pair-c">
              <span className="muted small">
                Scan with the phone or open the link. The code works once and expires in 5 minutes.
              </span>
              {code && !shown && (
                <p className="remote-error" role="alert">
                  perch answered with a link only this machine can open. Check remote access, then try again.
                </p>
              )}
              {shown && (
                <div className="pair-code">
                  <b className="mono">{shown.code}</b>
                  <button type="button" className="button small-btn" onClick={() => copy(shown.pair_url)}>
                    Copy link
                  </button>
                </div>
              )}
              <div className="pair-act">
                <div className="segmented" role="group" aria-label="Access of the new device">
                  {(["full", "view"] as const).map((s) => (
                    <button
                      key={s}
                      type="button"
                      className={`button${scope === s ? " primary" : ""}`}
                      aria-pressed={scope === s}
                      disabled={!status.can_control}
                      onClick={() => setScope(s)}
                    >
                      {s === "full" ? "Full access" : "View only"}
                    </button>
                  ))}
                </div>
                <button
                  type="button"
                  className="button primary"
                  disabled={!status.can_control}
                  onClick={() => void remote.pair(scope).then(setCode)}
                >
                  Pair a device
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
      <div className="set-g" id="set-devices">
        <div className="set-t">
          Paired devices <span className="faint">{status.devices.length}</span>
        </div>
        {status.devices.length === 0 && <p className="muted small">No paired devices.</p>}
        {status.devices.map((d) => (
          <Device
            key={d.id}
            device={d}
            self={d.id === status.this_device}
            canRevoke={status.can_control}
            onRevoke={() => void remote.revoke(d.id)}
          />
        ))}
      </div>
    </div>
  );
}

function Device({
  device,
  self,
  canRevoke,
  onRevoke,
}: {
  device: PairedDevice;
  self: boolean;
  canRevoke: boolean;
  onRevoke(): void;
}) {
  const phone = /phone|ipad|android/i.test(device.label);
  return (
    <div className="dev">
      <Icon name={phone ? "phone" : "monitor"} />
      <div>
        <b>
          {device.label}
          {self && <span className="faint"> this device</span>}
        </b>
        <span>
          {device.scope === "full" ? "full" : "view only"} · {self ? "last seen now" : ago(device.last_used)}
        </span>
      </div>
      {!self && canRevoke && (
        <button type="button" className="button deny small-btn" onClick={onRevoke}>
          Revoke
        </button>
      )}
    </div>
  );
}

/** The setup wizard's remote access step (47). */
export function RemoteSetup({
  request,
  live,
  env,
  tailscaleState,
  onSignIn,
  onChoice,
  onBack,
  onDone,
}: {
  request: Ask;
  live: boolean;
  env: string;
  /** `tailscale status` BackendState from `setup_status`, when known. */
  tailscaleState?: string | null;
  /** Open a terminal pane running `tailscale login`. */
  onSignIn?(): void;
  /** The picked method, so the wizard can warn when the step is left with it still off. */
  onChoice?(choice: RemoteChoice): void;
  onBack(): void;
  onDone(): void;
}) {
  const remote = useRemote(request, live);
  const { status } = remote;
  const [choice, setChoice] = useState<RemoteChoice>("tailscale");
  useEffect(() => onChoice?.(choice), [choice, onChoice]);
  const [domain, setDomain] = useState("");
  useEffect(() => {
    if (!status) return;
    const own = status.method === "loopback" && status.url && !/\/\/(127\.|localhost|\[::1\])/.test(status.url);
    if (own) setDomain(status.url ?? "");
    setChoice(status.enabled && status.method ? (own ? "domain" : status.method) : "tailscale");
  }, [status]);
  const control = !!status?.can_control && !remote.busy;
  const domainOk = /^https:\/\/[^/\s]+\/?$/.test(domain.trim());
  const go = async () => {
    const ok =
      choice === "off"
        ? status?.enabled
          ? await remote.set(false)
          : true
        : choice === "domain"
          ? await remote.set(true, "loopback", domain.trim().replace(/\/$/, ""))
          : await remote.set(true, choice);
    if (ok) onDone();
  };
  const needsLogin = choice === "tailscale" && tailscaleState === "NeedsLogin";
  const label =
    choice === "tailscale" ? "Set up Tailscale" : choice === "off" ? "Continue" : "Turn on";
  return (
    <div className="wzd-m">
      <h2>Reach perch from other devices?</h2>
      <p className="muted">
        Agents keep running on <b>{env || "this machine"}</b>. Choose how your phone and other computers look in.
        You can change this later in Settings, Remote access.
      </p>
      <div className="set-g">
        {METHODS.map((m) => (
          <Method
            key={m.id}
            id={m.id}
            name={m.name}
            rec={m.rec}
            on={choice === m.id}
            disabled={!control}
            onPick={() => setChoice(m.id)}
          >
            {m.id === "tailscale" && host(status?.url ?? null).endsWith(".ts.net") ? (
              <>
                perch runs <code>tailscale serve</code>: HTTPS on your Tailscale network at{" "}
                {host(status?.url ?? null)}. Nothing is open to the internet.
              </>
            ) : (
              m.text(status?.listen ?? "")
            )}
          </Method>
        ))}
        <Method id="domain" name="Own domain" on={choice === "domain"} disabled={!control} onPick={() => setChoice("domain")}>
          Your reverse proxy serves perch over HTTPS on a domain you own and forwards to {status?.listen || "127.0.0.1"}.
        </Method>
        {choice === "domain" && (
          <label className="set-field">
            <span className="small">Address</span>
            <input
              className="input mono"
              type="url"
              placeholder="https://perch.example.com"
              value={domain}
              disabled={!control}
              aria-invalid={domain !== "" && !domainOk}
              onChange={(e) => setDomain(e.target.value)}
            />
          </label>
        )}
        <Method
          id="off"
          name="Only this machine"
          on={choice === "off"}
          disabled={!control}
          onPick={() => setChoice("off")}
        >
          No other devices. Pick this if you only use the desktop app here.
        </Method>
      </div>
      {status && choice === "tailscale" && (
        <p className={status.tailscale.found ? "muted small" : "remote-error"}>
          {!status.tailscale.found
            ? status.tailscale.error
            : needsLogin
              ? "Tailscale is installed but not logged in. Log in first; the link opens in a terminal pane."
              : "tailscale found. The next step pairs your phone with a single-use code."}
        </p>
      )}
      {needsLogin && onSignIn && (
        <div>
          <button type="button" className="button" disabled={!control} onClick={onSignIn}>
            Log in to Tailscale
          </button>
        </div>
      )}
      {status && !status.can_control && <p className="set-note">{status.control_error}</p>}
      {remote.error && (
        <p className="remote-error" role="alert">
          {remote.error}
        </p>
      )}
      <div className="wz-foot">
        <button type="button" className="button quiet" onClick={onBack}>
          Back
        </button>
        <span className="spacer" />
        <button
          type="button"
          className="button primary"
          disabled={!control || (choice === "domain" && !domainOk)}
          onClick={() => void go()}
        >
          {remote.busy ? "Working..." : label}
        </button>
      </div>
    </div>
  );
}
