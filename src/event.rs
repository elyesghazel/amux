use crate::proto::ServerMsg;

pub enum AppEvent {
    Input(crossterm::event::Event),
    Server(ServerMsg),
    ServerReconnecting,
    ServerReconnected { same_daemon: bool },
    ServerDisconnected,
}
