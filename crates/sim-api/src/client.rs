//! The HTTP clients of the sim operations and of the rehearsals. Each writes the requests and
//! reads the answers; the [`Transport`] its caller supplies carries them, with the other side's
//! certificate pinned.

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::rehearsal::{
    REHEARSALS_PATH, RehearsalError, RehearsalId, RehearsalPort, RehearsalProgress,
    RehearsalRequest,
};
use crate::{
    ATTACHMENT_NOT_FOUND, AttachRequest, AttachStep, Attachment, AttachmentId, BoxFuture, Refusal,
    SIM_API, SimHostError, SimHostPort,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Delete,
}

/// One request. `body` is JSON when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    /// Path from the listener's root, such as `/api/sim/v1/attachments`.
    pub path: String,
    /// The `Authorization` header value. `None` sends none: a mutual-TLS caller is known by its
    /// certificate.
    pub authorization: Option<String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Why a request got no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Unreachable(String),
    /// The listener presented a certificate other than the pinned one. Nothing was sent.
    PeerMismatch,
}

/// Sends one request to the other side's listener and returns its answer, whatever the status.
/// `Err` only when no answer came.
pub trait Transport: Send + Sync {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>>;
}

/// The sim operations of one GCS, with the service token pairing gave.
pub struct SimClient<T> {
    transport: T,
    authorization: String,
}

impl<T: Transport> SimClient<T> {
    pub fn new(transport: T, token: &str) -> SimClient<T> {
        SimClient {
            transport,
            authorization: format!("Bearer {token}"),
        }
    }

    async fn send(
        &self,
        method: Method,
        path: String,
        body: Option<Vec<u8>>,
    ) -> Result<Response, SimHostError> {
        self.transport
            .send(Request {
                method,
                path,
                authorization: Some(self.authorization.clone()),
                body,
            })
            .await
            .map_err(|error| match error {
                TransportError::Unreachable(reason) => SimHostError::Unreachable(reason),
                TransportError::PeerMismatch => {
                    SimHostError::Unreachable("the GCS presented another certificate".to_owned())
                }
            })
    }
}

fn attachment_path(id: &AttachmentId) -> String {
    format!("{SIM_API}/attachments/{id}")
}

fn success(response: &Response) -> bool {
    (200..300).contains(&response.status)
}

fn parse<V: DeserializeOwned>(response: &Response) -> Result<V, SimHostError> {
    serde_json::from_slice(&response.body)
        .map_err(|error| SimHostError::BadResponse(format!("{}: {error}", response.status)))
}

#[derive(Deserialize)]
struct Envelope {
    code: String,
    status: u16,
    #[serde(default)]
    params: serde_json::Map<String, serde_json::Value>,
}

fn refusal(response: &Response) -> SimHostError {
    let Envelope {
        code,
        status,
        mut params,
    } = match parse(response) {
        Ok(envelope) => envelope,
        Err(error) => return error,
    };
    let step = params
        .remove("step")
        .and_then(|step| serde_json::from_value::<AttachStep>(step).ok());
    SimHostError::Refused(Refusal {
        status,
        code,
        step,
        params,
    })
}

impl<T: Transport> SimHostPort for SimClient<T> {
    fn attach(&self, request: AttachRequest) -> BoxFuture<'_, Result<Attachment, SimHostError>> {
        Box::pin(async move {
            let body = serde_json::to_vec(&request).expect("an attach request serializes");
            let path = format!("{SIM_API}/attachments");
            let response = self.send(Method::Post, path, Some(body)).await?;
            if success(&response) {
                parse(&response)
            } else {
                Err(refusal(&response))
            }
        })
    }

    fn detach<'a>(&'a self, id: &'a AttachmentId) -> BoxFuture<'a, Result<(), SimHostError>> {
        Box::pin(async move {
            let response = self.send(Method::Delete, attachment_path(id), None).await?;
            if success(&response) {
                Ok(())
            } else {
                Err(refusal(&response))
            }
        })
    }

    fn attachment<'a>(
        &'a self,
        id: &'a AttachmentId,
    ) -> BoxFuture<'a, Result<Option<Attachment>, SimHostError>> {
        Box::pin(async move {
            let response = self.send(Method::Get, attachment_path(id), None).await?;
            if success(&response) {
                return parse(&response).map(Some);
            }
            match refusal(&response) {
                SimHostError::Refused(refusal) if refusal.code == ATTACHMENT_NOT_FOUND => Ok(None),
                error => Err(error),
            }
        })
    }
}

/// The paired Studio's rehearsal operations, over a mutual-TLS transport the GCS supplies.
pub struct RehearsalClient<T> {
    transport: T,
}

impl<T: Transport> RehearsalClient<T> {
    pub fn new(transport: T) -> RehearsalClient<T> {
        RehearsalClient { transport }
    }
}

impl<T: Transport> RehearsalClient<T> {
    async fn send(
        &self,
        method: Method,
        path: String,
        body: Option<Vec<u8>>,
    ) -> Result<Response, RehearsalError> {
        let response = self
            .transport
            .send(Request {
                method,
                path,
                authorization: None,
                body,
            })
            .await
            .map_err(|error| match error {
                TransportError::Unreachable(_) => RehearsalError::Unreachable,
                TransportError::PeerMismatch => RehearsalError::PeerMismatch,
            })?;
        if success(&response) {
            return Ok(response);
        }
        match serde_json::from_slice::<Envelope>(&response.body) {
            Ok(envelope) => Err(RehearsalError::Refused {
                status: response.status,
                code: envelope.code,
            }),
            Err(_) => Err(RehearsalError::BadResponse),
        }
    }
}

