import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "./icons";
import { type DiffFile, type WorkspaceDiff, parseHunk, tally } from "./diff-parse";
import type { ReplyResult, Request } from "./protocol";
import { type PrInfo, ShipBar } from "./ship";

export type HunkAction = "stage" | "unstage" | "revert" | "stage_file";

function ok(result: ReplyResult): { ok: boolean; error?: string } {
  if ("Err" in result) return { ok: false, error: result.Err };
  return result.Ok as { ok: boolean; error?: string };
}

interface Commenting {
  key: string;
  line: number | null;
  quote: string;
}

function Hunk({
  path,
  hunk,
  side,
  busy,
  commenting,
  onAction,
  onComment,
  onSend,
}: {
  path: string;
  hunk: string;
  side: "staged" | "unstaged" | "untracked";
  busy: boolean;
  commenting: Commenting | null;
  onAction(action: HunkAction): void;
  onComment(c: Commenting | null): void;
  onSend(c: Commenting, text: string): Promise<boolean>;
}) {
  const { header, lines } = parseHunk(hunk);
  const [confirm, setConfirm] = useState(false);
  const [text, setText] = useState("");
  const name = path.split("/").pop();
  return (
    <div className="dp-hunk">
      <div className="dp-hh">
        <span className="mono">{name}</span>
        <span className="dp-at">{header.replace(/^(@@[^@]*@@).*$/, "$1")}</span>
        <span className="spacer" />
        {side === "unstaged" && (
          <>
            <button type="button" className="button small-btn" disabled={busy} onClick={() => onAction("stage")}>
              Stage hunk
            </button>
            {confirm ? (
              <button type="button" className="button small-btn danger" disabled={busy}
                onClick={() => { setConfirm(false); onAction("revert"); }}>
                Revert for good
              </button>
            ) : (
              <button type="button" className="button small-btn quiet" disabled={busy} onClick={() => setConfirm(true)}>
                Revert
              </button>
            )}
          </>
        )}
        {side === "staged" && (
          <button type="button" className="button small-btn quiet" disabled={busy} onClick={() => onAction("unstage")}>
            Unstage
          </button>
        )}
      </div>
      {lines.map((l, i) => {
        const key = `${side}:${hunk.length}:${header}:${i}`;
        const open = commenting?.key === key;
        return (
          <div key={i}>
            <button
              type="button"
              className={`dp-l ${l.kind}${open ? " is-on" : ""}`}
              title={l.kind === "nl" ? undefined : "Comment on this line"}
              disabled={l.kind === "nl"}
              onClick={() => {
                setText("");
                onComment(open ? null : { key, line: l.kind === "dl" ? null : l.n, quote: l.text });
              }}
            >
              <span className="n">{l.n ?? ""}</span>
              <span className="t">{l.kind === "ad" ? "+" : l.kind === "dl" ? "-" : " "}{l.text}</span>
            </button>
            {open && commenting && (
              <form
                className="dp-c"
                onSubmit={(e) => {
                  e.preventDefault();
                  void onSend(commenting, text).then((sent) => sent && setText(""));
                }}
              >
                <textarea
                  autoFocus
                  rows={3}
                  maxLength={8000}
                  placeholder="Comment for the agent"
                  value={text}
                  onChange={(e) => setText(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) e.currentTarget.form?.requestSubmit();
                    if (e.key === "Escape") onComment(null);
                  }}
                />
                <div className="dp-c-row">
                  <span className="faint">
                    {commenting.line ? `line ${commenting.line}` : "removed line"} goes to the agent as a prompt
                  </span>
                  <span className="spacer" />
                  <button type="button" className="button small-btn quiet" onClick={() => onComment(null)}>
                    Cancel
                  </button>
                  <button type="submit" className="button small-btn primary" disabled={busy || !text.trim()}>
                    Send to agent
                  </button>
                </div>
              </form>
            )}
          </div>
        );
      })}
    </div>
  );
}

function Side({
  file,
  side,
  label,
  ...rest
}: {
  file: DiffFile;
  side: "staged" | "unstaged" | "untracked";
  label: string;
  busy: boolean;
  commenting: Commenting | null;
  onAction(path: string, action: HunkAction, hunk: string): void;
  onComment(c: Commenting | null): void;
  onSend(path: string, c: Commenting, text: string): Promise<boolean>;
}) {
  const h = file[side];
  if (!h) return null;
  return (
    <div className="dp-side">
      <div className="dp-side-h">
        <span>{label}</span>
        {side === "untracked" && (
          <button type="button" className="button small-btn" disabled={rest.busy}
            onClick={() => rest.onAction(file.path, "stage_file", "")}>
            Stage file
          </button>
        )}
      </div>
      {h.binary && <p className="faint">Binary or not text: no hunks to show.</p>}
      {h.too_large && <p className="faint">Too large to show here.</p>}
      {(h.hunks ?? []).map((hunk, i) => (
        <Hunk
          key={`${i}:${hunk.slice(0, 80)}`}
          path={file.path}
          hunk={hunk}
          side={side}
          busy={rest.busy}
          commenting={rest.commenting}
          onAction={(action) => rest.onAction(file.path, action, hunk)}
          onComment={rest.onComment}
          onSend={(c, text) => rest.onSend(file.path, c, text)}
        />
      ))}
    </div>
  );
}

