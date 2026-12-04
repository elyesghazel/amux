// Turn a No folder chat into a workspace (#111): move its folder out of the
// chats dir, then start a new thread there with the same provider.
import { useState } from "react";
import { Dialog } from "./palette";
import { basename } from "./model";

export function ChatMove({
  cwd,
  chatsDir,
  live,
  onMove,
  onClose,
}: {
  cwd: string;
  chatsDir: string;
  live: boolean;
  onMove(dest: string): Promise<string | null>;
  onClose(): void;
}) {
  const parent = chatsDir.replace(/\/+$/, "").replace(/\/[^/]+$/, "");
  const [dest, setDest] = useState(`${parent}/${basename(cwd)}`);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  async function submit() {
    const path = dest.trim();
    if (!path.startsWith("/")) return setError("Use a full path, starting with /");
    setBusy(true);
    setError(await onMove(path));
    setBusy(false);
  }
  return (
    <Dialog label="Turn this chat into a workspace" className="settings wt-dialog" onClose={onClose}>
      <form
        onKeyDown={(e) => e.key === "Escape" && onClose()}
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <h2>Turn this chat into a workspace</h2>
        <p className="muted small">
          Moves the folder out of Chats to the path below. The chat's thread closes first (its history stays in
          Search); a new thread then starts in the moved folder. The folder stays untrusted.
        </p>
        <input
          value={dest}
          onChange={(e) => setDest(e.target.value)}
          aria-label="New folder path"
          spellCheck={false}
          autoFocus
        />
        {error && <p className="error small" role="alert">{error}</p>}
        <div className="dialog-actions">
          <button type="button" className="button quiet" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className="button primary" disabled={busy || !live}>
            Move
          </button>
        </div>
      </form>
    </Dialog>
  );
}
