//! `POST /api/fleet/v1/rtk-profiles/{id}/test`: the caster test joins an RTK profile from
//! `fleet-config` with the NTRIP client in `fleet-setup`, which do not depend on each other. And
//! `POST /api/fleet/v1/vehicles/{sysid}/connection-wizard/preview`, the wizard in `fleet-setup`.
//! And the linked design that the setup wizard's compare and proposal routes read from the
//! registry.

use axum::Json;
use axum::extract::{Path, State};
use design_api::{ParamBaseline, VehicleDesignRef};
use fleet_config::{ProfileError, Profiles, RtkProfileId};
use fleet_registry::{Registry, RegistryError};
use fleet_setup::connection_wizard::{self, WizardAnswers, WizardPreview};
use fleet_setup::ntrip::{self, Caster, Limits, NtripTest};
use fleet_setup::{DesignUnavailable, LinkedDesigns};
use ops_api::Sysid;
use simi_http::{AssistantClass, Audit, Auth, BoxFuture, EventKind, Role, RouteSpec, Routes};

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
        .route(
            simi_http::handler!(connection_wizard_preview),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only: a plan computed from the answers"),
                assistant: AssistantClass::Proposal,
            },
        )
        .with_state(profiles.clone())
}

/// The connection setup plan the answers imply, without secrets and without asking the vehicle.
/// Its `link` goes into `POST /vehicles/{sysid}/config/preview` and the push that confirms it;
/// its `provisioning` names what to ask of the companion's provisioning.
#[utoipa::path(post, path = "/vehicles/{sysid}/connection-wizard/preview",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = WizardAnswers, responses((status = 200, body = WizardPreview)))]
async fn connection_wizard_preview(
    Path(sysid): Path<u8>,
    Json(answers): Json<WizardAnswers>,
) -> Result<Json<WizardPreview>, ProfileError> {
    let sysid = Sysid::new(sysid).ok_or(ProfileError::InvalidSysid)?;
    Ok(Json(connection_wizard::preview(sysid.get(), &answers)))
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
        password: password.as_ref().map(simi_secrets::Secret::expose),
    };
    Ok(Json(ntrip::test(&caster, &Limits::DEFAULT).await))
}

/// The registry's design link. An unregistered vehicle has no design.
pub struct RegistryDesigns(pub Registry);

impl LinkedDesigns for RegistryDesigns {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<(VehicleDesignRef, ParamBaseline)>, DesignUnavailable>> {
        Box::pin(async move {
            match self.0.design_of(sysid).await {
                Ok(linked) => Ok(linked
                    .map(|(file, _)| (file.reference().clone(), file.design().params.clone()))),
                Err(RegistryError::VehicleNotRegistered) => Ok(None),
                Err(error) => {
                    tracing::warn!(%error, sysid = sysid.get(), "linked design not read");
                    Err(DesignUnavailable)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fleet_config::LinkSettings;
    use fleet_setup::connection_wizard::{WizardAnswers, preview};

    /// The wizard's `link` is what the config preview takes, for every link the bank can produce.
    #[test]
    fn the_wizard_link_is_a_config_preview_link() {
        let cases = [
            ("wifi", "same_lan", "Some(Lan)", "Some(Discovered)"),
            ("ethernet", "same_lan", "Some(Ethernet)", "Some(Discovered)"),
            ("lte", "relay", "Some(Lte)", "Some(Manual)"),
            ("mixed", "vpn", "Some(Vpn)", "Some(Manual)"),
            ("radio", "unknown", "None", "None"),
        ];
        for (bearer, topology, kind, mode) in cases {
            let answers = WizardAnswers {
                answers: BTreeMap::from([
                    ("bearer".to_owned(), bearer.to_owned()),
                    ("topology".to_owned(), topology.to_owned()),
                ]),
                gcs_host: Some("10.8.0.1".to_owned()),
            };
            let link = serde_json::to_value(preview(1, &answers).link).unwrap();
            let link: LinkSettings = serde_json::from_value(link).unwrap();
            let shown = (
                format!("{:?}", link.network_kind),
                format!("{:?}", link.gcs_mode),
            );
            assert_eq!(
                shown,
                (kind.to_owned(), mode.to_owned()),
                "{bearer} {topology}"
            );
        }
    }
}
