//! In-process server for panes, workspaces and agent requests.

mod agents;
pub mod session;
mod state;

pub use state::{RingEvent, Server, ServerEffect, Workspace, WsState};
