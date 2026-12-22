//! The ROI preview (spec DEP-08): a profile's regions over what one of its vehicles sees. Live
//! video when an assigned vehicle publishes, otherwise that vehicle's newest camera still.
//! Video is an operations fact, so the fleet side never reads it; this assembly joins the two.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use fleet_agent::captures::{CAPTURES_PATH, CaptureName};
use fleet_agent::{FleetAgent, PairedAgent};
use fleet_config::{RoiBox, RoiRegion, WorkProfile, WorkProfileError, WorkProfileId, WorkProfiles};
use fleet_registry::Registry;
use ops_api::Sysid;
use ops_video::VideoStreams;
use serde::{Deserialize, Serialize};
use simi_http::{AssistantClass, Audit, Auth, BoxFuture, Role, RouteSpec, Routes};
use tokio::sync::watch;
use utoipa::ToSchema;

/// Assigned vehicles asked for a still, at most. Each asks the vehicle over the network.
const STILL_CANDIDATES: usize = 3;
const LISTED_CAPTURES: u32 = 10;

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RoiPreview {
    pub profile_id: WorkProfileId,
    /// The revision whose regions these are: the latest.
    pub revision: u32,
    pub roi: Option<RoiBox>,
    pub regions: Vec<RoiRegion>,
    pub source: PreviewSource,
}

/// What to draw the regions over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreviewSource {
    /// Live video. Play it as `GET /api/ops/v1/vehicles/{sysid}/video` answers, which carries
    /// the read token.
    Video {
        #[schema(minimum = 1, maximum = 250)]
        sysid: u8,
        whep_url: String,
    },
    /// The vehicle's newest camera capture, served by this GCS at `url`.
    Still {
        #[schema(minimum = 1, maximum = 250)]
        sysid: u8,
        url: String,
        media_type: String,
    },
    None {
        reason: NoPreview,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoPreview {
    /// No vehicle is assigned the profile.
    NotAssigned,
    /// No assigned vehicle publishes video or has a still.
    NothingToShow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Still {
    pub url: String,
    pub media_type: String,
}

/// A vehicle's newest camera still.
pub trait Stills: Send + Sync + 'static {
    fn newest(&self, sysid: Sysid) -> BoxFuture<'_, Option<Still>>;
}

/// What a preview of `profile` shows now: the first assigned vehicle with live video, else the
/// first of a few with a still.
pub async fn source(
    profile: &WorkProfile,
    streams: &VideoStreams,
    stills: &dyn Stills,
) -> PreviewSource {
    if profile.assigned.is_empty() {
        return PreviewSource::None {
            reason: NoPreview::NotAssigned,
        };
    }
    for &sysid in &profile.assigned {
        if let Ok(stream) = streams.vehicle(sysid) {
            return PreviewSource::Video {
                sysid,
                whep_url: stream.whep_url.clone(),
            };
        }
    }
    for sysid in profile
        .assigned
        .iter()
        .filter_map(|&id| Sysid::new(id))
        .take(STILL_CANDIDATES)
    {
        if let Some(still) = stills.newest(sysid).await {
            return PreviewSource::Still {
                sysid: sysid.get(),
                url: still.url,
                media_type: still.media_type,
            };
        }
    }
    PreviewSource::None {
        reason: NoPreview::NothingToShow,
    }
}

/// `/work-profiles/{id}/roi-preview`.
pub fn routes(
    profiles: WorkProfiles,
    video: watch::Receiver<VideoStreams>,
    stills: Arc<dyn Stills>,
) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(roi_preview),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(Previews {
            profiles,
            video,
            stills,
        })
}

#[derive(Clone)]
struct Previews {
    profiles: WorkProfiles,
    video: watch::Receiver<VideoStreams>,
    stills: Arc<dyn Stills>,
}

#[utoipa::path(get, path = "/work-profiles/{id}/roi-preview", params(("id" = String, Path)),
    responses((status = 200, body = RoiPreview)))]
async fn roi_preview(
    State(previews): State<Previews>,
    Path(id): Path<String>,
) -> Result<Json<RoiPreview>, WorkProfileError> {
    let id = WorkProfileId::parse(&id).ok_or(WorkProfileError::WorkProfileNotFound)?;
    let profile = previews.profiles.get(&id).await?;
    let streams = previews.video.borrow().clone();
    let source = source(&profile, &streams, previews.stills.as_ref()).await;
    Ok(Json(RoiPreview {
        profile_id: profile.id,
        revision: profile.revision,
        roi: profile.body.roi,
        regions: profile.body.regions,
        source,
    }))
}

/// Stills from each vehicle's paired companion, over its signed capture listing.
pub struct AgentStills {
    pub registry: Registry,
    pub agent: FleetAgent,
}

#[derive(Deserialize)]
struct Listing {
    captures: Vec<Listed>,
}

#[derive(Deserialize)]
struct Listed {
    name: String,
    media_type: String,
}

