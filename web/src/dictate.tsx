// Dictation (#63, screens 25-27): the mic button of a composer, the recording
// and transcribing states that take over its text box, and Ctrl+Space (hold to
// talk, tap to toggle; Esc cancels). On touch: press and hold, slide away to
// cancel.

import {
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  createContext,
  useContext,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { visible } from "./agent";
import {
  SAMPLE_RATE,
  type Status,
  clock,
  dictationPrefs,
  dictationServer,
  encodeWav,
  fetchStatus,
  pickModel,
  transcribe,
} from "./dictation";
import { Icon } from "./icons";

/** The environment's name, for naming where the engine runs. */
export const DictationEnv = createContext("the server");
/** False where composers stay mounted but are not on screen. */
export const DictationShown = createContext(true);
/** Opens the install of the engine and a model (#72). */
export const DictationOffer = createContext<(() => void) | null>(null);

const BARS = 48;
/** A press this long is "hold to talk": letting go stops the recording. */
const HOLD_MS = 450;
/** How far a finger slides from the mic to cancel. */
const SLIDE_PX = 70;

export function usePrefsDictation() {
  return useSyncExternalStore(dictationPrefs.subscribe, dictationPrefs.get);
}

/** What the server can do; `undefined` while asking, null when this device may
 * not dictate. Asked again whenever `fresh` changes. */
export function useDictationStatus(live: boolean, fresh = 0): Status | null | undefined {
  const [status, setStatus] = useState<Status | null | undefined>(undefined);
  const server = useSyncExternalStore(dictationServer.subscribe, dictationServer.version);
  useEffect(() => {
    if (!live) return;
    let on = true;
    void fetchStatus().then((s) => on && setStatus(s));
    return () => {
      on = false;
    };
  }, [live, fresh, server]);
  return status;
}

type Phase =
  | { kind: "idle" }
  | { kind: "starting" }
  | { kind: "recording"; seconds: number; levels: number[]; cancelling: boolean }
  | { kind: "transcribing"; seconds: number; engine: string };

interface Recording {
  stop(): void;
  cancel(): void;
}

// One recording in the page at a time: the newest one wins.
let owner: (() => void) | null = null;

export interface Dictation {
  /** Offered at all: this device may dictate. */
  offered: boolean;
  /** Why the server can't, if it can't. */
  unavailable: string | null;
  /** It can't, but what is missing can be installed from here. */
  installable: boolean;
  phase: Phase;
  /** The recording or transcription takes the text box. */
  active: boolean;
  error: string | null;
  start(): void;
  stop(): void;
  cancel(): void;
  slide(cancelling: boolean): void;
}

export function useDictation(live: boolean, onText: (text: string) => void): Dictation {
  const status = useDictationStatus(live);
  const env = useContext(DictationEnv);
  const shown = useContext(DictationShown);
  const [phase, setPhase] = useState<Phase>({ kind: "idle" });
  const [error, setError] = useState<string | null>(null);
  const recording = useRef<Recording | null>(null);
  const latest = useRef({ onText, status, env });
  latest.current = { onText, status, env };

  function cancel() {
    recording.current?.cancel();
    recording.current = null;
    setPhase({ kind: "idle" });
  }

  // Installed meanwhile: the old complaint is over.
  useEffect(() => {
    if (status?.available) setError(null);
  }, [status?.available]);

  // Leaving the composer throws the audio away, also when it only gets hidden:
  // the microphone is never open, and nothing is sent, out of sight.
  useEffect(() => () => recording.current?.cancel(), []);
  useEffect(() => {
    if (!shown && recording.current) cancel();
  }, [shown]);

  function start() {
    const { status } = latest.current;
    if (!shown || !status || recording.current) return;
    if (!status.available) {
      setError(status.reason ?? "dictation isn't available on this server");
      // Someone may have installed it since: the next press knows.
      dictationServer.changed();
      return;
    }
    if (!navigator.mediaDevices?.getUserMedia || typeof MediaRecorder === "undefined") {
      setError("this page can't use the microphone: open perch over https or on localhost");
      return;
    }
    owner?.();
    owner = cancel;
    setError(null);
    setPhase({ kind: "starting" });
    recording.current = record(status.maxSeconds, {
      level: (seconds, levels) =>
        setPhase((p) => ({ kind: "recording", seconds, levels, cancelling: p.kind === "recording" && p.cancelling })),
      transcribing: async (wav, seconds, signal) => {
        const { status, env } = latest.current;
        const prefs = dictationPrefs.get();
        const model = pickModel(status!, prefs.model);
        const engine = status!.engine === "Whisper" ? `Whisper ${model}` : visible(status!.engine);
        setPhase({ kind: "transcribing", seconds, engine: `${engine} on ${env}` });
        const result = await transcribe(wav, model, prefs.language, signal);
        if (signal.aborted) return;
        recording.current = null;
        setPhase({ kind: "idle" });
        if ("Err" in result) setError(result.Err);
        else if (!result.Ok.trim()) setError("nothing was heard in that recording");
        // The engine's text is shown like any other text from outside.
        else latest.current.onText(visible(result.Ok.trim()));
      },
      failed: (why) => {
        recording.current = null;
        setPhase({ kind: "idle" });
        setError(why);
      },
    });
  }

  return {
    offered: !!status,
    unavailable: status && !status.available ? status.reason : null,
    installable: !!status && !status.available && status.installable,
    phase,
    active: phase.kind !== "idle",
    error,
    start,
    stop: () => {
      if (phase.kind === "starting") cancel();
      else recording.current?.stop();
    },
    cancel,
    slide: (cancelling) =>
      setPhase((p) => (p.kind === "recording" && p.cancelling !== cancelling ? { ...p, cancelling } : p)),
  };
}

interface RecordEvents {
  level(seconds: number, levels: number[]): void;
  transcribing(wav: ArrayBuffer, seconds: number, signal: AbortSignal): void;
  failed(why: string): void;
}

/** Record from the microphone until stopped or `maxSeconds`. The audio only
 * ever lives in this closure. */
function record(maxSeconds: number, events: RecordEvents): Recording {
  const abort = new AbortController();
  let recorder: MediaRecorder | null = null;
  let stream: MediaStream | null = null;
  let context: AudioContext | null = null;
  let timer = 0;
  let chunks: Blob[] = [];
  let stopRequested = false;

  function release() {
    window.clearInterval(timer);
    stream?.getTracks().forEach((t) => t.stop());
    stream = null;
    void context?.close().catch(() => {});
    context = null;
  }

  function stop() {
    stopRequested = true;
    if (recorder && recorder.state !== "inactive") recorder.stop();
  }

  async function run() {
    stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    if (abort.signal.aborted) return release();
    context = new AudioContext();
    const analyser = context.createAnalyser();
    analyser.fftSize = 512;
    context.createMediaStreamSource(stream).connect(analyser);
    const samples = new Uint8Array(analyser.fftSize);
    const levels: number[] = new Array(BARS).fill(0);
    const began = performance.now();
    recorder = new MediaRecorder(stream);
    recorder.ondataavailable = (e) => chunks.push(e.data);
    recorder.onstop = () => {
      const type = recorder!.mimeType;
      release();
      if (abort.signal.aborted) return;
      const blob = new Blob(chunks, { type });
      chunks = [];
      void toWav(blob, maxSeconds).then(
        ({ wav, seconds }) => {
          if (!abort.signal.aborted) events.transcribing(wav, seconds, abort.signal);
        },
        () => {
          if (!abort.signal.aborted) events.failed("that recording is too short or can't be read");
        },
      );
    };
    recorder.start(250);
    const tick = () => {
      analyser.getByteTimeDomainData(samples);
      let sum = 0;
      for (const s of samples) sum += ((s - 128) / 128) ** 2;
      levels.shift();
      levels.push(Math.min(1, Math.sqrt(sum / samples.length) * 5));
      const seconds = (performance.now() - began) / 1000;
      events.level(seconds, [...levels]);
      if (seconds >= maxSeconds) stop();
    };
    tick();
    timer = window.setInterval(tick, 90);
    if (stopRequested) stop();
  }

  run().catch((e: unknown) => {
    release();
    if (abort.signal.aborted) return;
    const name = e instanceof DOMException ? e.name : "";
    events.failed(
      name === "NotAllowedError"
        ? "the microphone is blocked: allow it for this page"
        : name === "NotFoundError"
          ? "no microphone found"
          : "the microphone can't be opened",
    );
  });

  return {
    stop,
    cancel() {
      abort.abort();
      chunks = [];
      if (recorder && recorder.state !== "inactive") recorder.stop();
      release();
    },
  };
}

async function toWav(blob: Blob, maxSeconds: number): Promise<{ wav: ArrayBuffer; seconds: number }> {
  const decoder = new AudioContext();
  try {
    const audio = await decoder.decodeAudioData(await blob.arrayBuffer());
    const length = Math.min(Math.floor(audio.duration * SAMPLE_RATE), maxSeconds * SAMPLE_RATE);
    if (length < SAMPLE_RATE / 5) throw new Error("too short");
    const offline = new OfflineAudioContext(1, length, SAMPLE_RATE);
    const source = offline.createBufferSource();
    source.buffer = audio;
    source.connect(offline.destination);
    source.start();
    const mono = await offline.startRendering();
    return { wav: encodeWav(mono.getChannelData(0)), seconds: Math.ceil(length / SAMPLE_RATE) };
  } finally {
    void decoder.close().catch(() => {});
  }
}

/** Ctrl+Space and Esc for the composer that has the keyboard. Returns the key
 * handler for its text box; the rest is watched on the window while it runs. */
export function useDictationKeys(d: Dictation) {
  const ref = useRef(d);
  ref.current = d;
  const pressed = useRef<number | null>(null);

  useEffect(() => {
    if (!d.active) {
      pressed.current = null;
      return;
    }
    const down = (e: KeyboardEvent) => {
      // Keys typed into something else (a terminal, a dialog) stay theirs.
      if (!forDictation(e.target)) return;
      if (e.key === "Escape") {
        // Not also "stop the agent" or "close the dialog".
        e.preventDefault();
        e.stopImmediatePropagation();
        ref.current.cancel();
      } else if (isHotkey(e)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        if (!e.repeat) ref.current.stop();
      }
    };
    const up = (e: KeyboardEvent) => {
      if (pressed.current === null || (e.code !== "Space" && e.key !== "Control")) return;
      const held = performance.now() - pressed.current;
      pressed.current = null;
      if (held >= HOLD_MS) ref.current.stop();
    };
    window.addEventListener("keydown", down, true);
    window.addEventListener("keyup", up, true);
    return () => {
      window.removeEventListener("keydown", down, true);
      window.removeEventListener("keyup", up, true);
    };
  }, [d.active]);

  return (e: ReactKeyboardEvent) => {
    if (!isHotkey(e.nativeEvent) || !ref.current.offered || ref.current.active) return false;
    e.preventDefault();
    if (!e.repeat) {
      pressed.current = performance.now();
      ref.current.start();
    }
    return true;
  };
}

/** A key from a composer, or from nowhere in particular (the text box is gone
 * while recording, and the focus with it). */
function forDictation(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return true;
  return target === document.body || target === document.documentElement || !!target.closest(".composer, .cmp");
}

function isHotkey(e: KeyboardEvent): boolean {
  return e.code === "Space" && e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey;
}

/** Beside the mic's complaint: install what the server is missing. */
export function InstallOffer({ dictation: d }: { dictation: Dictation }) {
  const open = useContext(DictationOffer);
  if (!open || !d.installable) return null;
  return (
    <button type="button" className="button dict-offer" onClick={open}>
      Install...
    </button>
  );
}

export function MicButton({ dictation: d, disabled }: { dictation: Dictation; disabled?: boolean }) {
  const ref = useRef(d);
  ref.current = d;
  // A finger on the mic: pressed at, and where.
  const touch = useRef<{ at: number; x: number; y: number; end(): void } | null>(null);
  useEffect(() => () => touch.current?.end(), []);
  // The click that follows a touch press was handled by the press.
  const pointed = useRef(false);
  if (!d.offered) return null;

  function press(e: ReactPointerEvent) {
    if (e.pointerType !== "touch" || ref.current.active) return;
    e.preventDefault();
    const from = { x: e.clientX, y: e.clientY, at: performance.now() };
    const away = (m: PointerEvent) => from.x - m.clientX > SLIDE_PX || from.y - m.clientY > SLIDE_PX;
    const move = (m: PointerEvent) => ref.current.slide(away(m));
    const up = (m: PointerEvent) => {
      end();
      if (away(m)) ref.current.cancel();
      else if (performance.now() - from.at >= HOLD_MS) ref.current.stop();
      // A short tap leaves it recording.
    };
    const end = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      window.removeEventListener("pointercancel", end);
      touch.current = null;
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    // The browser took the finger (a permission prompt): recording goes on.
    window.addEventListener("pointercancel", end);
    touch.current = { ...from, end };
    pointed.current = true;
    ref.current.start();
  }

  const recording = d.phase.kind === "recording" || d.phase.kind === "starting";
  return (
    <button
      type="button"
      className={`icon-btn mic${recording ? " is-on" : ""}`}
      aria-label={recording ? "Stop recording" : "Dictate"}
      aria-pressed={recording}
      title={d.unavailable ?? "Dictate: hold Ctrl+Space"}
      disabled={disabled || d.phase.kind === "transcribing"}
      onPointerDown={press}
      onContextMenu={(e) => e.preventDefault()}
      onClick={(e) => {
        if (pointed.current && e.detail > 0) {
          pointed.current = false;
          return;
        }
        if (recording) d.stop();
        else d.start();
      }}
    >
      <Icon name="mic" />
    </button>
  );
}

/** What stands in the text box while recording or transcribing. */
export function DictationPanel({ dictation: d }: { dictation: Dictation }) {
  const p = d.phase;
  if (p.kind === "idle") return null;
  const recording = p.kind === "recording";
  return (
    <div className="dict" role="group" aria-label="Dictation">
      <div className="dict-row">
        {p.kind === "transcribing" ? (
          <>
            <span className="spin-ring" aria-hidden="true" />
            <span className="dict-t" role="status">
              Transcribing…
            </span>
            <span className="faint dict-what">
              {p.seconds} s of audio, {p.engine}
            </span>
          </>
        ) : (
          <>
            <span className="rec-dot" aria-hidden="true" />
            <span className="dict-t">{clock(recording ? p.seconds : 0)}</span>
            <span className="wave" aria-hidden="true">
              {(recording ? p.levels : []).map((level, i) => (
                <i key={i} style={{ height: `${Math.round(8 + level * 92)}%` }} />
              ))}
            </span>
            <span className="faint dict-h">
              <kbd>Ctrl</kbd>
              <kbd>Space</kbd> release to stop
            </span>
          </>
        )}
      </div>
      <div className="dict-row">
        <span className={`dict-hint ${recording && p.cancelling ? "error" : "faint"}`} role="status">
          {p.kind === "transcribing"
            ? dictationPrefs.get().send
              ? "The text is sent as soon as it is there."
              : "The text lands in the box. Nothing is sent."
            : p.kind === "starting"
              ? "Waiting for the microphone"
              : p.cancelling
                ? "Let go to cancel"
                : (
                    <>
                      <span className="dict-keys">Hold to talk, or tap Ctrl+Space to toggle. Esc cancels.</span>
                      <span className="dict-touch">Hold the mic and slide away to cancel, or tap to toggle.</span>
                    </>
                  )}
        </span>
        <span className="spacer" />
        <button type="button" className="button quiet" onClick={d.cancel}>
          Cancel
        </button>
        {p.kind !== "transcribing" && (
          <button type="button" className="button primary" disabled={!recording} onClick={d.stop}>
            Stop
          </button>
        )}
      </div>
    </div>
  );
}
