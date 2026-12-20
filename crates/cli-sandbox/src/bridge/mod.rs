//! The assistant bridge between the GCS server and the desktop shell: the pipe wire, the rules of
//! one connection, and the only argv, env and files a bridged CLI may get. The shell serves and
//! checks with it; the server builds its frames with it. The wire is the old shell's, byte for
//! byte, and `vectors/assistant_bridge_vectors.json` holds both sides to it.

mod connection;
mod plan;
mod vectors;
mod wire;

pub use connection::{Connection, MAX_LIVE_STREAMS, Step};
pub use plan::{Allowed, FixedCommand, MCP_PATH, MCP_TOKEN_ENV, Plan, RunFile, fixed_args, plan};
pub use vectors::test_vectors;
pub use wire::{
    BridgeRequest, CHUNK_BYTES, Cli, ClientFrame, MAX_FRAME_BYTES, McpRequest, PROTOCOL_VERSION,
    ServerFrame, WireError, decode_client_frame, decode_server_frame, encode_client_frame,
    encode_server_frame, parse_request, read_frame,
};
