import { Logo } from "./icons";
import { type FormEvent, useState } from "react";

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

export function PairForm({ code, onPaired }: { code: string; onPaired(label: string): void }) {
  const [label, setLabel] = useState(defaultLabel);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      // Same origin: the daemon answers with an HttpOnly cookie and keeps the
      // token out of the body.
      const response = await fetch("/pair", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ code, label: label.trim() || defaultLabel() }),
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
    <main className="card">
      <h1>
        <Logo />
        Pair this device
      </h1>
      <p className="muted">
        This browser gets its own device token, kept in a cookie scripts cannot read. Revoke it
        later with <code>perch devices revoke</code>.
      </p>
      <form onSubmit={submit}>
        <label htmlFor="label">Device name</label>
        <input
          id="label"
          value={label}
          maxLength={64}
          autoComplete="off"
          onChange={(event) => setLabel(event.target.value)}
        />
        <button type="submit" disabled={busy || !label.trim()}>
          {busy ? "Pairing..." : "Pair"}
        </button>
      </form>
      {error && <p className="error">{error}</p>}
    </main>
  );
}

export function Unpaired({ reason, onRetry }: { reason: string; onRetry(): void }) {
  return (
    <main className="card">
      <h1>
        <Logo />
        perch
      </h1>
      <p>{reason}</p>
      <p className="muted">
        To pair this device, run <code>perch pair</code> on the server and scan the QR code, or
        open the link it prints.
      </p>
      <button type="button" onClick={onRetry}>
        Retry
      </button>
    </main>
  );
}
