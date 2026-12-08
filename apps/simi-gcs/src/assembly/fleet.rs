//! `POST /api/fleet/v1/rtk-profiles/{id}/test`: the caster test joins an RTK profile from
//! `fleet-config` with the NTRIP client in `fleet-setup`, which do not depend on each other.

use axum::Json;
use axum::extract::{Path, State};
use fleet_config::{ProfileError, Profiles, RtkProfileId};
use fleet_setup::ntrip::{self, Caster, Limits, NtripTest};
use simi_http::{AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};

pub fn routes(profiles: &Profiles) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(test_rtk_profile),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("fleet.rtk_profile.test")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(profiles.clone())
}

/// Connects from the GCS to the profile's caster with its stored account and waits for the
/// first RTCM 3 frame. Answers within about 20 s whatever the caster does.
#[utoipa::path(post, path = "/rtk-profiles/{id}/test", params(("id" = String, Path)),
    responses((status = 200, body = NtripTest)))]
async fn test_rtk_profile(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
) -> Result<Json<NtripTest>, ProfileError> {
    let id = RtkProfileId::parse(&id).ok_or(ProfileError::RtkProfileNotFound)?;
    let (profile, password) = profiles.caster(&id).await?;
    let caster = Caster {
        host: &profile.caster,
        port: profile.port,
        mountpoint: &profile.mountpoint,
        username: &profile.username,
        password: password.as_ref().map(fleet_config::Secret::expose),
    };
    Ok(Json(ntrip::test(&caster, &Limits::DEFAULT).await))
}
