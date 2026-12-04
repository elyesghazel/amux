// Permission modes (#62, screens 21-23): the picker behind the mode chip in
// the pane header and the composer, the Bypass confirm, and the red badge an
// agent in Bypass carries everywhere it appears.
import { useEffect, useRef, useState } from "react";
import { Icon, type IconName } from "./icons";
import { Dialog } from "./palette";

export const BYPASS = "bypassPermissions";

interface ModeOption {
  id: string;
  label: string;
  note: string;
  icon: IconName;
  tag?: string;
}

const CLAUDE: ModeOption[] = [
  { id: "default", label: "Ask", note: "Ask before edits and commands", icon: "shield", tag: "default" },
  { id: "acceptEdits", label: "Accept edits", note: "Edits run, commands still ask", icon: "pencil" },
  { id: "plan", label: "Plan", note: "Reads and plans, changes nothing", icon: "listCheck" },
  { id: "auto", label: "Auto", note: "Claude's classifier allows safe tools, asks for risky ones", icon: "bolt" },
];

// Codex's approval policies, by the closest Claude mode. It has no Accept
// edits, and perch never sends its never-ask policy.
const CODEX: ModeOption[] = [
  { id: "untrusted", label: "Ask", note: "Asks before commands it doesn't know are safe", icon: "shield" },
  { id: "read-only", label: "Plan", note: "Read-only sandbox, changes nothing", icon: "listCheck" },
  { id: "default", label: "Auto", note: "Works in the folder, asks to go beyond it", icon: "bolt", tag: "default" },
];

// ACP agents (#78): perch answers their permission requests itself.
const ACP: ModeOption[] = [
  { id: "default", label: "Ask", note: "Asks whenever the agent asks", icon: "shield", tag: "default" },
  { id: "acceptEdits", label: "Accept edits", note: "Edits in the folder run, the rest still asks", icon: "pencil" },
];

const BYPASS_OPTION: ModeOption = {
  id: BYPASS,
  label: "Bypass",
  note: "Runs every tool without asking",
  icon: "alert",
};

/** The modes a provider offers that ask before risky tools; Bypass is apart. */
export function safeModes(provider: string): ModeOption[] {
  return provider === "codex" ? CODEX : provider === "acp" ? ACP : CLAUDE;
}

function offersBypass(provider: string): boolean {
  return provider !== "codex" && provider !== "acp";
}

export function modeLabel(provider: string, mode: string | null | undefined): string {
  if (mode === BYPASS) return "Bypass";
  const found = safeModes(provider).find((m) => m.id === (mode || "default"));
  return found?.label ?? mode ?? "Ask";
}

/** The next safe mode, as Shift+Tab cycles them. From Bypass: the first. */
export function nextSafeMode(provider: string, mode: string): string {
  const modes = safeModes(provider);
  const at = modes.findIndex((m) => m.id === mode);
  return modes[(at + 1) % modes.length].id;
}

/** The red badge of an agent running in Bypass; nothing otherwise. */
export function BypassBadge({ mode }: { mode: string | null | undefined }) {
  if (mode !== BYPASS) return null;
  return (
    <span className="mode-badge is-bypass" title="Bypass: every tool runs without asking">
      <Icon name="alert" />
      Bypass
    </span>
  );
}

export interface ModePickerProps {
  provider: string;
  mode: string;
  /** The chip in the pane header ("badge") or in a composer ("chip"). */
  variant: "badge" | "chip";
  disabled?: boolean;
  /** Open the list below the chip instead of above it (a composer at the top). */
  below?: boolean;
  /** The folder the agent works in, named in the Bypass confirm. */
  cwd?: string | null;
  /** Bypass was picked before a folder: the caller asks for one first (#105). */
  onBypassNeedsFolder?(): void;
  /** Apply the pick; Bypass only reaches this after the confirm. Resolves
   * to an error to show, or null. */
  onPick(mode: string, confirmBypass: boolean): Promise<string | null>;
}

