/** A label for the paired device. The native shell identifies its embedded browser. */
export function deviceLabel(ua: string, desktop: boolean): string {
  const device =
    /iPhone/.test(ua) ? "iPhone"
    : /iPad/.test(ua) ? "iPad"
    : /Android/.test(ua) ? "Android"
    : /Mac OS X/.test(ua) ? "Mac"
    : /Windows/.test(ua) ? "Windows"
    : /Linux/.test(ua) ? "Linux"
    : "Browser";
  if (desktop) {
    if (device === "Mac") return "macOS desktop";
    if (device === "Linux" || device === "Windows") return `${device} desktop`;
    return "Desktop";
  }

  const browser =
    /Edg\//.test(ua) ? "Edge"
    : /Firefox\//.test(ua) ? "Firefox"
    : /Chrome\//.test(ua) ? "Chrome"
    : /Safari\//.test(ua) ? "Safari"
    : "";
  return `${device} ${browser}`.trim().slice(0, 64);
}
