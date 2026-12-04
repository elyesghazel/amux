// Pure helpers of the commit, push and PR bar (#83).

/** Only an https link from the daemon becomes clickable. */
export function safeUrl(url: string | undefined | null): string | null {
  return url && /^https:\/\/[^\s"'<>]+$/.test(url) ? url : null;
}

/** Whether the branch has commits the remote lacks (or no remote branch). */
export function unpushed(upstreamSha: string | null, ahead: number | null): boolean {
  return upstreamSha === null || (ahead ?? 0) > 0;
}
