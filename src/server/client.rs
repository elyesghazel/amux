//! Per-connection delivery state, owned by the daemon actor.

use std::collections::{HashMap, VecDeque};
use std::net::Shutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use tungstenite::Message;

use crate::layout::PaneId;
use crate::proto::{Resume, ServerMsg};
use crate::transport::{self, Stream};

const QUEUE_BYTES: usize = 2 * 1024 * 1024;
const QUEUE_FRAMES: usize = 512;
const QUEUE_AGE: Duration = Duration::from_secs(1);
pub(super) const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Packet {
    pub frame: Message,
    /// Frames written right after `frame`: they can't expire or be refused.
    pub rest: Vec<Message>,
    pub reply: Option<u64>,
}

impl Packet {
    fn frame(frame: Message, reply: Option<u64>) -> Self {
        Self {
            frame,
            rest: Vec::new(),
            reply,
        }
    }

    pub fn group(first: Message, rest: Vec<Message>) -> Self {
        Self {
            frame: first,
            rest,
            reply: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Stream(PaneId),
    /// A batch of agent events. Never evicted: at most one per pane is
    /// queued, and the next batch is read from the agent's log when it left.
    Agent(PaneId),
    State,
    /// The schedule list (#26): a newer one replaces a queued one, like state.
    Schedules,
    Watchers,
    Notice,
    Required,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Live,
    Pending(Option<Resume>),
}

struct Queued {
    frame: Message,
    kind: FrameKind,
    at: Instant,
    reply: Option<u64>,
}

pub(super) struct Client {
    socket: Stream,
    /// The paired device this TCP connection authenticated as.
    device: Option<String>,
    writer: SyncSender<Packet>,
    ready: Arc<AtomicBool>,
    sent_at: Option<Instant>,
    queue: VecDeque<Queued>,
    queued_bytes: usize,
    subscriptions: HashMap<PaneId, Delivery>,
    agents: HashMap<PaneId, AgentSub>,
    /// The peer runs inside a pane (a process a pane started, or one of its
    /// descendants): it may not answer, start, configure, purge or search agents.
    in_pane: bool,
    /// Agent subscriptions in the current window that replay history.
    replays: (Instant, u32),
}

/// Agent subscriptions that replay history (no cursor, or one older than
/// memory, which reads the store) a connection may make per window. Each can
/// mean reading up to the whole stored history again.
pub const REPLAYS_PER_WINDOW: u32 = 16;
pub const REPLAY_WINDOW: Duration = Duration::from_secs(10);

/// How far a client got in an agent pane's events.
#[derive(Clone, Copy)]
struct AgentSub {
    /// The newest event id queued for the client.
    sent: u64,
    /// The next batch tells the client to start over.
    reset: bool,
}

impl Client {
    pub fn new(
        socket: impl Into<Stream>,
        writer: SyncSender<Packet>,
        ready: Arc<AtomicBool>,
    ) -> Self {
        Self {
            socket: socket.into(),
            device: None,
            writer,
            ready,
            sent_at: None,
            queue: VecDeque::new(),
            queued_bytes: 0,
            subscriptions: HashMap::new(),
            agents: HashMap::new(),
            in_pane: false,
            replays: (Instant::now(), 0),
        }
    }

    /// Count one history replay; false when this connection used up its
    /// replays for the current window.
    pub fn allow_replay(&mut self, now: Instant) -> bool {
        let (start, count) = &mut self.replays;
        if now.duration_since(*start) >= REPLAY_WINDOW {
            (*start, *count) = (now, 0);
        }
        if *count >= REPLAYS_PER_WINDOW {
            return false;
        }
        *count += 1;
        true
    }

    pub fn with_in_pane(mut self, in_pane: bool) -> Self {
        self.in_pane = in_pane;
        self
    }

    pub fn in_pane(&self) -> bool {
        self.in_pane
    }

    /// Deliver agent events after `sent` from now on.
    pub fn agent_subscribe(&mut self, pane: PaneId, sent: u64, reset: bool) {
        self.agent_unsubscribe(pane);
        self.agents.insert(pane, AgentSub { sent, reset });
    }

    /// Start a subscription to `pane` over with a reset, if there is one.
    pub fn agent_reset(&mut self, pane: PaneId) {
        if self.agents.contains_key(&pane) {
            self.agent_subscribe(pane, 0, true);
        }
    }

    pub fn agent_unsubscribe(&mut self, pane: PaneId) {
        self.agents.remove(&pane);
        self.queue.retain(|entry| {
            if entry.kind == FrameKind::Agent(pane) {
                self.queued_bytes -= entry.frame.len();
                false
            } else {
                true
            }
        });
    }

    /// Agent panes this client is behind on, given each pane's newest event:
    /// (pane, last sent id, reset). Skips panes with a batch still queued.
    pub fn agents_behind(&self, newest: impl Fn(PaneId) -> u64) -> Vec<(PaneId, u64, bool)> {
        self.agents
            .iter()
            .filter(|(pane, sub)| {
                (sub.reset || sub.sent < newest(**pane))
                    && !self
                        .queue
                        .iter()
                        .any(|entry| entry.kind == FrameKind::Agent(**pane))
            })
            .map(|(&pane, sub)| (pane, sub.sent, sub.reset))
            .collect()
    }

    /// Queue a batch of agent events ending at `last`. False if it doesn't
    /// fit now; the same events are read again on a later flush.
    pub fn agent_batch(&mut self, pane: PaneId, frame: Message, last: u64) -> bool {
        if !self.fits(&frame) {
            return false;
        }
        let Some(sub) = self.agents.get_mut(&pane) else {
            return false;
        };
        sub.sent = last;
        sub.reset = false;
        self.push(frame, FrameKind::Agent(pane), Instant::now(), None);
        true
    }

    pub fn with_device(mut self, device: Option<String>) -> Self {
        self.device = device;
        self
    }

    pub fn device(&self) -> Option<&str> {
        self.device.as_deref()
    }

    pub fn subscribe(&mut self, pane: PaneId, resume: Option<Resume>) {
        self.unsubscribe(pane);
        self.subscriptions.insert(pane, Delivery::Pending(resume));
    }

    pub fn unsubscribe(&mut self, pane: PaneId) {
        self.subscriptions.remove(&pane);
        self.remove_stream(pane);
    }

    fn remove_stream(&mut self, pane: PaneId) {
        self.queue.retain(|entry| {
            if entry.kind == FrameKind::Stream(pane) {
                self.queued_bytes -= entry.frame.len();
                false
            } else {
                true
            }
        });
    }

    fn stale(&mut self, pane: PaneId) {
        self.subscribe(pane, None);
    }

    pub fn expire(&mut self, now: Instant) {
        while let Some(pane) = self.queue.iter().find_map(|entry| match entry.kind {
            FrameKind::Stream(pane) if now.duration_since(entry.at) >= QUEUE_AGE => Some(pane),
            _ => None,
        }) {
            self.stale(pane);
        }
    }

    pub fn stream(&mut self, pane: PaneId, frame: &Message, at: Instant) {
        if self.subscriptions.get(&pane) != Some(&Delivery::Live) {
            return;
        }
        if !self.fits(frame) {
            self.stale(pane);
            return;
        }
        self.push(frame.clone(), FrameKind::Stream(pane), at, None);
    }

    pub fn control(&mut self, message: &ServerMsg, frame: &Message) {
        let (kind, reply) = match message {
            ServerMsg::State { .. } => (FrameKind::State, None),
            ServerMsg::Schedules { .. } => (FrameKind::Schedules, None),
            ServerMsg::Watchers { .. } => (FrameKind::Watchers, None),
            ServerMsg::Welcome { .. } => (FrameKind::Required, None),
            ServerMsg::Reply { id, .. } => (FrameKind::Required, Some(*id)),
            _ => (FrameKind::Notice, None),
        };
        if matches!(
            kind,
            FrameKind::State | FrameKind::Schedules | FrameKind::Watchers
        ) && let Some(previous) = self.queue.iter().find(|entry| entry.kind == kind)
        {
            // Periodic full states supersede each other. Keep the newest
            // state ahead of lifecycle events and output for announced panes.
            let previous_len = previous.frame.len();
            while self.queued_bytes - previous_len + frame.len() > QUEUE_BYTES && self.make_room() {
            }
            let previous = self
                .queue
                .iter_mut()
                .find(|entry| entry.kind == kind)
                .unwrap();
            self.queued_bytes = self.queued_bytes - previous_len + frame.len();
            previous.frame = frame.clone();
            return;
        }
        while !self.fits(frame) && self.make_room() {}
        if kind != FrameKind::Notice || self.fits(frame) {
            // Even a large state or reply must be delivered. State coalescing
            // and the writer's request credit bound these to one each.
            self.push(frame.clone(), kind, Instant::now(), reply);
            self.dispatch();
        }
    }

    fn make_room(&mut self) -> bool {
        if let Some(pane) = self.queue.iter().find_map(|entry| match entry.kind {
            FrameKind::Stream(pane) => Some(pane),
            _ => None,
        }) {
            self.stale(pane);
            true
        } else if let Some(index) = self
            .queue
            .iter()
            .position(|entry| entry.kind == FrameKind::Notice)
        {
            self.queued_bytes -= self.queue.remove(index).unwrap().frame.len();
            true
        } else {
            false
        }
    }

    fn fits(&self, frame: &Message) -> bool {
        self.queued_bytes + frame.len() <= QUEUE_BYTES && self.queue.len() < QUEUE_FRAMES
    }

    fn push(&mut self, frame: Message, kind: FrameKind, at: Instant, reply: Option<u64>) {
        self.queued_bytes += frame.len();
        self.queue.push_back(Queued {
            frame,
            kind,
            at,
            reply,
        });
    }

    pub fn dispatch(&mut self) {
        if self.ready.load(Ordering::Acquire)
            && let Some(entry) = self.queue.pop_front()
        {
            self.queued_bytes -= entry.frame.len();
            self.deliver(Packet::frame(entry.frame, entry.reply));
        }
    }

    fn deliver(&mut self, packet: Packet) {
        self.sent_at = Some(Instant::now());
        self.ready.store(false, Ordering::Release);
        let _ = self.writer.try_send(packet);
    }

    pub fn timed_out(&self, now: Instant) -> bool {
        // A socket write timeout can start over after a partial write. Bound
        // the time the writer can hold a single packet as well.
        !self.ready.load(Ordering::Acquire)
            && self
                .sent_at
                .is_some_and(|sent| now.duration_since(sent) >= CLIENT_TIMEOUT)
    }

    pub fn can_recover(&self) -> bool {
        // A recovery can go ahead of live output for other panes. The writer
        // must have drained its previous packet and all queued control frames
        // (including the state that first announced the pane).
        self.ready.load(Ordering::Acquire)
            && self
                .queue
                .iter()
                .all(|entry| matches!(entry.kind, FrameKind::Stream(_) | FrameKind::Agent(_)))
    }

    pub fn pending(&self, pane: PaneId) -> Option<Option<Resume>> {
        match self.subscriptions.get(&pane) {
            Some(Delivery::Pending(resume)) => Some(*resume),
            _ => None,
        }
    }

    /// The bytes a resuming client missed, then the pane's size.
    pub fn replay(&mut self, pane: PaneId, bytes: Vec<u8>, offset: u64, size: &ServerMsg) {
        self.subscriptions.insert(pane, Delivery::Live);
        let size = transport::encode_server(size).unwrap();
        let packet = if bytes.is_empty() {
            Packet::frame(size, None)
        } else {
            let output = ServerMsg::Output {
                pane,
                offset,
                bytes,
            };
            Packet::group(transport::encode_server(&output).unwrap(), vec![size])
        };
        self.deliver(packet);
    }

    pub fn snapshot(
        &mut self,
        pane: PaneId,
        begin: &ServerMsg,
        body: &ServerMsg,
        size: &ServerMsg,
    ) {
        let begin = transport::encode_server(begin).unwrap();
        let rest = [body, size]
            .map(|message| transport::encode_server(message).unwrap())
            .into();
        self.subscriptions.insert(pane, Delivery::Live);
        self.deliver(Packet::group(begin, rest));
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn history_replays_are_limited_per_window() {
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (writer, _packets) = std::sync::mpsc::sync_channel(1);
        let mut client = Client::new(socket, writer, Arc::new(AtomicBool::new(true)));
        let start = Instant::now();
        for _ in 0..REPLAYS_PER_WINDOW {
            assert!(client.allow_replay(start));
        }
        assert!(!client.allow_replay(start + Duration::from_secs(9)));
        assert!(client.allow_replay(start + REPLAY_WINDOW), "a new window");
    }

    #[test]
    fn stalled_writer_bounds_queued_bytes_and_marks_only_the_overflowing_pane_stale() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let (writer, pending) = mpsc::sync_channel(1);
        let ready = Arc::new(AtomicBool::new(true));
        let mut client = Client::new(socket, writer, Arc::clone(&ready));
        let now = Instant::now();
        let frame = Message::Binary(vec![0; QUEUE_BYTES / 8].into());
        for pane in [1, 2] {
            let size = ServerMsg::Size {
                pane,
                rows: 2,
                cols: 2,
                epoch: 0,
                owner: None,
            };
            client.replay(pane, vec![], 0, &size);
            pending.try_recv().unwrap();
            ready.store(true, Ordering::Release);
        }
        client.stream(2, &frame, now);
        client.dispatch();
        client.stream(2, &frame, now);
        assert_eq!(client.queued_bytes, frame.len());
        // The socket writer never reads the first handoff. Flooding pane 1
        // should drop only its own queued frames after the cap is reached.
        for _ in 0..100 {
            client.stream(1, &frame, now);
            assert!(client.queued_bytes <= QUEUE_BYTES);
        }
        assert_eq!(client.pending(1), Some(None));
        assert_eq!(client.pending(2), None);
        assert_eq!(client.queued_bytes, frame.len());
        assert!(!client.can_recover());
        assert!(client.timed_out(now + CLIENT_TIMEOUT + QUEUE_AGE));

        assert!(pending.try_recv().is_ok());
        ready.store(true, Ordering::Release);
        assert!(client.can_recover());
        assert!(!client.timed_out(now + CLIENT_TIMEOUT + QUEUE_AGE));
        client.expire(now + QUEUE_AGE);
        assert_eq!(client.pending(2), Some(None));
        assert_eq!(client.queued_bytes, 0);
        assert!(client.can_recover());
    }
}
