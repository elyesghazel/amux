// No-folder chats (#111): their folders live in the daemon's chats dir.

/** The project key of workspaces whose folder is a no-folder chat (#111). */
export const CHATS_KEY = "chats:";

/** Whether `cwd` is a chat folder: a direct child of the daemon's chats dir. */
export function isChatFolder(cwd: string | null | undefined, chatsDir: string | null | undefined): boolean {
  if (!cwd || !chatsDir) return false;
  const base = chatsDir.replace(/\/+$/, "");
  if (!cwd.startsWith(`${base}/`)) return false;
  const rest = cwd.slice(base.length + 1).replace(/\/+$/, "");
  return rest !== "" && !rest.includes("/");
}
