//! The rules of one bridge connection, as the shell keeps them.

use super::wire::{BridgeRequest, ClientFrame, ServerFrame};

/// Live streams one connection may have. The ninth `open` is refused `busy`.
pub const MAX_LIVE_STREAMS: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Reply(ServerFrame),
    Start {
        s: u32,
        request: BridgeRequest,
    },
    Stdin {
        s: u32,
        data: String,
    },
    CloseStdin {
        s: u32,
    },
    Kill {
        s: u32,
    },
    /// The server broke a rule; the shell closes the connection.
    Close,
}

#[derive(Debug)]
pub struct Connection {}

impl Connection {
    pub fn new(_shell_version: &str, _user: &str) -> Connection {
        todo!()
    }

    /// `live_streams` is how many of this connection's streams have not ended.
    pub fn step(&mut self, _frame: ClientFrame, _live_streams: usize) -> Step {
        todo!()
    }
}