/** The diff panel of a git workspace: changed files, hunks to stage,
 * unstage or revert, and line comments sent to its agent (#41). */
export function DiffPanel({
  ws,
  live,
  request,
  onClose,
  onPr,
}: {
  ws: number;
  live: boolean;
  request(req: Request): Promise<ReplyResult>;
  onClose(): void;
  onPr?(ws: number, pr: PrInfo | null): void;
}) {
  const [version, setVersion] = useState(0);
  const [diff, setDiff] = useState<WorkspaceDiff | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(false);
  const [selected, setSelected] = useState<string | null>(null);
  const [commenting, setCommenting] = useState<Commenting | null>(null);
  const seq = useRef(0);

  const load = useCallback(async () => {
    const id = ++seq.current;
    setLoading(true);
    const result = ok(await request({ op: "workspace_diff", ws }));
    if (id !== seq.current) return;
    setLoading(false);
    if (!result.ok) {
      setError(result.error ?? "no diff");
      setDiff(null);
      return;
    }
    setError(null);
    setDiff(result as WorkspaceDiff);
    setVersion((v) => v + 1);
  }, [request, ws]);

  useEffect(() => {
    setSelected(null);
    setCommenting(null);
    setNote(null);
    if (live) void load();
  }, [ws, live, load]);

  const files = diff?.files ?? [];
  const file = files.find((f) => f.path === selected) ?? files[0];
  const { add, del } = tally(files);

  async function act(path: string, action: HunkAction, hunk: string) {
    setBusy(true);
    setNote(null);
    const result = ok(await request({ op: "diff_hunk", ws, path, action, hunk }));
    setBusy(false);
    if (!result.ok) setNote(result.error ?? "failed");
    setCommenting(null);
    await load();
  }

  async function send(path: string, c: Commenting, text: string): Promise<boolean> {
    setBusy(true);
    const result = ok(
      await request({
        op: "diff_comment",
        ws,
        path,
        text,
        ...(c.line ? { line: c.line } : {}),
        ...(c.quote.trim() ? { quote: c.quote.slice(0, 2000) } : {}),
      }),
    );
    setBusy(false);
    if (!result.ok) {
      setNote(result.error ?? "not sent");
      return false;
    }
    setNote("Comment sent to the agent.");
    setCommenting(null);
    return true;
  }

  return (
    <aside className="sp-panel diff-panel" aria-label="Diff">
      <div className="sp-h">
        <Icon name="branch" />
        <span>Changes</span>
        {diff && (
          <span className="mono">
            <span className="a-add">+{add}</span> <span className="a-del">-{del}</span>
          </span>
        )}
        <span className="spacer" />
        <button type="button" className="icon-btn" aria-label="Refresh" disabled={!live || busy || loading} onClick={() => void load()}>
          <Icon name="refresh" />
        </button>
        <button type="button" className="icon-btn" aria-label="Close diff" onClick={onClose}>
          <Icon name="x" />
        </button>
      </div>
      <div className="sp-b">
        {diff?.dir && (
          <p className="dp-dir" title={diff.dir}>
            <span className="mono">{diff.dir}</span>
            {!diff.trusted && <span> · not trusted in perch</span>}
          </p>
        )}
        {error && <p className="dp-err">{error}</p>}
        {note && (
          <p className="dp-note" onClick={() => setNote(null)}>
            {note}
          </p>
        )}
        {diff && (
          <ShipBar ws={ws} live={live} version={version} request={request} onChanged={() => void load()} onPr={onPr} />
        )}
        {diff && files.length === 0 && <p className="faint">No uncommitted changes.</p>}
        {files.length > 0 && (
          <div className="dp-files" role="listbox" aria-label="Changed files">
            {files.map((f) => (
              <button
                key={f.path}
                type="button"
                role="option"
                aria-selected={f === file}
                className={`dp-f${f === file ? " is-on" : ""}`}
                onClick={() => {
                  setSelected(f.path);
                  setCommenting(null);
                }}
              >
                <span className={`dp-st ${f.status}`}>{f.status[0].toUpperCase()}</span>
                <span className="mono">{f.path}</span>
              </button>
            ))}
            {!!diff?.more_files && <p className="faint">{diff.more_files} more files not listed</p>}
          </div>
        )}
        {file && !file.unreadable_name && (
          <div className="dp-file">
            {file.status === "conflict" && <p className="faint">Merge conflict: resolve it in the file first.</p>}
            {(["unstaged", "staged", "untracked"] as const).map((side) => (
              <Side
                key={side}
                file={file}
                side={side}
                label={side === "unstaged" ? "Not staged" : side === "staged" ? "Staged" : "New file"}
                busy={busy || !live}
                commenting={commenting}
                onAction={(path, action, hunk) => void act(path, action, hunk)}
                onComment={setCommenting}
                onSend={send}
              />
            ))}
          </div>
        )}
      </div>
    </aside>
  );
}
