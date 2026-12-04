import { Logo } from "./icons";
import { type FormEvent, Fragment, type ReactNode, useEffect, useState } from "react";

/** The one-time code from a `perch pair` QR link (`/#pair=CODE`). It is taken
 * out of the address bar at once, so it never stays in history. */
export function takePairCode(): string | null {
  const match = /^#pair=([A-Za-z0-9-]{1,64})$/.exec(location.hash);
  if (!match) return null;
  history.replaceState(null, "", location.pathname + location.search);
  return match[1];
}

/** A short device label from the user agent, e.g. "iPhone Safari". */
export function defaultLabel(): string {
  const ua = navigator.userAgent;
  const device =
    /iPhone/.test(ua) ? "iPhone"
    : /iPad/.test(ua) ? "iPad"
    : /Android/.test(ua) ? "Android"
    : /Mac OS X/.test(ua) ? "Mac"
    : /Windows/.test(ua) ? "Windows"
    : /Linux/.test(ua) ? "Linux"
    : "Browser";
  const browser =
    /Edg\//.test(ua) ? "Edge"
    : /Firefox\//.test(ua) ? "Firefox"
    : /Chrome\//.test(ua) ? "Chrome"
    : /Safari\//.test(ua) ? "Safari"
    : "";
  return `${device} ${browser}`.trim().slice(0, 64);
}

/** Pairing codes are eight characters of this alphabet (`src/auth`): no 0, O,
 * 1 or I. Anything else typed or pasted is dropped; a pasted pairing link
 * gives its code. */
const CODE_LENGTH = 8;
export function cleanCode(raw: string): string {
  const linked = /#pair=([A-Za-z0-9-]+)/.exec(raw);
  return (linked ? linked[1] : raw)
    .toUpperCase()
    .replace(/[^A-HJ-NP-Z2-9]/g, "")
    .slice(0, CODE_LENGTH);
}

/** One real input under eight boxes, so paste and phone keyboards just work. */
function CodeBoxes({ value, onChange }: { value: string; onChange(next: string): void }) {
  const [focused, setFocused] = useState(false);
  const cursor = Math.min(value.length, CODE_LENGTH - 1);
  return (
    <div className="code-boxes">
      {Array.from({ length: CODE_LENGTH }, (_, i) => (
        <Fragment key={i}>
          {i === CODE_LENGTH / 2 && <i aria-hidden="true">-</i>}
          <span aria-hidden="true" className={focused && i === cursor ? "cur" : undefined}>
            {value[i]}
          </span>
        </Fragment>
      ))}
      <input
        aria-label="Pairing code"
        value={value}
        autoFocus={!value}
        autoComplete="off"
        autoCapitalize="characters"
        autoCorrect="off"
        spellCheck={false}
        onFocus={() => setFocused(true)}
        onBlur={() => setFocused(false)}
        onChange={(event) => onChange(cleanCode(event.target.value))}
        onPaste={(event) => {
          event.preventDefault();
          onChange(cleanCode(event.clipboardData.getData("text")));
        }}
      />
    </div>
  );
}

function Shell({ children }: { children: ReactNode }) {
  return (
    <main className="card">
      <p className="card-brand">
        <Logo />
        <b>perch</b>
        <span className="faint">{location.host}</span>
      </p>
      {children}
    </main>
  );
}

export function PairForm({ code: linked = "", onPaired }: { code?: string; onPaired(label: string): void }) {
  const [code, setCode] = useState(() => cleanCode(linked));
  const [label, setLabel] = useState(defaultLabel);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const complete = code.length === CODE_LENGTH;

  // Another link opened while this one is on screen.
  useEffect(() => {
    if (linked) setCode(cleanCode(linked));
  }, [linked]);

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (!complete || busy || !label.trim()) return;
    setBusy(true);
    setError(null);
    try {
      // Same origin: the daemon answers with an HttpOnly cookie and keeps the
      // token out of the body.
      const response = await fetch("/pair", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ code, label: label.trim() }),
        credentials: "same-origin",
        cache: "no-store",
      });
      if (response.ok) {
        onPaired(label.trim());
        return;
      }
      const body = (await response.json().catch(() => null)) as { error?: string } | null;
      setError(body?.error ?? `pairing failed (${response.status})`);
    } catch {
      setError("The daemon is not reachable.");
    }
    setBusy(false);
  }

  return (
    <Shell>
      <h1>Pair this device</h1>
      <p className="muted">
        On the server run <code>perch pair --label NAME</code> and type the code it shows, or scan
        its QR code with the phone.
      </p>
      <form onSubmit={submit}>
        <CodeBoxes
          value={code}
          onChange={(next) => {
            setCode(next);
            setError(null);
          }}
        />
        <label htmlFor="label">Name this device</label>
        <input
          id="label"
          value={label}
          maxLength={64}
          autoComplete="off"
          onChange={(event) => setLabel(event.target.value)}
        />
        <button type="submit" disabled={busy || !complete || !label.trim()}>
          {busy ? "Pairing..." : "Pair"}
        </button>
      </form>
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <p className="faint card-foot">
        Codes last 5 minutes. Revoke devices later in Settings or with <code>perch devices revoke</code>.
      </p>
    </Shell>
  );
}

/** The daemon refused the connection for something pairing can't fix. */
export function Refused({ reason, onRetry }: { reason: string; onRetry(): void }) {
  return (
    <Shell>
      <h1>Not connected</h1>
      <p>{reason}</p>
      <form
        onSubmit={(event) => {
          event.preventDefault();
          onRetry();
        }}
      >
        <button type="submit">Retry</button>
      </form>
    </Shell>
  );
}
