//! `/api/fleet/v1/transfer/status`.

use axum::Json;
use axum::extract::State;
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};

use crate::transfer::{Transfer, TransferStatus};

pub fn routes(transfer: Transfer) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(transfer_status),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(transfer)
}

#[utoipa::path(get, path = "/transfer/status", responses((status = 200, body = TransferStatus)))]
async fn transfer_status(State(transfer): State<Transfer>) -> Json<TransferStatus> {
    Json(transfer.status())
}
