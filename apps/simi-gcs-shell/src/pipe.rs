//! The bridge pipe. Only the GCS service account and the shell's own account read and write it; no
//! other account and no remote machine does.

use sha1::{Digest, Sha1};

use crate::runner::RunContext;

pub use cli_sandbox::bridge::PIPE_NAME;
/// The GCS Windows service.
pub const SERVICE_NAME: &str = "SimiGCS";
/// `FILE_GENERIC_READ | FILE_GENERIC_WRITE`: what a client needs to open the pipe for read and
/// write, and what the shell's own account needs to make the pipe's next instance.
const READ_WRITE: &str = "0x12019f";

/// The service SID of `name` (`S-1-5-80-...`), computed from the name alone: the SHA-1 of the
/// upper-case name in UTF-16LE, read as five little-endian sub-authorities.
pub fn service_sid(name: &str) -> String {
    let name: Vec<u8> = name
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let digest = Sha1::digest(&name);
    let parts: Vec<String> = digest
        .as_chunks::<4>()
        .0
        .iter()
        .map(|part| u32::from_le_bytes(*part).to_string())
        .collect();
    format!("S-1-5-80-{}", parts.join("-"))
}

/// The pipe's DACL in release builds, for the service whose SID is given. It is protected, so
/// nothing is inherited, and OWNER RIGHTS takes the owner's implicit `WRITE_DAC` away.
pub fn pipe_sddl(service_sid: &str) -> String {
    format!("D:P(A;;{READ_WRITE};;;{service_sid})(A;;{READ_WRITE};;;OW)")
}

/// The pipe's DACL in debug builds: only the shell's own account reads and writes it.
pub fn debug_sddl() -> String {
    format!("D:P(A;;{READ_WRITE};;;OW)")
}

/// What every connection of the pipe is served with.
pub struct BridgeContext {
    pub shell_version: String,
    /// The operator's account name, sent in `hello`.
    pub user: String,
    pub run: RunContext,
}

#[cfg(windows)]
pub use windows::{Listener, create_listener, serve};

#[cfg(windows)]
mod windows {
    use std::collections::HashMap;
    use std::io;
    use std::sync::Arc;
    use std::time::Duration;

    use cli_sandbox::bridge::{
        BridgeRequest, Connection, ServerFrame, Step, decode_client_frame, encode_server_frame,
        read_frame,
    };
    use interprocess::os::windows::named_pipe::pipe_mode::Bytes;
    use interprocess::os::windows::named_pipe::tokio::{DuplexPipeStream, PipeListener};
    use interprocess::os::windows::named_pipe::{PipeListenerOptions, PipeMode};
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::{mpsc, oneshot};
    use widestring::U16CString;

    use super::BridgeContext;
    use crate::account;
    use crate::runner::{Control, StreamIo, run_process_op};

    /// How long the shell waits before it accepts again after a failed accept.
    const ACCEPT_RETRY: Duration = Duration::from_millis(500);

    /// The pipe, made and listening.
    pub struct Listener(PipeListener<Bytes, Bytes>);

    /// Makes the pipe's first instance with `sddl`. Fails when any process already has the name.
    /// Call it inside a tokio runtime.
    pub fn create_listener(name: &str, sddl: &str) -> io::Result<Listener> {
        let sddl = U16CString::from_str(sddl)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SDDL with a NUL"))?;
        let descriptor = SecurityDescriptor::deserialize(&sddl)?;
        PipeListenerOptions::new()
            .path(name)
            .mode(PipeMode::Bytes)
            .accept_remote(false)
            .security_descriptor(Some(descriptor))
            .create_tokio_duplex::<Bytes>()
            .map(Listener)
    }

    /// Accepts connections for as long as the shell runs, each served in its own task.
    pub async fn serve(listener: Listener, context: Arc<BridgeContext>) {
        loop {
            match listener.0.accept().await {
                Ok(stream) => {
                    tokio::spawn(serve_connection(stream, Arc::clone(&context)));
                }
                Err(error) => {
                    eprintln!("the assistant bridge did not accept a connection: {error}");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }

    async fn run_stream(request: BridgeRequest, context: Arc<BridgeContext>, io: StreamIo) {
        let s = io.s;
        let run = &context.run;
        let reply = match request {
            BridgeRequest::Status { cli } => ServerFrame::Result {
                s,
                data: account::status(cli, run).await,
            },
            BridgeRequest::Login { cli } => match account::start_login(cli, run) {
                Ok(()) => ServerFrame::Result {
                    s,
                    data: json!({ "started": true }),
                },
                Err(error) => ServerFrame::Refused {
                    s,
                    reason: error.reason().to_owned(),
                },
            },
            BridgeRequest::Logout { cli } => match account::logout(cli, run).await {
                Ok(()) => ServerFrame::Result {
                    s,
                    data: json!({ "logged_out": true }),
                },
                Err(error) => ServerFrame::Refused {
                    s,
                    reason: error.reason().to_owned(),
                },
            },
            process => return run_process_op(process, run, io).await,
        };
        let _ = io.frames.send(reply).await;
    }

    /// One connection. When it ends, every control channel closes, which kills its processes.
    async fn serve_connection(stream: DuplexPipeStream<Bytes>, context: Arc<BridgeContext>) {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (frames, mut outgoing) = mpsc::channel::<ServerFrame>(64);
        let (done, mut finished) = oneshot::channel::<()>();
        let write = async move {
            loop {
                tokio::select! {
                    frame = outgoing.recv() => {
                        let Some(frame) = frame else { break };
                        let Ok(bytes) = encode_server_frame(&frame) else { break };
                        if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                            break;
                        }
                    }
                    _ = &mut finished => break,
                }
            }
        };
        let read = async move {
            let mut connection = Connection::new(&context.shell_version, &context.user);
            let mut streams: HashMap<u32, mpsc::UnboundedSender<Control>> = HashMap::new();
            loop {
                let frame = match read_frame(&mut reader).await {
                    Ok(Some(body)) => match decode_client_frame(&body) {
                        Ok(frame) => frame,
                        Err(error) => {
                            eprintln!("the assistant bridge closes a connection: {error}");
                            break;
                        }
                    },
                    Ok(None) => break,
                    Err(error) => {
                        eprintln!("the assistant bridge closes a connection: {error}");
                        break;
                    }
                };
                streams.retain(|_, control| !control.is_closed());
                let (s, control) = match connection.step(frame, streams.len()) {
                    Step::Reply(frame) => {
                        if frames.send(frame).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Step::Start { s, request } => {
                        let (control, receiver) = mpsc::unbounded_channel();
                        streams.insert(s, control);
                        let io = StreamIo {
                            s,
                            frames: frames.clone(),
                            control: receiver,
                        };
                        tokio::spawn(run_stream(request, Arc::clone(&context), io));
                        continue;
                    }
                    Step::Stdin { s, data } => (s, Control::Stdin(data)),
                    Step::CloseStdin { s } => (s, Control::CloseStdin),
                    Step::Kill { s } => (s, Control::Kill),
                    Step::Close => break,
                };
                // Input or a kill for a stream that already ended is dropped.
                if let Some(sender) = streams.get(&s) {
                    let _ = sender.send(control);
                }
            }
            drop(streams);
            let _ = done.send(());
        };
        tokio::join!(read, write);
    }
}
