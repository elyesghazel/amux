use crate::proto::ServerMsg;

pub enum AppEvent {
    Input(crossterm::event::Event),
    Server(ServerMsg),
    ServerReconnecting,
    ServerReconnected {
        same_daemon: bool,
    },
    /// The daemon is gone for good; `reason` when it refused a reconnect.
    ServerDisconnected {
        reason: Option<String>,
    },
}
