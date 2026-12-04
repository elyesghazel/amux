export interface HomeModeChoice {
  mode: string;
  provider: string;
  cwd: string | null;
}

/** The mode the next start uses. A safe mode picked before the folder is
 * kept when a folder is picked (#105); Bypass holds only for the provider
 * and folder its confirm named. */
export function modeForHome(choice: HomeModeChoice | null, provider: string, cwd: string | null): string | null {
  if (!choice || choice.provider !== provider) return null;
  if (choice.mode === "bypassPermissions") return cwd !== null && choice.cwd === cwd ? choice.mode : null;
  return choice.mode;
}

/** The pick after the folder changes: one made before any folder is kept
 * (#105); moving from one folder to another starts over, so neither Auto
 * nor a Bypass confirmed for one folder follows to the next. */
export function choiceAfterFolder(
  choice: HomeModeChoice | null,
  from: string | null,
  to: string,
): HomeModeChoice | null {
  if (from !== null && from !== to) return null;
  return choice;
}

type HomeSendAction =
  | { kind: "disabled" }
  | { kind: "pick-folder" }
  | { kind: "send"; cwd: string | null; prompt: string };

/** `chat`: the user picked No folder (#111), so the daemon makes one. */
export function homeSendAction(text: string, folder: string | null, blocked: boolean, chat = false): HomeSendAction {
  const prompt = text.trim();
  if (!prompt || blocked) return { kind: "disabled" };
  if (chat) return { kind: "send", cwd: null, prompt };
  if (!folder) return { kind: "pick-folder" };
  return { kind: "send", cwd: folder, prompt };
}

export type FolderChoice =
  | { kind: "chat" }
  | { kind: "path"; path: string }
  | { kind: "recent"; path: string; branch: string | null };

/** The folder list (#111): No folder first, then a typed full path, then the
 * recent folders that match what is typed. Enter picks the first. */
export function folderChoices(
  recent: { path: string; branch: string | null }[],
  typed: string,
  noFolder = true,
): FolderChoice[] {
  const query = typed.trim().toLowerCase();
  const out: FolderChoice[] = [];
  if (noFolder && (!query || "no folder".includes(query) || "chat".includes(query))) out.push({ kind: "chat" });
  if (query.startsWith("/") && !recent.some((f) => f.path.toLowerCase() === query)) {
    out.push({ kind: "path", path: typed.trim() });
  }
  for (const f of recent) {
    if (!query || f.path.toLowerCase().includes(query)) out.push({ kind: "recent", path: f.path, branch: f.branch });
  }
  return out;
}

export function homeStartError(error: string): string {
  if (error === "an agent pane needs a folder to run in: give it one, or start it from a pane that has one") {
    return "Choose a folder for the agent, then send again.";
  }
  if (error.endsWith(" is not a folder; the agent was not started")) {
    return "The selected folder is unavailable. Choose an existing folder on the connected machine and send again.";
  }
  return error;
}
