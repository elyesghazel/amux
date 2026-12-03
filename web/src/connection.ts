// The WebSocket to the daemon on this page's own origin. The browser sends
// the HttpOnly pairing cookie with the upgrade; no script ever sees the token.

import {
  type ClientMsg,
  type Frame,
  type ServerMsg,
  PROTOCOL_VERSION,
  decodeFrame,
} from "./protocol";

export type Status =
  | { kind: "connecting" }
  | { kind: "live" }
  /** Never attached in this page: no cookie, a revoked one, or no daemon. */
  | { kind: "unpaired"; reason: string }
  /** Was attached and lost the link; retrying. */
  | { kind: "offline"; reason: string }
  | { kind: "failed"; reason: string };

export interface Handlers {
  status(status: Status): void;
  message(message: ServerMsg): void;
  frame(frame: Frame): void;
}

/** Close code the daemon uses when the hello carried no valid token. */
const UNAUTHORIZED = 4401;

export class Connection {
  private socket: WebSocket | null = null;
  private welcomed = false;
  private everLive = false;
  private retry = 0;
  private timer: number | undefined;
  private closed = false;

  constructor(
    private name: string,
    private handlers: Handlers,
  ) {}

  open() {
    this.closed = false;
    window.clearTimeout(this.timer);
    this.handlers.status({ kind: "connecting" });
    const scheme = location.protocol === "https:" ? "wss" : "ws";
    const socket = new WebSocket(`${scheme}://${location.host}/`);
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    this.welcomed = false;
    let refused: string | null = null;

    socket.onopen = () => {
      this.send({ t: "hello", proto: PROTOCOL_VERSION, kind: "web", name: this.name });
    };
    socket.onmessage = (event) => {
      if (typeof event.data !== "string") {
        const frame = decodeFrame(event.data as ArrayBuffer);
        if (frame) this.handlers.frame(frame);
        return;
      }
      let message: ServerMsg;
      try {
        message = JSON.parse(event.data) as ServerMsg;
      } catch {
        return;
      }
      if (message.t === "welcome") {
        if (message.proto !== PROTOCOL_VERSION) {
          refused = `daemon protocol ${message.proto}, web client ${PROTOCOL_VERSION}`;
        }
        this.welcomed = true;
        this.everLive = true;
        this.retry = 0;
        this.handlers.status({ kind: "live" });
      } else if (message.t === "error" && !this.welcomed) {
        refused = message.message;
      }
      this.handlers.message(message);
    };
    socket.onclose = (event) => {
      if (this.socket !== socket) return;
      this.socket = null;
      if (this.closed) return;
      if (event.code === UNAUTHORIZED || refused?.startsWith("401")) {
        this.handlers.status({ kind: "unpaired", reason: "This device is not paired." });
        return;
      }
      if (refused) {
        this.handlers.status({ kind: "failed", reason: refused });
        return;
      }
      if (!this.everLive) {
        // A rejected upgrade (revoked cookie, wrong host) and an unreachable
        // daemon look the same to a page: offer pairing and a retry.
        this.handlers.status({
          kind: "unpaired",
          reason: "This device is not paired, or the daemon is not reachable.",
        });
        return;
      }
      const delay = Math.min(5000, 250 * 2 ** this.retry++);
      this.handlers.status({ kind: "offline", reason: "Connection lost, reconnecting..." });
      this.timer = window.setTimeout(() => this.open(), delay);
    };
  }

  close() {
    this.closed = true;
    window.clearTimeout(this.timer);
    this.socket?.close();
    this.socket = null;
  }

  get live(): boolean {
    return this.welcomed && this.socket?.readyState === WebSocket.OPEN;
  }

  send(message: ClientMsg) {
    if (this.socket?.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify(message));
  }

  sendBinary(frame: ArrayBuffer) {
    if (this.live) this.socket!.send(frame);
  }
}