impl Stills for AgentStills {
    fn newest(&self, sysid: Sysid) -> BoxFuture<'_, Option<Still>> {
        Box::pin(async move {
            let device = self.registry.paired_device(sysid)?;
            let paired = PairedAgent::parse(&device.address, &device.public_key)?;
            let answer = self
                .agent
                .client(paired)
                .get(&format!("{CAPTURES_PATH}?limit={LISTED_CAPTURES}"))
                .await
                .ok()?;
            if answer.status() != 200 {
                return None;
            }
            let listing: Listing = answer.json().ok()?;
            listing.captures.into_iter().find_map(|capture| {
                let name = CaptureName::parse(&capture.name)?;
                capture.media_type.starts_with("image/").then(|| Still {
                    url: format!(
                        "/api/ops/v1/vehicles/{}/captures/{}",
                        sysid.get(),
                        encoded(name.as_str())
                    ),
                    media_type: capture.media_type,
                })
            })
        })
    }
}

/// One percent-encoded path segment, as the capture route reads it.
fn encoded(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use fleet_config::{WorkProfileBody, WorkProfileOutputs};
    use ops_video::{ServerState, VideoStream};

    use super::*;

    struct FakeStills(Mutex<Vec<u8>>, Vec<u8>);

    impl Stills for FakeStills {
        fn newest(&self, sysid: Sysid) -> BoxFuture<'_, Option<Still>> {
            self.0.lock().unwrap().push(sysid.get());
            let has = self.1.contains(&sysid.get());
            Box::pin(async move {
                has.then(|| Still {
                    url: format!("/api/ops/v1/vehicles/{}/captures/a%20b.jpg", sysid.get()),
                    media_type: "image/jpeg".to_owned(),
                })
            })
        }
    }

    fn profile(assigned: Vec<u8>) -> WorkProfile {
        WorkProfile {
            id: WorkProfileId::parse("6f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f").unwrap(),
            name: "Patrol".to_owned(),
            description: String::new(),
            model_sha256: None,
            revision: 1,
            body: WorkProfileBody {
                classes: None,
                score_threshold: 0.5,
                top_k: 100,
                nms_iou: 0.5,
                max_hz: 5.0,
                roi: Some(RoiBox {
                    x: 0.1,
                    y: 0.1,
                    w: 0.5,
                    h: 0.5,
                }),
                regions: Vec::new(),
                outputs: WorkProfileOutputs {
                    overlay: true,
                    record: false,
                    tracking: false,
                },
            },
            created_at: 0,
            updated_at: 0,
            assigned,
        }
    }

    fn streams(publishing: &[(u8, bool)]) -> VideoStreams {
        VideoStreams {
            server: ServerState::Ready,
            problem: None,
            streams: publishing
                .iter()
                .map(|&(sysid, publishing)| VideoStream {
                    sysid,
                    whep_url: format!("http://gcs:8889/vehicle-{sysid}/whep"),
                    publishing,
                    codec: None,
                    width: None,
                    height: None,
                    warnings: Vec::new(),
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn live_video_first_then_a_still() {
        let stills = FakeStills(Mutex::new(Vec::new()), vec![4, 5]);
        let video = source(
            &profile(vec![3, 4, 5]),
            &streams(&[(3, false), (5, true)]),
            &stills,
        )
        .await;
        assert_eq!(
            video,
            PreviewSource::Video {
                sysid: 5,
                whep_url: "http://gcs:8889/vehicle-5/whep".to_owned()
            }
        );
        assert!(
            stills.0.lock().unwrap().is_empty(),
            "no vehicle is asked while video plays"
        );

        let still = source(&profile(vec![3, 4, 5]), &VideoStreams::off(), &stills).await;
        assert_eq!(
            still,
            PreviewSource::Still {
                sysid: 4,
                url: "/api/ops/v1/vehicles/4/captures/a%20b.jpg".to_owned(),
                media_type: "image/jpeg".to_owned()
            }
        );
        assert_eq!(*stills.0.lock().unwrap(), [3, 4]);
    }

    #[tokio::test]
    async fn nothing_to_draw_on_says_why() {
        let stills = FakeStills(Mutex::new(Vec::new()), Vec::new());
        assert_eq!(
            source(&profile(Vec::new()), &VideoStreams::off(), &stills).await,
            PreviewSource::None {
                reason: NoPreview::NotAssigned
            }
        );
        assert_eq!(
            source(&profile(vec![1, 2, 3, 4]), &VideoStreams::off(), &stills).await,
            PreviewSource::None {
                reason: NoPreview::NothingToShow
            }
        );
        assert_eq!(
            *stills.0.lock().unwrap(),
            [1, 2, 3],
            "at most three vehicles are asked"
        );
    }

    #[test]
    fn capture_names_become_one_path_segment() {
        assert_eq!(encoded("IMG 0001 (2).jpg"), "IMG%200001%20%282%29.jpg");
    }
}
