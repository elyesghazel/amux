// Settings, MCP servers and skills (#84). Servers live in the daemon's
// config.toml and reach every Claude and Codex agent at its next start, in
// the folders they are enabled for. Env and header values are write-only:
// the daemon only sends their names back.

import { useCallback, useEffect, useState } from "react";

import { Icon } from "./icons";
import { isUrl, newServerChange, splitCommand, splitFolders } from "./mcp-edit";
import type {
  McpChange,
  McpServerCard,
  McpSkill,
  ReplyResult,
  Request,
} from "./protocol";

type Ask = (req: Request) => Promise<ReplyResult>;
type Save = (name: string, change: McpChange) => Promise<string | null>;

function failure(result: ReplyResult): string | null {
  if ("Err" in result) return result.Err;
  const value = result.Ok as { ok?: boolean; error?: string };
  return value?.ok === true ? null : (value?.error ?? "perch did not answer");
}

export function McpSettings({
  request,
  live,
}: {
  request: Ask;
  live: boolean;
}) {
  const [servers, setServers] = useState<McpServerCard[] | null>(null);
  const [skills, setSkills] = useState<McpSkill[]>([]);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(async () => {
    const result = await request({ op: "mcp" });
    const failed = failure(result);
    if (failed) return setError(failed);
    const value = (
      result as { Ok: { servers: McpServerCard[]; skills: McpSkill[] } }
    ).Ok;
    setError(null);
    setServers(value.servers);
    setSkills(value.skills);
  }, [request]);
  useEffect(() => {
    if (live) void load();
  }, [live, load]);

  const save: Save = async (name, change) => {
    const failed = failure(await request({ op: "mcp_set", name, ...change }));
    if (!failed) await load();
    return failed;
  };
  const remove = async (name: string) => {
    const failed = failure(await request({ op: "mcp_remove", name }));
    if (!failed) await load();
    return failed;
  };
  const toggleSkill = async (name: string, hidden: boolean) => {
    // Flip at once; a refusal reloads what the daemon has.
    setSkills((list) => list.map((s) => (s.name === name ? { ...s, hidden } : s)));
    const failed = failure(await request({ op: "skill_set", name, hidden }));
    setError(failed);
    await load();
  };

  return (
    <div className="prov">
      <p className="muted small">
        Servers here go to every Claude and Codex agent when it next starts, in
        every folder or only the ones listed. A folder you have not trusted
        still loads only these, nothing from the folder itself.
      </p>
      {!servers && <p className="muted small">{error ?? "Loading..."}</p>}
      {servers?.length === 0 && (
        <p className="faint small">No MCP servers yet.</p>
      )}
      {servers?.map((s) => (
        <ServerCard key={s.name} server={s} onSave={save} onRemove={remove} />
      ))}
      {servers && <AddServer onSave={save} />}
      <h4 className="mcp-sub">Skills</h4>
      {skills.length === 0 ? (
        <p className="faint small">
          No skills found in the agents&apos; config folders.
        </p>
      ) : (
        <div className="mcp-skills" role="group" aria-label="Skills">
          <p className="muted small">
            A hidden skill is left out of the composer&apos;s / menu.
          </p>
          {skills.map((skill) => (
            <label key={skill.name} className="prov-toggle">
              <input
                type="checkbox"
                checked={!skill.hidden}
                disabled={!live}
                onChange={(e) =>
                  void toggleSkill(skill.name, !e.target.checked)
                }
              />
              <span className="mono">{skill.name}</span>
            </label>
          ))}
        </div>
      )}
      {servers && error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
    </div>
  );
}

function ServerCard({
  server,
  onSave,
  onRemove,
}: {
  server: McpServerCard;
  onSave: Save;
  onRemove(name: string): Promise<string | null>;
}) {
  const [target, setTarget] = useState("");
  const [folders, setFolders] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const shown = server.url ?? server.command.join(" ");
  useEffect(() => {
    setTarget(shown);
    setFolders(server.projects.join("\n"));
  }, [shown, server.projects]);
  const run = async (work: () => Promise<string | null>) => {
    setBusy(true);
    const failed = await work();
    setBusy(false);
    setError(failed);
    return failed;
  };
  const secret = server.kind === "url" ? "Headers" : "Environment";
  const id = `mcp-${server.name}`;
  return (
    <section className="prov-card" aria-labelledby={id}>
      <div className="prov-head">
        <Icon name={server.kind === "url" ? "globe" : "term"} />
        <span className="prov-title">
          <b id={id}>{server.name}</b>
          <span className="faint mono">{shown}</span>
        </span>
        <span className="prov-state">
          {server.projects.length
            ? `${server.projects.length} folder${server.projects.length > 1 ? "s" : ""}`
            : "All folders"}
        </span>
        <label className="prov-toggle">
          <input
            type="checkbox"
            checked={server.enabled}
            disabled={busy}
            onChange={(e) =>
              void run(() => onSave(server.name, { enabled: e.target.checked }))
            }
          />
          <span>Enabled</span>
        </label>
      </div>
      {server.kind === "url" && (
        <p className="muted small">
          If it signs in with OAuth instead of a header, sign in once from the
          agent: /mcp in a Claude session, or{" "}
          <span className="mono">codex mcp login {server.name}</span>.
        </p>
      )}
      <details className="prov-more">
        <summary>Details</summary>
        <form
          className="prov-form"
          onSubmit={(e) => {
            e.preventDefault();
            // The URL comes back without its query (it may hold a key):
            // left as shown, it stays as saved.
            const change: McpChange =
              target.trim() === shown
                ? {}
                : isUrl(target)
                  ? { url: target.trim() }
                  : { url: "", command: splitCommand(target) };
            change.projects = splitFolders(folders);
            void run(() => onSave(server.name, change));
          }}
        >
          <label>
            <span>Command or URL</span>
            <input
              className="mono"
              value={target}
              onChange={(e) => setTarget(e.target.value)}
              spellCheck={false}
            />
          </label>
          <label>
            <span>Only in these folders</span>
            <textarea
              className="mono"
              rows={2}
              value={folders}
              placeholder="empty: every folder"
              onChange={(e) => setFolders(e.target.value)}
              spellCheck={false}
            />
          </label>
          <div className="mcp-actions">
            <button type="submit" className="button" disabled={busy}>
              Save
            </button>
            <button
              type="button"
              className="button quiet"
              disabled={busy}
              onClick={() => void run(() => onRemove(server.name))}
            >
              Remove
            </button>
          </div>
        </form>
        <Secrets
          label={secret}
          owner={server.name}
          names={server.kind === "url" ? server.headers : server.env}
          header={server.kind === "url"}
          busy={busy}
          onRemove={(name) =>
            run(() =>
              onSave(
                server.name,
                server.kind === "url"
                  ? { header_remove: [name] }
                  : { env_remove: [name] },
              ),
            )
          }
          onSet={(name, value) =>
            run(() =>
              onSave(
                server.name,
                server.kind === "url"
                  ? { header_set: { [name]: value } }
                  : { env_set: { [name]: value } },
              ),
            )
          }
        />
      </details>
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}

function Secrets({
  label,
  owner,
  names,
  header,
  busy,
  onRemove,
  onSet,
}: {
  label: string;
  owner: string;
  names: string[];
  header: boolean;
  busy: boolean;
  onRemove(name: string): Promise<string | null>;
  onSet(name: string, value: string): Promise<string | null>;
}) {
  const [name, setName] = useState("");
  const [value, setValue] = useState("");
  return (
    <div className="prov-env" role="group" aria-label={`${label} of ${owner}`}>
      <span className="set-t">{label}</span>
      {names.length === 0 && <span className="faint small">None set.</span>}
      {names.map((n) => (
        <div key={n} className="prov-var">
          <span className="mono">{n}</span>
          <span className="faint small">value hidden</span>
          <button
            type="button"
            className="icon-btn"
            aria-label={`Remove ${n}`}
            disabled={busy}
            onClick={() => void onRemove(n)}
          >
            <Icon name="x" />
          </button>
        </div>
      ))}
      <form
        className="prov-var"
        onSubmit={(e) => {
          e.preventDefault();
          const key = name.trim();
          if (!key) return;
          void onSet(key, value).then((failed) => {
            if (!failed) {
              setName("");
              setValue("");
            }
          });
        }}
      >
        <input
          className="mono"
          aria-label={header ? "Header name" : "Variable name"}
          placeholder={header ? "Authorization" : "NAME"}
          value={name}
          onChange={(e) =>
            setName(header ? e.target.value : e.target.value.toUpperCase())
          }
          spellCheck={false}
        />
        <input
          type="password"
          aria-label="Value"
          placeholder="value"
          autoComplete="off"
          value={value}
          onChange={(e) => setValue(e.target.value)}
        />
        <button
          type="submit"
          className="button"
          disabled={busy || !name.trim()}
        >
          Set
        </button>
      </form>
    </div>
  );
}

function AddServer({ onSave }: { onSave: Save }) {
  const [name, setName] = useState("");
  const [target, setTarget] = useState("");
  const [folders, setFolders] = useState("");
  const [error, setError] = useState<string | null>(null);
  return (
    <form
      className="prov-card mcp-add"
      aria-label="Add an MCP server"
      onSubmit={(e) => {
        e.preventDefault();
        if (!name.trim() || !target.trim()) return;
        void onSave(name.trim(), newServerChange(target, folders)).then(
          (failed) => {
            setError(failed);
            if (!failed) {
              setName("");
              setTarget("");
              setFolders("");
            }
          },
        );
      }}
    >
      <span className="set-t">Add a server</span>
      <div className="prov-form">
        <label>
          <span>Name</span>
          <input
            value={name}
            placeholder="e.g. github"
            onChange={(e) => setName(e.target.value.toLowerCase())}
            spellCheck={false}
          />
        </label>
        <label>
          <span>Command or URL</span>
          <input
            className="mono"
            value={target}
            placeholder="npx -y @scope/server, or https://..."
            onChange={(e) => setTarget(e.target.value)}
            spellCheck={false}
          />
        </label>
        <label>
          <span>Only in these folders</span>
          <input
            className="mono"
            value={folders}
            placeholder="empty: every folder"
            onChange={(e) => setFolders(e.target.value)}
            spellCheck={false}
          />
        </label>
      </div>
      <div>
        <button
          type="submit"
          className="button"
          disabled={!name.trim() || !target.trim()}
        >
          Add
        </button>
      </div>
      <p className="faint small">
        Secrets (env or headers) are set after adding, under Details.
      </p>
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
    </form>
  );
}
