//! The rules of one bridge connection, as the shell keeps them. Nothing is taken before `hello`,
//! stream ids only grow, and a server that breaks a rule is cut off. An unknown operation refuses
//! only its own stream.

use super::wire::{BridgeRequest, ClientFrame, PROTOCOL_VERSION, ServerFrame, parse_request};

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
pub struct Connection {
    greeted: bool,
    last_stream: u32,
    shell_version: String,
    user: String,
}

impl Connection {
    pub fn new(shell_version: &str, user: &str) -> Connection {
        Connection {
            greeted: false,
            last_stream: 0,
            shell_version: shell_version.to_owned(),
            user: user.to_owned(),
        }
    }

    /// `live_streams` is how many of this connection's streams have not ended.
    pub fn step(&mut self, frame: ClientFrame, live_streams: usize) -> Step {
        match (self.greeted, frame) {
            (false, ClientFrame::Hello { v }) if v == PROTOCOL_VERSION => {
                self.greeted = true;
                Step::Reply(ServerFrame::Hello {
                    v,
                    shell: self.shell_version.clone(),
                    user: self.user.clone(),
                })
            }
            (false, _) | (true, ClientFrame::Hello { .. }) => Step::Close,
            (true, ClientFrame::Open { s, request }) => {
                if s <= self.last_stream {
                    return Step::Close;
                }
                self.last_stream = s;
                match parse_request(request) {
                    None => Step::Reply(ServerFrame::Refused {
                        s,
                        reason: "unknown_request".to_owned(),
                    }),
                    Some(_) if live_streams >= MAX_LIVE_STREAMS => {
                        Step::Reply(ServerFrame::Refused {
                            s,
                            reason: "busy".to_owned(),
                        })
                    }
                    Some(request) => Step::Start { s, request },
                }
            }
            (true, ClientFrame::Stdin { s, data }) => Step::Stdin { s, data },
            (true, ClientFrame::StdinClose { s }) => Step::CloseStdin { s },
            (true, ClientFrame::Kill { s }) => Step::Kill { s },
        }
    }
}
