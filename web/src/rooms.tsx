// Rooms (#36): the @ menu of the composer, and the mentioned profiles' part of
// a thread. Names and replies are untrusted: text only.

import { useEffect, useRef, useState } from "react";
import { Markdown } from "./md";
import { complete, mentionAt, type Profile, suggestions } from "./mentions";
import { activity, activityLabel } from "./model";
import type { PaneId, PaneMeta } from "./protocol";
import { visible } from "./visible";

export interface RoomHost {
  profiles(): Promise<Profile[]>;
  /** One message to the named profiles of the thread; null, or why not. */
  say(pane: PaneId, handles: string[], text: string): Promise<string | null>;
  /** The open profile sessions of the thread in `pane`. */
  members(pane: PaneId): PaneMeta[];
}

function Avatar({ profile }: { profile: Profile }) {
  return (
    <span className="room-av" aria-hidden="true">
      {visible(profile.avatar || profile.name.slice(0, 1).toUpperCase())}
    </span>
  );
}

/** The state of the @ menu for the composer's text and caret. */
export function useMentionMenu(
  room: RoomHost | undefined,
  text: string,
  caret: number,
  apply: (text: string, caret: number) => void,
) {
  const at = room ? mentionAt(text, caret) : null;
  const typing = at !== null;
  const [profiles, setProfiles] = useState<Profile[]>([]);
  const [picked, setPicked] = useState(0);
  const [closed, setClosed] = useState<number | null>(null);
  const roomRef = useRef(room);
  roomRef.current = room;
  // Read again each time a name is started, so a new profile shows up.
  useEffect(() => {
    if (!typing) {
      setClosed(null);
      return;
    }
    let current = true;
    void roomRef.current?.profiles().then((list) => current && setProfiles(list));
    return () => {
      current = false;
    };
  }, [typing]);
  useEffect(() => setPicked(0), [at?.query]);
  const list = at && closed !== at.start ? suggestions(profiles, at.query) : [];
  // A name typed out in full leaves Enter to send the message.
  const shown = list.length === 1 && list[0]!.handle === at?.query ? [] : list;
  const index = Math.min(picked, Math.max(0, shown.length - 1));
  function accept(profile: Profile) {
    if (!at) return;
    const done = complete(text, at.start, caret, profile.handle);
    apply(done.text, done.caret);
  }
  /** True when the menu took the key. */
  function key(event: React.KeyboardEvent): boolean {
    if (!shown.length || event.nativeEvent.isComposing) return false;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      setPicked((index + (event.key === "ArrowDown" ? 1 : shown.length - 1)) % shown.length);
    } else if ((event.key === "Enter" && !event.shiftKey) || (event.key === "Tab" && !event.shiftKey)) {
      accept(shown[index]!);
    } else if (event.key === "Escape") {
      setClosed(at!.start);
    } else {
      return false;
    }
    event.preventDefault();
    event.stopPropagation();
    return true;
  }
  return { shown, index, accept, key };
}

export function MentionMenu({ menu }: { menu: ReturnType<typeof useMentionMenu> }) {
  if (!menu.shown.length) return null;
  return (
    <ul className="mention-menu" role="listbox" aria-label="Agents">
      {menu.shown.map((profile, i) => (
        <li key={profile.handle} role="option" aria-selected={i === menu.index}>
          <button
            type="button"
            tabIndex={-1}
            // The box keeps its focus.
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => menu.accept(profile)}
          >
            <Avatar profile={profile} />
            <span className="strong">@{profile.handle}</span>
            <span className="faint">{visible(profile.name)}</span>
          </button>
        </li>
      ))}
    </ul>
  );
}

/** The user's message to profiles, as the thread keeps it. */
export function RoomAsk({ id, text, to }: { id: number; text: string; to: Profile[] }) {
  return (
    <div className="room-ask" data-event={id}>
      <div className="msg user">{visible(text)}</div>
      <span className="faint room-to">to {to.map((p) => `@${p.handle}`).join(", ")}</span>
    </div>
  );
}

export function RoomReply({
  id,
  from,
  text,
  failed,
  open,
}: {
  id: number;
  from: Profile;
  text: string;
  failed: boolean;
  /** Absent once the profile's pane is closed. */
  open?: () => void;
}) {
  return (
    <div className={`room-reply${failed ? " failed" : ""}`} data-event={id}>
      <div className="room-who">
        <Avatar profile={from} />
        <span className="strong">{visible(from.name)}</span>
        <span className="faint">@{visible(from.handle)}{failed ? " · turn failed" : ""}</span>
        <span className="spacer" />
        {open && (
          <button type="button" className="link-btn" onClick={open}>
            Open
          </button>
        )}
      </div>
      <div className="msg assistant md">
        <Markdown text={visible(text)} />
      </div>
    </div>
  );
}

/** The members at work or waiting for you, under the thread. */
export function RoomStatus({ members, open }: { members: PaneMeta[]; open(pane: PaneId): void }) {
  const active = members.filter((m) => m.agent && (m.agent.busy || m.agent.pending.length > 0));
  if (!active.length) return null;
  return (
    <div className="room-status" role="status">
      {active.map((m) => (
        <button type="button" key={m.id} className="room-member" onClick={() => open(m.id)}>
          <span className={`sd ${activity(m)}`} aria-hidden="true" />
          <span className="strong">@{visible(m.agent!.profile!.handle)}</span>
          <span className="faint">{activityLabel[activity(m)]}</span>
        </button>
      ))}
    </div>
  );
}
