// Rooms (#36): the mentioned profiles' part of a thread. Names and replies
// are untrusted: text only.

import { Markdown } from "./md";
import type { Profile } from "./mentions";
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

export function Avatar({ profile }: { profile: Profile }) {
  return (
    <span className="room-av" aria-hidden="true">
      {visible(profile.avatar || profile.name.slice(0, 1).toUpperCase())}
    </span>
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
