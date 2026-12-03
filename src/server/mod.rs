//! In-process server for panes, workspaces and agent requests.

mod agents;
pub mod pane;
mod state;

pub use state::{RingEvent, Server, ServerEffect, Workspace, WsState};
