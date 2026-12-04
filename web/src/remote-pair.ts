// When a pairing code for another device makes sense (#101). `listening` is
// true whenever `[server] listen` is set in config.toml, even with remote
// access off, so it is not enough: a phone needs remote access on and an
// address that is not this machine's loopback.

/** The parts of `remote_status` that decide whether a phone can pair. */
export interface PairableStatus {
  enabled: boolean;
  url: string | null;
}

/** Whether `url` points at this machine only (127.0.0.0/8, localhost, ::1, 0.0.0.0). */
export function isLoopbackUrl(url: string): boolean {
  let host: string;
  try {
    host = new URL(url).hostname.toLowerCase();
  } catch {
    return true;
  }
  host = host.replace(/^\[|\]$/g, "").replace(/\.+$/, "");
  return (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    /^127\.\d+\.\d+\.\d+$/.test(host) ||
    host === "::1" ||
    host === "0.0.0.0" ||
    host === "::" ||
    /^::ffff:(127\.|7f|0\.0\.0\.0$|0:0$)/.test(host)
  );
}

export type PairOffer = { kind: "ready"; url: string } | { kind: "off"; reason: string };

/** Offer a phone code only with remote access on and a non-loopback URL. */
export function pairOffer(status: PairableStatus): PairOffer {
  if (!status.enabled) {
    return { kind: "off", reason: "Remote access is off, so no other device can reach perch." };
  }
  if (!status.url || isLoopbackUrl(status.url)) {
    return {
      kind: "off",
      reason: "Remote access has no address other devices can open, only this machine's loopback.",
    };
  }
  return { kind: "ready", url: status.url };
}

/** A code whose link another device could not open is not shown as a QR. */
export function shareablePairUrl(pairUrl: string): boolean {
  return !isLoopbackUrl(pairUrl);
}

/** The remote step's choices; `off` means "only this machine". */
export type RemoteChoice = "tailscale" | "loopback" | "domain" | "off";

/** A warning when the user leaves the remote step with a method picked but not turned on. */
export function leaveRemoteWarning(choice: RemoteChoice, status: PairableStatus | null): string | null {
  if (choice === "off" || !status || status.enabled) return null;
  const name = choice === "tailscale" ? "Tailscale" : choice === "domain" ? "your domain" : "remote access";
  return `Remote access is still off: ${name} is picked but not set up. Phones cannot pair until you turn it on.`;
}
