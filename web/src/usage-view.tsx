// The usage pill next to Inbox and its popover (screens 05 and 05b, #65).

import { useEffect, useRef, useState } from "react";
import { providerName } from "./agent";
import { Icon, ProviderMark } from "./icons";
import type { ReplyResult } from "./protocol";
import { RINGS, type UsageRow, agents, confirmText, providerShare, ringShare, rowName } from "./usage";

/** "16:00" today, "Mon 18:00" on another day. */
export function resetTime(seconds: number): string {
  const at = new Date(seconds * 1000);
  const today = at.toDateString() === new Date().toDateString();
  return at.toLocaleString([], { weekday: today ? undefined : "short", hour: "2-digit", minute: "2-digit" });
}

/** The time now in Unix seconds, ticking, so passed resets drop out. */
export function useNow(): number {
  const [now, setNow] = useState(() => Math.floor(Date.now() / 1000));
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Math.floor(Date.now() / 1000)), 20_000);
    return () => window.clearInterval(timer);
  }, []);
  return now;
}

function Arc({ r, share }: { r: number; share: number | null }) {
  const length = 2 * Math.PI * r;
  return (
    <>
      <circle className="g-t" cx="10" cy="10" r={r} />
      {share !== null && share > 0 && (
        <circle
          className="g-v"
          cx="10"
          cy="10"
          r={r}
          strokeDasharray={`${(length * Math.min(100, share)) / 100} ${length}`}
          transform="rotate(-90 10 10)"
        />
      )}
    </>
  );
}

function Row({ row, onUse }: { row: UsageRow; onUse(): void }) {
  const five = row.fiveHour;
  const share = ringShare(row);
  const pending = row.attempt?.state === "pending";
  return (
    <div className={`u-p${row.atLimit ? " is-full" : ""}`}>
      <svg className="g1" viewBox="0 0 20 20" aria-hidden="true">
        <Arc r={8} share={share} />
      </svg>
      <div className="u-pt">
        <b>
          <ProviderMark provider={row.provider} />
          {rowName(row, providerName(row.provider))}
        </b>
        {row.atLimit ? (
          <span className="u-amb">At the limit{row.resumesAt ? `, resumes ${resetTime(row.resumesAt)}` : ""}</span>
        ) : five ? (
          <span>5-hour window{five.resets_at ? `, resets ${resetTime(five.resets_at)}` : ""}</span>
        ) : (
          <span>5-hour window: no current report</span>
        )}
        {row.paused.length > 0 && <span>{agents(row.paused.length)} paused</span>}
        {row.weekly && (
          <span>
            Weekly {row.weekly.used}%{row.weekly.resets_at ? `, resets ${resetTime(row.weekly.resets_at)}` : ""}
          </span>
        )}
      </div>
      <span className="u-n">{share === null ? "–" : `${share}%`}</span>
      {(row.resets > 0 || row.attempt) && (
        <div className="u-free">
          <div className="u-free-t">
            {row.resets > 0 && <b>{row.resets === 1 ? "1 free reset" : `${row.resets} free resets`}</b>}
            <span role="status">{row.attempt?.message ?? "Resets the limit now, paused agents resume."}</span>
          </div>
          {row.resets > 0 && (
            <button type="button" className="button primary" disabled={pending} onClick={onUse}>
              Use 1 of {row.resets}
            </button>
          )}
        </div>
      )}
    </div>
  );
}

export interface UsageProps {
  rows: UsageRow[];
  live: boolean;
  /** Closed, open, or open with the confirm for an account. */
  open: boolean | { confirm: string };
  onOpen(open: boolean | { confirm: string }): void;
  onReset(provider: string, account: string, expect: number): Promise<ReplyResult>;
}