impl<T: Transport> RehearsalPort for RehearsalClient<T> {
    fn start<'a>(
        &'a self,
        request: &'a RehearsalRequest,
    ) -> BoxFuture<'a, Result<(), RehearsalError>> {
        Box::pin(async move {
            let body = serde_json::to_vec(request).expect("a rehearsal request serializes");
            self.send(Method::Post, REHEARSALS_PATH.to_owned(), Some(body))
                .await
                .map(drop)
        })
    }

    fn progress<'a>(
        &'a self,
        id: &'a RehearsalId,
    ) -> BoxFuture<'a, Result<RehearsalProgress, RehearsalError>> {
        Box::pin(async move {
            let path = format!("{REHEARSALS_PATH}/{}", id.as_str());
            let response = self.send(Method::Get, path, None).await?;
            serde_json::from_slice(&response.body).map_err(|_| RehearsalError::BadResponse)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Canned {
        sent: Mutex<Vec<Request>>,
        answer: Response,
    }

    impl Transport for Canned {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
            self.sent.lock().unwrap().push(request);
            let answer = self.answer.clone();
            Box::pin(async move { Ok(answer) })
        }
    }

    fn client(status: u16, body: &str) -> SimClient<Canned> {
        let transport = Canned {
            sent: Mutex::new(Vec::new()),
            answer: Response {
                status,
                body: body.as_bytes().to_vec(),
            },
        };
        SimClient::new(transport, "secret")
    }

    #[tokio::test]
    async fn a_failed_step_comes_back_named() {
        let client = client(
            502,
            r#"{"code":"agent_unreachable","status":502,"params":{"step":"pair_companion","x":1}}"#,
        );
        let id = AttachmentId::new("a1".to_owned());
        let Err(SimHostError::Refused(refusal)) = client.detach(&id).await else {
            panic!("refused");
        };
        assert_eq!(refusal.code, "agent_unreachable");
        assert_eq!(refusal.step, Some(AttachStep::PairCompanion));
        assert_eq!(refusal.params.get("x"), Some(&serde_json::json!(1)));
        let sent = client.transport.sent.lock().unwrap();
        assert_eq!(sent[0].method, Method::Delete);
        assert_eq!(sent[0].path, "/api/sim/v1/attachments/a1");
        assert_eq!(sent[0].authorization.as_deref(), Some("Bearer secret"));
    }

    #[tokio::test]
    async fn an_unknown_attachment_is_none() {
        let client = client(
            404,
            r#"{"code":"attachment_not_found","status":404,"params":{}}"#,
        );
        let id = AttachmentId::new("gone".to_owned());
        assert_eq!(client.attachment(&id).await, Ok(None));
    }

    fn rehearsals(status: u16, body: &str) -> RehearsalClient<Canned> {
        RehearsalClient::new(Canned {
            sent: Mutex::new(Vec::new()),
            answer: Response {
                status,
                body: body.as_bytes().to_vec(),
            },
        })
    }

    #[tokio::test]
    async fn a_rehearsal_read_goes_without_a_bearer() {
        let id = RehearsalId::parse(&"0f".repeat(16)).unwrap();
        let client = rehearsals(200, r#"{"state":"running","elapsed_s":3.5}"#);
        assert_eq!(
            client.progress(&id).await,
            Ok(RehearsalProgress::Running { elapsed_s: 3.5 })
        );
        let sent = client.transport.sent.lock().unwrap();
        assert_eq!(sent[0].method, Method::Get);
        assert_eq!(
            sent[0].path,
            format!("/api/studio/v1/rehearsals/{}", "0f".repeat(16))
        );
        assert_eq!(sent[0].authorization, None, "known by its certificate");
    }

    #[tokio::test]
    async fn studio_answers_come_back_as_errors() {
        let id = RehearsalId::parse(&"0f".repeat(16)).unwrap();
        let refused = rehearsals(
            404,
            r#"{"code":"rehearsal_not_found","status":404,"params":{}}"#,
        );
        assert_eq!(
            refused.progress(&id).await,
            Err(RehearsalError::Refused {
                status: 404,
                code: "rehearsal_not_found".to_owned(),
            })
        );
        let unknown = rehearsals(200, r#"{"state":"running","elapsed_s":1,"x":1}"#);
        assert_eq!(
            unknown.progress(&id).await,
            Err(RehearsalError::BadResponse)
        );
        let garbled = rehearsals(500, "<html>");
        assert_eq!(
            garbled.progress(&id).await,
            Err(RehearsalError::BadResponse)
        );
    }

    #[test]
    fn a_rehearsal_id_is_32_lowercase_hex() {
        assert!(RehearsalId::parse(&"a".repeat(32)).is_some());
        for bad in ["A".repeat(32), "a".repeat(31), "g".repeat(32)] {
            assert_eq!(RehearsalId::parse(&bad), None, "{bad}");
        }
    }
}
