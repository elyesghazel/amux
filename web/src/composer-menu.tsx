// The composer's completion menu: `@` names profiles (#36) and files in the
// agent's folder, `/` as the first word lists the agent's commands (#82).
// Everything in it comes from the daemon, the agent or the agent's folder:
// shown as text, inserted as text.

import { useEffect, useRef, useState } from "react";
import {
  commandSuggestions,
  MENU_SIZE,
  pathAt,
  replaceWord,
  type SlashCommand,
  slashAt,
} from "./completions";
import { complete, type Profile, suggestions } from "./mentions";
import { Avatar, type RoomHost } from "./rooms";
import { visible } from "./visible";

export interface ComposerSources {
  /** Profiles to mention (#36); undefined where none can be. */
  room?: RoomHost;
  /** The agent's slash commands, or null when the daemon didn't list them. */
  commands?: () => Promise<SlashCommand[] | null>;
  /** Files and folders in the agent's folder that fit a query. */
  files?: (query: string) => Promise<string[] | null>;
}

type Item =
  | { kind: "profile"; key: string; profile: Profile }
  | { kind: "command"; key: string; command: SlashCommand }
  | { kind: "file"; key: string; path: string };

/** Wait this long after the last key before searching files. */
const FILE_DELAY = 120;

/** The state of the menu for the composer's text and caret. */
export function useComposerMenu(
  sources: ComposerSources,
  text: string,
  caret: number,
  apply: (text: string, caret: number) => void,
) {
  const slash = sources.commands ? slashAt(text, caret) : null;
  const at = sources.room || sources.files ? pathAt(text, caret) : null;
  const word = slash ?? at;
  const [profiles, setProfiles] = useState<Profile[]>([]);
  const [commands, setCommands] = useState<SlashCommand[]>([]);
  const [files, setFiles] = useState<{ query: string; paths: string[] }>({ query: "", paths: [] });
  const [picked, setPicked] = useState(0);
  const [closed, setClosed] = useState<string | null>(null);
  const sourcesRef = useRef(sources);
  sourcesRef.current = sources;
  const slashOpen = slash !== null;
  const atOpen = at !== null;
  // Read again each time a word is started, so new profiles and commands
  // (a plugin installed meanwhile) show up.
  useEffect(() => {
    if (!slashOpen) return;
    let current = true;
    void sourcesRef.current.commands?.().then((list) => current && setCommands(list ?? []));
    return () => {
      current = false;
    };
  }, [slashOpen]);
  useEffect(() => {
    if (!atOpen) return;
    let current = true;
    void sourcesRef.current.room?.profiles().then((list) => current && setProfiles(list));
    return () => {
      current = false;
    };
  }, [atOpen]);
  const fileQuery = at?.query ?? null;
  useEffect(() => {
    if (fileQuery === null || !sourcesRef.current.files) return;
    let current = true;
    const timer = setTimeout(() => {
      void sourcesRef.current.files?.(fileQuery).then((paths) => {
        if (current) setFiles({ query: fileQuery, paths: paths ?? [] });
      });
    }, FILE_DELAY);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [fileQuery]);
  useEffect(() => {
    if (!word) setClosed(null);
  }, [word]);
  useEffect(() => setPicked(0), [word?.query]);

  let items: Item[] = [];
  const closedHere = word && closed === `${slash ? "/" : "@"}${word.start}`;
  if (slash && !closedHere) {
    items = commandSuggestions(commands, slash.query).map((command) => ({
      kind: "command",
      key: `/${command.name}`,
      command,
    }));
    // A command typed out in full leaves Enter to send it.
    if (items.length === 1 && commands.some((c) => c.name === slash.query)) items = [];
  } else if (at && !closedHere) {
    const named = /^[a-z0-9-]*$/.test(at.query) ? suggestions(profiles, at.query) : [];
    const people: Item[] = named.map((profile) => ({ kind: "profile", key: `@${profile.handle}`, profile }));
    // Paths answer an older query until the new answer is in: keep them only
    // while they still fit.
    const q = at.query.toLowerCase();
    const paths = files.paths.filter((p) => files.query === at.query || p.toLowerCase().includes(q));
    const found: Item[] = paths.map((path) => ({ kind: "file", key: `#${path}`, path }));
    items = [...people, ...found].slice(0, MENU_SIZE);
    const exact =
      items.length === 1 &&
      ((items[0]!.kind === "profile" && items[0]!.profile.handle === at.query) ||
        (items[0]!.kind === "file" && items[0]!.path === at.query));
    if (exact) items = [];
  }
  const index = Math.min(picked, Math.max(0, items.length - 1));

  function accept(item: Item) {
    if (!word) return;
    const done =
      item.kind === "profile"
        ? complete(text, word.start, caret, item.profile.handle)
        : item.kind === "command"
          ? replaceWord(text, word.start, caret, `/${item.command.name}`)
          : replaceWord(text, word.start, caret, `@${item.path}`);
    apply(done.text, done.caret);
  }
  /** True when the menu took the key. */
  function key(event: React.KeyboardEvent): boolean {
    if (!items.length || event.nativeEvent.isComposing) return false;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      setPicked((index + (event.key === "ArrowDown" ? 1 : items.length - 1)) % items.length);
    } else if ((event.key === "Enter" && !event.shiftKey) || (event.key === "Tab" && !event.shiftKey)) {
      accept(items[index]!);
    } else if (event.key === "Escape") {
      setClosed(`${slash ? "/" : "@"}${word!.start}`);
    } else {
      return false;
    }
    event.preventDefault();
    event.stopPropagation();
    return true;
  }
  return { items, index, accept, key, label: slash ? "Commands" : "Mentions" };
}

export function ComposerMenu({ menu }: { menu: ReturnType<typeof useComposerMenu> }) {
  if (!menu.items.length) return null;
  return (
    <ul className="mention-menu" role="listbox" aria-label={menu.label}>
      {menu.items.map((item, i) => (
        <li key={item.key} role="option" aria-selected={i === menu.index}>
          <button
            type="button"
            tabIndex={-1}
            // The box keeps its focus.
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => menu.accept(item)}
          >
            {item.kind === "profile" && (
              <>
                <Avatar profile={item.profile} />
                <span className="strong">@{item.profile.handle}</span>
                <span className="faint">{visible(item.profile.name)}</span>
              </>
            )}
            {item.kind === "command" && (
              <>
                <span className="strong menu-name">/{item.command.name}</span>
                <span className="faint">
                  {visible(item.command.description || item.command.hint)}
                </span>
              </>
            )}
            {item.kind === "file" && (
              <span className="menu-path" title={visible(item.path)}>
                {visible(item.path)}
              </span>
            )}
          </button>
        </li>
      ))}
    </ul>
  );
}
