// The thread menu in a pane header (#32): settle, archive, pin.

import { useEffect, useRef, useState } from "react";
import { Icon } from "./icons";
import type { PaneMeta, ThreadAction } from "./protocol";
import { threadChoices } from "./threads";

const icons = { settle: "check", archive: "archive", restore: "refresh", pin: "pin", unpin: "pin" } as const;

export function ThreadMenu({
  meta,
  live,
  onAction,
  onChatMove,
}: {
  meta: PaneMeta;
  live: boolean;
  onAction(meta: PaneMeta, action: ThreadAction): void;
  /** Shown for a No folder chat (#111). */
  onChatMove?: (meta: PaneMeta) => void;
}) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLSpanElement>(null);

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

  if (!meta.agent) return null;
  return (
    <span className="thread-menu" ref={box}>
      <button
        type="button"
        className="thread-more"
        aria-label="Thread actions"
        title={meta.agent.pinned ? "Thread actions (pinned)" : "Thread actions"}
        aria-haspopup="menu"
        aria-expanded={open}
        disabled={!live}
        onClick={() => setOpen(!open)}
      >
        <Icon name={meta.agent.pinned ? "pin" : "more"} />
      </button>
      {open && (
        <div className="pop thread-pop" role="menu" aria-label="Thread actions">
          {threadChoices(meta.agent).map((c) => (
            <button
              key={c.action}
              type="button"
              role="menuitem"
              className="pop-o tall"
              disabled={c.disabled}
              onClick={() => {
                setOpen(false);
                onAction(meta, c.action);
              }}
            >
              <Icon name={icons[c.action]} />
              <span className="pop-t">
                <span>{c.label}</span>
                <span className="faint">{c.note}</span>
              </span>
            </button>
          ))}
          {onChatMove && (
            <button
              type="button"
              role="menuitem"
              className="pop-o tall"
              onClick={() => {
                setOpen(false);
                onChatMove(meta);
              }}
            >
              <Icon name="folder" />
              <span className="pop-t">
                <span>Turn into a workspace</span>
                <span className="faint">move the chat's folder out of Chats</span>
              </span>
            </button>
          )}
        </div>
      )}
    </span>
  );
}
