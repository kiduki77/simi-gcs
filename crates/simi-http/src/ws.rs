//! Authenticated WebSockets. A route serving a socket is registered like any
//! other, with `Auth::Session` or `Auth::ServiceToken`. A refused handshake
//! completes and then closes with 4401 (no or ended session) or 4403
//! (foreign origin, role, scope), because a browser's WebSocket API shows
//! the close code but not an HTTP status. Any other refusal, such as the
//! session store being down, closes with 1011 so the screen does not send
//! the user to the login page for it.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt};

use crate::auth::{Actor, Authenticator, BoxFuture};
use crate::error::{ApiError, HttpError};

/// A frame the client has not taken within this time ends the connection.
pub const SEND_DEADLINE: Duration = Duration::from_secs(2);
pub const CLOSE_UNAUTHORIZED: u16 = 4401;
pub const CLOSE_FORBIDDEN: u16 = 4403;
pub const CLOSE_SERVER_ERROR: u16 = 1011;

#[derive(Clone)]
pub(crate) struct SessionWatch(pub(crate) Arc<dyn Authenticator>);

pub(crate) async fn refuse(request: Request, error: ApiError) -> Response {
    let code = match error.status() {
        StatusCode::UNAUTHORIZED => CLOSE_UNAUTHORIZED,
        StatusCode::FORBIDDEN => CLOSE_FORBIDDEN,
        _ => CLOSE_SERVER_ERROR,
    };
    let (mut parts, _) = request.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade.on_upgrade(move |mut socket| async move {
            close(&mut socket, code).await;
        }),
        Err(_) => error.into_response(),
    }
}

/// Extractor for a handler that serves a socket on an authenticated route.
pub struct WsUpgrade {
    upgrade: WebSocketUpgrade,
    actor: Actor,
    ended: BoxFuture<'static, ()>,
}

impl<S: Send + Sync> FromRequestParts<S> for WsUpgrade {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let upgrade = WebSocketUpgrade::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let actor = Actor::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let SessionWatch(watch) =
            parts
                .extensions
                .get::<SessionWatch>()
                .cloned()
                .ok_or_else(|| {
                    ApiError::from(HttpError::Status(StatusCode::INTERNAL_SERVER_ERROR))
                        .into_response()
                })?;
        let ended = watch.session_ended(&actor, &parts.headers);
        Ok(WsUpgrade {
            upgrade,
            actor,
            ended,
        })
    }
}

impl WsUpgrade {
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// A message from the client longer than `max` bytes ends the connection.
    #[must_use]
    pub fn max_message_size(mut self, max: usize) -> Self {
        self.upgrade = self.upgrade.max_message_size(max);
        self
    }

    /// Finishes the handshake and hands the socket to `serve`.
    pub fn on_upgrade<F, Fut>(self, serve: F) -> Response
    where
        F: FnOnce(Socket) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let ended = self.ended;
        self.upgrade
            .on_upgrade(move |socket| serve(Socket { socket, ended }))
    }
}

/// An open socket whose session is watched.
pub struct Socket {
    socket: WebSocket,
    ended: BoxFuture<'static, ()>,
}

impl Socket {
    /// Sends each frame in turn until `frames` ends, the client leaves, a
    /// send misses [`SEND_DEADLINE`], or the session ends (close 4401).
    /// Frames the client sends are read and dropped.
    pub async fn run<St>(self, frames: St)
    where
        St: Stream<Item = Message> + Unpin,
    {
        self.run_with_inbox(frames, |_| {}).await;
    }

    /// As [`Socket::run`], and hands each text message the client sends to
    /// `inbox`. Other client frames are dropped.
    pub async fn run_with_inbox<St, F>(mut self, mut frames: St, mut inbox: F)
    where
        St: Stream<Item = Message> + Unpin,
        F: FnMut(Utf8Bytes),
    {
        loop {
            tokio::select! {
                () = &mut self.ended => {
                    close(&mut self.socket, CLOSE_UNAUTHORIZED).await;
                    return;
                }
                frame = frames.next() => {
                    let Some(frame) = frame else {
                        let _ = tokio::time::timeout(SEND_DEADLINE, self.socket.send(Message::Close(None))).await;
                        return;
                    };
                    if !matches!(tokio::time::timeout(SEND_DEADLINE, self.socket.send(frame)).await, Ok(Ok(()))) {
                        return;
                    }
                }
                incoming = self.socket.recv() => match incoming {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    Some(Ok(Message::Text(text))) => inbox(text),
                    Some(Ok(_)) => {}
                },
            }
        }
    }
}

async fn close(socket: &mut WebSocket, code: u16) {
    let frame = CloseFrame {
        code,
        reason: Utf8Bytes::from_static(""),
    };
    let _ = tokio::time::timeout(SEND_DEADLINE, socket.send(Message::Close(Some(frame)))).await;
}
