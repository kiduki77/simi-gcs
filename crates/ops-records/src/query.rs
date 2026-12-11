//! The held sorties as an operator reads them (spec REC-01..REC-05): the list by local date range,
//! vehicles and origin with its `total` and cursor, the month calendar, the map tracks of up to 50
//! sorties, and one sortie with its compare group. Every route only reads the index and the cache.

use axum::Json;
use axum::extract::State;
use simi_store::Store;

use crate::RecordsError;
use crate::cache::SortieCache;

#[derive(Clone)]
#[expect(dead_code, reason = "the G6-04 handlers read both stores")]
pub(crate) struct Queries {
    pub(crate) index: Store,
    pub(crate) cache: SortieCache,
}

impl Queries {
    pub(crate) fn new(index: Store, cache: SortieCache) -> Self {
        Self { index, cache }
    }
}

/// Held sorties, newest first, then those without a time.
#[utoipa::path(get, path = "/sorties", responses((status = 200, description = "SortiePage")))]
pub(crate) async fn list_sorties(
    State(_queries): State<Queries>,
) -> Result<Json<serde_json::Value>, RecordsError> {
    todo!("G6-04 list_sorties")
}

/// Sortie counts and flight seconds per local day of a month.
#[utoipa::path(get, path = "/sorties/calendar", responses((status = 200, description = "SortieCalendar")))]
pub(crate) async fn sortie_calendar(
    State(_queries): State<Queries>,
) -> Result<Json<serde_json::Value>, RecordsError> {
    todo!("G6-04 sortie_calendar")
}

/// The precomputed map tracks of up to 50 sorties.
#[utoipa::path(get, path = "/sorties/tracks", responses((status = 200, description = "SortieTracks")))]
pub(crate) async fn sortie_tracks(
    State(_queries): State<Queries>,
) -> Result<Json<serde_json::Value>, RecordsError> {
    todo!("G6-04 sortie_tracks")
}

/// One held sortie and the sorties it is compared with.
#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses((status = 200, description = "SortieView")))]
pub(crate) async fn sortie_view(
    State(_queries): State<Queries>,
) -> Result<Json<serde_json::Value>, RecordsError> {
    todo!("G6-04 sortie_view")
}
