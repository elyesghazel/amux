use crate::proto::ServerMsg;

pub enum AppEvent {
    Input(crossterm::event::Event),
    Server(ServerMsg),
    ServerDisconnected,
}