export function Usage({ rows, live, open, onOpen, onReset }: UsageProps) {
  const box = useRef<HTMLDivElement>(null);
  const [error, setError] = useState<string | null>(null);
  const asked = typeof open === "object" ? open.confirm : null;
  const confirm = rows.find((r) => r.account !== null && r.account === asked && r.resets > 0) ?? null;
  const confirmName = confirm ? rowName(confirm, providerName(confirm.provider)) : "";
  const text = confirm ? confirmText(confirm, providerName(confirm.provider)) : null;
  // The count the confirm was first shown with: a change means reading it
  // again. Until it is captured nothing can be sent.
  const [seen, setSeen] = useState<number | null>(null);
  const shown = confirm !== null;
  useEffect(() => setSeen(confirm ? confirm.resets : null), [asked, shown]);

  const isOpen = open !== false;
  useEffect(() => {
    if (!isOpen) {
      setError(null);
      return;
    }
    const outside = (event: PointerEvent) => {
      if (!box.current?.contains(event.target as Node)) onOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.stopPropagation();
      onOpen(false);
    };
    document.addEventListener("pointerdown", outside);
    document.addEventListener("keydown", escape, true);
    return () => {
      document.removeEventListener("pointerdown", outside);
      document.removeEventListener("keydown", escape, true);
    };
  }, [isOpen, onOpen]);

  const [outer, inner] = RINGS.map((p) => providerShare(rows, p));
  const hot = rows.some((r) => r.atLimit);
  const summary = rows
    .map((r) => `${rowName(r, providerName(r.provider))} ${ringShare(r) === null ? "no report" : `${ringShare(r)}%`}`)
    .join(", ");

  const use = async () => {
    if (!confirm?.account || seen === null) return;
    setError(null);
    onOpen(true);
    const result = await onReset(confirm.provider, confirm.account, seen);
    if ("Err" in result) setError(result.Err);
  };

  return (
    <div className="usage" ref={box}>
      <button
        type="button"
        className={`u-pill${hot ? " is-hot" : ""}${isOpen ? " is-open" : ""}`}
        aria-haspopup="dialog"
        aria-expanded={isOpen}
        aria-label={`Usage${summary ? `: ${summary}` : ""}`}
        title={summary || "Usage"}
        onClick={() => onOpen(!isOpen)}
      >
        <svg className="g2" viewBox="0 0 20 20" aria-hidden="true">
          <Arc r={8} share={outer} />
          <Arc r={4} share={inner} />
        </svg>
        <span className="u-label">Usage</span>
      </button>
      {isOpen && (
        <div className="u-pop" role="dialog" aria-label="Usage">
          <div className="u-pop-h">
            <span>Usage</span>
            <span className="faint">5-hour windows and weekly caps</span>
          </div>
          {rows.length === 0 && (
            <p className="u-pop-f">Nothing reported yet. It appears once a Claude or Codex agent runs.</p>
          )}
          {rows.map((row) => (
            <Row
              key={row.account ?? row.provider}
              row={row}
              onUse={() => row.account && onOpen({ confirm: row.account })}
            />
          ))}
          {error && (
            <p className="u-pop-f u-err" role="alert">
              {error}
            </p>
          )}
          {confirm && text && (
            <div className="u-conf" role="alertdialog" aria-label={`Use a free ${confirmName} reset?`}>
              <div className="u-conf-h">
                <ProviderMark provider={confirm.provider} />
                Use a free {confirmName} reset?
              </div>
              <p>{text.what}</p>
              <p className="faint">{text.account}</p>
              <p className="faint">{text.left}</p>
              {seen !== null && confirm.resets !== seen && (
                <p className="u-amb">The number of resets changed. Close this and look again.</p>
              )}
              <div className="u-conf-b">
                <button type="button" className="button quiet" autoFocus onClick={() => onOpen(true)}>
                  Cancel
                </button>
                <button
                  type="button"
                  className="button primary"
                  disabled={!live || confirm.resets !== seen}
                  onClick={() => void use()}
                >
                  <Icon name="refresh" />
                  Use reset
                </button>
              </div>
            </div>
          )}
          {rows.length > 0 && (
            <div className="u-pop-f">
              Outer ring Claude, inner ring Codex. Free resets are shown where a provider lets perch use them: Claude
              Code offers its own only in its terminal.
            </div>
          )}
        </div>
      )}
    </div>
  );
}
