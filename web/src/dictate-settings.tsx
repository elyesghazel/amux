// Settings, Dictation (#63, screen 41): where speech becomes text, the model,
// the language, the hotkey and whether the text is sent by itself. Kept per
// browser. The engine itself is only ever set in the server's config.toml.

import { visible } from "./agent";
import { usePrefsDictation, useDictationStatus } from "./dictate";
import { DictationInstall } from "./dictate-install";
import { LANGUAGES, type ModelSize, dictationPrefs, pickModel } from "./dictation";
import type { ReplyResult, Request } from "./protocol";

const sizes: Record<ModelSize, string> = {
  tiny: "tiny, 78 MB, fastest",
  base: "base, 148 MB, faster",
  small: "small, 488 MB, fast",
  medium: "medium, 1.5 GB, slow",
  "large-v3": "large-v3, 3.1 GB, slowest",
};

export function DictationSettings({
  env,
  live,
  request,
}: {
  env: string;
  live: boolean;
  request(req: Request): Promise<ReplyResult>;
}) {
  const prefs = usePrefsDictation();
  const status = useDictationStatus(live);
  const whisper = !status || status.engine === "Whisper";
  const model = status ? pickModel(status, prefs.model) : prefs.model;

  return (
    <div className="dict-set">
      {status === null ? (
        <p className="muted small">This device may not dictate: it needs full access to {env}.</p>
      ) : (
        <>
          <div className="set-opts" role="radiogroup" aria-label="Engine">
            <div className={`set-opt${status?.available ? " is-on" : ""}`} role="radio" aria-checked={!!status?.available}>
              <span className="radio" aria-hidden="true" />
              <div>
                <b>On the perch server</b>
                <span>
                  Audio goes to your perch server ({env}) and is transcribed there by{" "}
                  {whisper ? "Whisper" : visible(status!.engine)}. If perch runs on this computer, it never leaves it.
                </span>
                {status && whisper && (
                  <label className="set-sub">
                    Model size
                    <select value={model} onChange={(e) => dictationPrefs.set({ model: e.target.value as ModelSize })}>
                      {status.models.map((m) => (
                        <option key={m.id} value={m.id} disabled={!m.installed}>
                          {sizes[m.id]}
                          {m.installed ? "" : " (not on the server)"}
                        </option>
                      ))}
                    </select>
                  </label>
                )}
                {status?.reason && <span className="error">{visible(status.reason)}</span>}
              </div>
            </div>
            <div className="set-opt is-off" role="radio" aria-checked="false" aria-disabled="true">
              <span className="radio" aria-hidden="true" />
              <div>
                <b>On this device</b>
                <span>Whisper inside the browser or desktop app is not available yet.</span>
              </div>
            </div>
            <div className="set-opt is-off" role="radio" aria-checked="false" aria-disabled="true">
              <span className="radio" aria-hidden="true" />
              <div>
                <b>A cloud engine you choose</b>
                <span>Not available yet.</span>
              </div>
            </div>
          </div>
          <h4>Engine and models on {env}</h4>
          <DictationInstall request={request} live={live} manage />
          <h4>Language</h4>
          <div className="setting">
            <span>
              Spoken language<span className="faint set-help">auto detects per recording</span>
            </span>
            <div className="segmented" role="group" aria-label="Spoken language">
              {LANGUAGES.map((l) => (
                <button
                  key={l}
                  type="button"
                  className={`button${prefs.language === l ? " primary" : ""}`}
                  aria-pressed={prefs.language === l}
                  onClick={() => dictationPrefs.set({ language: l })}
                >
                  {l === "auto" ? "Auto" : l}
                </button>
              ))}
            </div>
          </div>
          <h4>Hotkey</h4>
          <div className="setting">
            <span>
              Dictate<span className="faint set-help">in a message box: hold to talk, tap to toggle</span>
            </span>
            <span className="set-keys">
              <kbd>Ctrl</kbd>
              <kbd>Space</kbd>
            </span>
          </div>
          <label className="setting set-sw">
            <span>
              Send after dictation
              <span className="faint set-help">off: the text lands in the box for you to edit</span>
            </span>
            <input
              type="checkbox"
              role="switch"
              className="a-switch"
              checked={prefs.send}
              onChange={(e) => dictationPrefs.set({ send: e.target.checked })}
            />
          </label>
          <p className="muted small">
            perch sends audio only to your perch server, and deletes the recording after transcription.
            {!whisper && " What the engine set in its config.toml does with it is up to that engine."}
          </p>
        </>
      )}
    </div>
  );
}
