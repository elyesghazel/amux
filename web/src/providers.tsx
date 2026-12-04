// Settings, Providers (#76): every agent preset is one provider account.
// Each card says whether its CLI is installed and signed in, with the next
// step, and edits the preset in the daemon's config.toml. Environment values
// are write-only: the daemon only ever sends their names back.

import { useCallback, useEffect, useState } from "react";

import { Icon, ProviderMark } from "./icons";
import { SuggestedProviders } from "./provider-install";
import type {
  ProviderCard,
  ProviderChange,
  ReplyResult,
  Request,
} from "./protocol";

type Ask = (req: Request) => Promise<ReplyResult>;

const NAMES: Record<string, string> = { claude: "Claude Code", codex: "Codex" };

function unwrap<T>(result: ReplyResult): { value: T } | { error: string } {
  if ("Err" in result) return { error: result.Err };
  const value = result.Ok as { ok?: boolean; error?: string };
  if (value?.ok !== true)
    return { error: value?.error ?? "perch did not answer" };
  return { value: result.Ok as T };
}

function words(text: string): string[] {
  return text.split(/[\s,]+/).filter(Boolean);
}

export function ProvidersSettings({
  request,
  live,
  onSignIn,
}: {
  request: Ask;
  live: boolean;
  /** Open a terminal pane with the CLI's own sign-in for this preset. */
  onSignIn(preset: string): Promise<string | null>;
}) {
  const [cards, setCards] = useState<ProviderCard[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const check = useCallback(async () => {
    setChecking(true);
    const reply = unwrap<{ providers: ProviderCard[] }>(
      await request({ op: "providers" }),
    );
    setChecking(false);
    if ("error" in reply) setError(reply.error);
    else {
      setError(null);
      setCards(reply.value.providers);
    }
  }, [request]);
  useEffect(() => {
    if (live) void check();
  }, [live, check]);

  const save = async (preset: string, change: ProviderChange) => {
    const reply = unwrap(
      await request({ op: "provider_set", preset, ...change }),
    );
    if ("error" in reply) return reply.error;
    await check();
    return null;
  };
  const addAccount = async (from: string, name: string) => {
    const reply = unwrap(
      await request({ op: "provider_account_add", from, name }),
    );
    if ("error" in reply) return reply.error;
    await check();
    return null;
  };
  const firsts = new Map<string, string>();
  for (const c of cards ?? [])
    if (!firsts.has(c.provider)) firsts.set(c.provider, c.preset);

  return (
    <div className="prov">
      <p className="muted small">
        Each agent preset is one account. perch probes the CLI on this machine;
        signing in happens in a terminal pane with the CLI&apos;s own login, so
        perch never sees the token.
      </p>
      <SuggestedProviders request={request} live={live} onInstalled={() => void check()} />
      {!cards && (
        <p className="muted small">{error ?? "Checking this machine..."}</p>
      )}
      {cards?.map((card) => (
        <Card key={card.preset} card={card} onSave={save} onSignIn={onSignIn} />
      ))}
      {[...firsts].map(([provider, preset]) => (
        <AddAccount
          key={provider}
          provider={provider}
          from={preset}
          onAdd={addAccount}
        />
      ))}
      {cards && error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
      <div>
        <button
          type="button"
          className="button quiet"
          disabled={checking || !live}
          onClick={() => void check()}
        >
          {checking ? "Checking..." : "Check again"}
        </button>
      </div>
    </div>
  );
}

function status(card: ProviderCard): {
  text: string;
  next: string | null;
  tone: "ok" | "need" | "off";
} {
  const name = NAMES[card.provider] ?? card.provider;
  if (!card.enabled) return { text: "Off", next: null, tone: "off" };
  if (card.installed === false)
    return {
      text: "Not installed",
      next: `Install ${name} on this machine, or set the path to its CLI below.`,
      tone: "need",
    };
  if (card.signed_in === false)
    return {
      text: "Sign in",
      next: `Sign in opens a terminal with ${name}'s own login.`,
      tone: "need",
    };
  if (card.signed_in)
    return {
      text: card.plan ? `Signed in · ${card.plan}` : "Signed in",
      next: null,
      tone: "ok",
    };
  return { text: card.error ?? "Unknown", next: null, tone: "off" };
}

function Card({
  card,
  onSave,
  onSignIn,
}: {
  card: ProviderCard;
  onSave(preset: string, change: ProviderChange): Promise<string | null>;
  onSignIn(preset: string): Promise<string | null>;
}) {
  const [program, setProgram] = useState(card.program ?? "");
  const [args, setArgs] = useState(card.args.join(" "));
  const [model, setModel] = useState(card.model ?? "");
  const [models, setModels] = useState(card.models.join(", "));
  const [envName, setEnvName] = useState("");
  const [envValue, setEnvValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    setProgram(card.program ?? "");
    setArgs(card.args.join(" "));
    setModel(card.model ?? "");
    setModels(card.models.join(", "));
  }, [card]);
  const run = async (work: () => Promise<string | null>) => {
    setBusy(true);
    const failed = await work();
    setBusy(false);
    setError(failed);
    return failed;
  };
  const s = status(card);
  const id = `prov-${card.preset}`;
  return (
    <section className="prov-card" aria-labelledby={id}>
      <div className="prov-head">
        <ProviderMark provider={card.provider} />
        <span className="prov-title">
          <b id={id}>{card.preset}</b>
          <span className="faint">
            {[
              NAMES[card.provider] ?? card.provider,
              card.version,
              card.default ? "default" : null,
              card.own_account ? "own account" : null,
            ]
              .filter(Boolean)
              .join(" · ")}
          </span>
        </span>
        {s.text === "Sign in" ? (
          <button
            type="button"
            className="button"
            disabled={busy}
            onClick={() => void run(() => onSignIn(card.preset))}
          >
            Sign in
          </button>
        ) : (
          <span className={`prov-state ${s.tone}`}>{s.text}</span>
        )}
        <label className="prov-toggle">
          <input
            type="checkbox"
            checked={card.enabled}
            disabled={busy}
            onChange={(e) =>
              void run(() => onSave(card.preset, { enabled: e.target.checked }))
            }
          />
          <span>Enabled</span>
        </label>
      </div>
      {s.next && <p className="muted small">{s.next}</p>}
      <details className="prov-more">
        <summary>Details</summary>
        <form
          className="prov-form"
          onSubmit={(e) => {
            e.preventDefault();
            void run(() =>
              onSave(card.preset, {
                program: program.trim(),
                args: words(args),
                model: model.trim(),
                models: words(models),
              }),
            );
          }}
        >
          <label>
            <span>CLI path</span>
            <input
              className="mono"
              value={program}
              onChange={(e) => setProgram(e.target.value)}
              spellCheck={false}
            />
          </label>
          <label>
            <span>Extra arguments</span>
            <input
              className="mono"
              value={args}
              onChange={(e) => setArgs(e.target.value)}
              spellCheck={false}
            />
          </label>
          <label>
            <span>Default model</span>
            <input
              value={model}
              placeholder="the CLI's default"
              onChange={(e) => setModel(e.target.value)}
              spellCheck={false}
            />
          </label>
          <label>
            <span>Custom model ids</span>
            <input
              value={models}
              placeholder="comma separated"
              onChange={(e) => setModels(e.target.value)}
              spellCheck={false}
            />
          </label>
          <div>
            <button type="submit" className="button" disabled={busy}>
              Save
            </button>
          </div>
        </form>
        <div
          className="prov-env"
          role="group"
          aria-label={`Environment of ${card.preset}`}
        >
          <span className="set-t">Environment</span>
          {card.env.length === 0 && (
            <span className="faint small">No variables set.</span>
          )}
          {card.env.map((name) => (
            <div key={name} className="prov-var">
              <span className="mono">{name}</span>
              <span className="faint small">value hidden</span>
              <button
                type="button"
                className="icon-btn"
                aria-label={`Remove ${name}`}
                disabled={busy}
                onClick={() =>
                  void run(() => onSave(card.preset, { env_remove: [name] }))
                }
              >
                <Icon name="x" />
              </button>
            </div>
          ))}
          <form
            className="prov-var"
            onSubmit={(e) => {
              e.preventDefault();
              const name = envName.trim();
              if (!name) return;
              void run(() =>
                onSave(card.preset, { env_set: { [name]: envValue } }),
              ).then((failed) => {
                if (!failed) {
                  setEnvName("");
                  setEnvValue("");
                }
              });
            }}
          >
            <input
              className="mono"
              aria-label="Variable name"
              placeholder="NAME"
              value={envName}
              onChange={(e) => setEnvName(e.target.value.toUpperCase())}
              spellCheck={false}
            />
            <input
              type="password"
              aria-label="Value"
              placeholder="value"
              autoComplete="off"
              value={envValue}
              onChange={(e) => setEnvValue(e.target.value)}
            />
            <button
              type="submit"
              className="button"
              disabled={busy || !envName.trim()}
            >
              Set
            </button>
          </form>
        </div>
      </details>
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}

function AddAccount({
  provider,
  from,
  onAdd,
}: {
  provider: string;
  from: string;
  onAdd(from: string, name: string): Promise<string | null>;
}) {
  const [name, setName] = useState("");
  const [error, setError] = useState<string | null>(null);
  const label = NAMES[provider] ?? provider;
  return (
    <form
      className="prov-add"
      onSubmit={(e) => {
        e.preventDefault();
        const account = name.trim();
        if (!account) return;
        void onAdd(from, account).then((failed) => {
          setError(failed);
          if (!failed) setName("");
        });
      }}
    >
      <span>Add another {label} account</span>
      <input
        aria-label={`New ${label} account name`}
        placeholder="e.g. work"
        value={name}
        onChange={(e) => setName(e.target.value.toLowerCase())}
        spellCheck={false}
      />
      <button type="submit" className="button" disabled={!name.trim()}>
        Add
      </button>
      {error && (
        <p className="remote-error" role="alert">
          {error}
        </p>
      )}
    </form>
  );
}
