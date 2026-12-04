// The model and effort chip (#77) in the home and agent composers: the
// provider's models, a field for any other model id, and its effort levels.
import { useEffect, useRef, useState } from "react";
import { Icon } from "./icons";
import { type ModelChoice, choiceLabel, effortOptions, modelOptions, validModel } from "./model-choice";

export interface ModelPickerProps {
  provider: string;
  choice: ModelChoice;
  disabled?: boolean;
  /** Open the list below the chip (a composer at the top of the page). */
  below?: boolean;
  /** Apply the pick; resolves to an error to show, or null. */
  onPick(choice: ModelChoice): Promise<string | null>;
}

export function ModelPicker({ provider, choice, disabled, below, onPick }: ModelPickerProps) {
  const [open, setOpen] = useState(false);
  const [typed, setTyped] = useState("");
  const [error, setError] = useState<string | null>(null);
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

  async function pick(next: ModelChoice, close: boolean) {
    if (close) setOpen(false);
    if (next.model === choice.model && next.effort === choice.effort) return;
    setError(await onPick(next));
  }

  const models = modelOptions(provider);
  const efforts = effortOptions(provider);
  const custom = choice.model !== null && !models.some((m) => m.id === choice.model);
  return (
    <span className="mode-pick" ref={box}>
      <button
        type="button"
        className="chip"
        data-k="model"
        aria-haspopup="listbox"
        aria-expanded={open}
        disabled={disabled}
        title={`Model and reasoning effort: ${choiceLabel(choice)}${disabled ? ", not while the agent is stopped" : ""}`}
        onClick={() => setOpen(!open)}
      >
        <Icon name="sliders" />
        <span>{choiceLabel(choice)}</span>
        <Icon name="chevDown" className="cv" />
      </button>
      {open && (
        <div className={`pop mode-pop model-pop${below ? "" : " up"}`} role="listbox" aria-label="Model">
          <div className="pop-h">Model</div>
          <button
            type="button"
            role="option"
            aria-selected={choice.model === null}
            className="pop-o"
            onClick={() => void pick({ ...choice, model: null }, true)}
          >
            Default
            <span className="r faint">the preset's</span>
            {choice.model === null && <Icon name="check" className="ok" />}
          </button>
          {[...models, ...(custom ? [{ id: choice.model!, label: choice.model!, note: "custom" }] : [])].map((m) => (
            <button
              key={m.id}
              type="button"
              role="option"
              aria-selected={m.id === choice.model}
              className="pop-o"
              onClick={() => void pick({ ...choice, model: m.id }, true)}
            >
              {m.label}
              <span className="r faint">{m.note}</span>
              {m.id === choice.model && <Icon name="check" className="ok" />}
            </button>
          ))}
          <form
            className="pop-in"
            onSubmit={(e) => {
              e.preventDefault();
              const id = typed.trim();
              if (!id) return;
              if (!validModel(id)) {
                setError("Model ids use letters, digits and . _ - [ ] only, not starting with -");
                return;
              }
              setTyped("");
              void pick({ ...choice, model: id }, true);
            }}
          >
            <Icon name="pencil" />
            <input
              value={typed}
              onChange={(e) => setTyped(e.target.value)}
              placeholder="Other model id"
              aria-label="Other model id"
              maxLength={100}
            />
          </form>
          {efforts.length > 0 && (
            <>
              <div className="pop-sep" />
              <div className="pop-h">Reasoning effort</div>
              <div className="effort-row" role="group" aria-label="Reasoning effort">
                {[null, ...efforts].map((e) => (
                  <button
                    key={e ?? "default"}
                    type="button"
                    className="effort-o"
                    aria-pressed={e === choice.effort}
                    onClick={() => void pick({ ...choice, effort: e }, false)}
                  >
                    {e ?? "default"}
                  </button>
                ))}
              </div>
            </>
          )}
        </div>
      )}
      {error && (
        <span className="mode-err" role="alert">
          {error}
        </span>
      )}
    </span>
  );
}
