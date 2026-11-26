use crate::ipc::NotifyMsg;
use crate::layout::PaneId;

pub enum AppEvent {
    Input(crossterm::event::Event),
    Output(PaneId, Vec<u8>),
    Exited(PaneId),
    Notify(NotifyMsg),
}
