use std::sync::mpsc::Sender;

use crate::ipc::Request;
use crate::layout::PaneId;

pub enum AppEvent {
    Input(crossterm::event::Event),
    Output(PaneId, Vec<u8>),
    Exited(PaneId),
    /// A control-socket request and where to send the JSON reply.
    Request(Request, Sender<serde_json::Value>),
}