/** The mode chip and the list it opens (21); Bypass asks first (22). */
export function ModePicker({ provider, mode, variant, disabled, below, cwd, onBypassNeedsFolder, onPick }: ModePickerProps) {
  const [open, setOpen] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const box = useRef<HTMLSpanElement>(null);
  const bypass = mode === BYPASS;

  useEffect(() => {
    if (!open) return;
    const away = (e: PointerEvent) => {
      if (box.current && !box.current.contains(e.target as Node)) setOpen(false);
    };
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    document.addEventListener("pointerdown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("pointerdown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);

  async function pick(next: string, confirmed: boolean) {
    setOpen(false);
    if (next === mode) return;
    if (next === BYPASS && !confirmed) {
      if (!cwd && onBypassNeedsFolder) {
        onBypassNeedsFolder();
        return;
      }
      setConfirming(true);
      return;
    }
    setConfirming(false);
    setError(await onPick(next, next === BYPASS));
  }

  const options = safeModes(provider);
  return (
    <span className="mode-pick" ref={box}>
      <button
        type="button"
        className={`${variant === "badge" ? "mode-chip" : "chip"}${bypass ? " is-bypass" : ""}`}
        aria-haspopup="listbox"
        aria-expanded={open}
        disabled={disabled}
        title={`Permission mode: ${modeLabel(provider, mode)}${disabled ? ", not while the agent is stopped" : ""}`}
        onClick={() => setOpen(!open)}
      >
        <Icon name={bypass ? "alert" : "shield"} />
        {modeLabel(provider, mode)}
        <Icon name="chevDown" className="cv" />
      </button>
      {open && (
        <div className={`pop mode-pop${variant === "chip" && !below ? " up" : ""}`} role="listbox" aria-label="Permission mode">
          <div className="pop-h">Permission mode</div>
          {options.map((o) => (
            <button
              key={o.id}
              type="button"
              role="option"
              aria-selected={o.id === mode}
              className="pop-o tall"
              onClick={() => void pick(o.id, false)}
            >
              <Icon name={o.icon} />
              <span className="pop-t">
                <span>{o.label}</span>
                <span className="faint">{o.note}</span>
              </span>
              {o.tag && <span className="r faint">{o.tag}</span>}
              {o.id === "auto" && <span className="r faint">Claude only</span>}
              {o.id === mode && <Icon name="check" className="ok" />}
            </button>
          ))}
          {offersBypass(provider) && (
            <>
              <div className="pop-sep" />
              <button
                type="button"
                role="option"
                aria-selected={bypass}
                className="pop-o tall is-danger"
                onClick={() => void pick(BYPASS, false)}
              >
                <Icon name={BYPASS_OPTION.icon} />
                <span className="pop-t">
                  <span>{BYPASS_OPTION.label}</span>
                  <span className="faint">
                    {!cwd && onBypassNeedsFolder ? "Pick a folder first: Bypass holds for one folder" : BYPASS_OPTION.note}
                  </span>
                </span>
                {bypass && <Icon name="check" className="ok" />}
              </button>
            </>
          )}
          <div className="pop-sep" />
          <div className="pop-f faint">
            <kbd>Shift</kbd>
            <kbd>Tab</kbd> cycles {options.map((o) => o.label).join(", ")}.
            {offersBypass(provider) && " Bypass only from here."}
          </div>
        </div>
      )}
      {confirming && (
        <BypassConfirm
          provider={provider}
          cwd={cwd ?? null}
          onCancel={() => setConfirming(false)}
          onConfirm={() => void pick(BYPASS, true)}
        />
      )}
      {error && (
        <span className="mode-err" role="alert">
          {error}
        </span>
      )}
    </span>
  );
}

/** Turning Bypass on asks every time (22): what it does, where, how to leave. */
export function BypassConfirm({
  provider,
  cwd,
  onCancel,
  onConfirm,
}: {
  provider: string;
  cwd: string | null;
  onCancel(): void;
  onConfirm(): void;
}) {
  const name = provider === "codex" ? "Codex" : provider;
  return (
    <Dialog label="Turn on Bypass" onClose={onCancel} className="bypass-dlg">
      <div
        className="dlg-warn"
        onKeyDown={(e) => {
          if (e.key === "Escape") onCancel();
        }}
      >
        <span className="dlg-warn-ic">
          <Icon name="alert" />
        </span>
        <h2>Turn on Bypass for {name}?</h2>
        <p className="muted">
          {name} will run every tool without asking: shell commands, file writes and deletes, network, git push. Nothing
          reaches your inbox until it stops.
        </p>
        <ul>
          <li>
            Only this thread{cwd ? <>, in <span className="mono">{cwd}</span></> : null}
          </li>
          <li>A red bypass badge stays on the pane and in the sidebar</li>
          <li>Switch back any time from the badge, or Shift+Tab</li>
        </ul>
        <div className="dialog-actions">
          <button type="button" className="button" autoFocus onClick={onCancel}>
            Cancel
          </button>
          <span className="spacer" />
          <button type="button" className="button danger" onClick={onConfirm}>
            Turn on Bypass
          </button>
        </div>
      </div>
    </Dialog>
  );
}
