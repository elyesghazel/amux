export interface HomeModeChoice {
  mode: string;
  provider: string;
  cwd: string | null;
}

export function modeForHome(choice: HomeModeChoice | null, provider: string, cwd: string | null): string | null {
  return choice && choice.provider === provider && choice.cwd === cwd ? choice.mode : null;
}

type HomeSendAction =
  | { kind: "disabled" }
  | { kind: "pick-folder" }
  | { kind: "send"; cwd: string; prompt: string };

export function homeSendAction(text: string, folder: string | null, blocked: boolean): HomeSendAction {
  const prompt = text.trim();
  if (!prompt || blocked) return { kind: "disabled" };
  if (!folder) return { kind: "pick-folder" };
  return { kind: "send", cwd: folder, prompt };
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
