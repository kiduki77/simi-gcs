//! Flight records joined with the fleet: the companion's sortie listing and file reads that
//! `ops-records` reaches through its ports, over the paired agent's signed client and put in the
//! index's terms.

use std::path::Path;
use std::sync::Arc;

use fleet_agent::sorties::{
    Chunk, ChunkError as WireChunkError, ListingError as WireError, RejectedSortie, SortieFile,
    SortieListing, SortieListingError, SortieOffer, SortieState, Stamp, fetch_chunk, list_sorties,
};
use fleet_agent::{AgentError, FleetAgent, PairedAgent};
use fleet_registry::Registry;
use ops_api::Sysid;
use ops_records::index::{self, ARCHIVE_DIR, Archive, DeviceId, EndReason, SortieId};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferRejection, OfferState,
    OfferedSortie, OfferedSorties, RejectedOffer,
};
use ops_records::retrieval::{
    CHUNK_BYTES, ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use simi_http::BoxFuture;
use simi_store::{Store, StoreError};

use super::ops::Ops;

/// The paired companion of each sysid, as the sortie listing and retrieval reach it.
pub struct AgentSorties {
    pub registry: Registry,
    pub agent: FleetAgent,
}

impl AgentSorties {
    fn paired(&self, sysid: Sysid) -> Option<(PairedAgent, DeviceId)> {
        self.registry.paired_device(sysid).and_then(|device| {
            let agent = PairedAgent::parse(&device.address, &device.public_key);
            let id = DeviceId::parse(&device.device_id);
            if agent.is_none() || id.is_none() {
                tracing::error!(device_id = device.device_id, "stored device does not parse");
            }
            agent.zip(id)
        })
    }
}

/// Sortie retrieval into `var/sorties/`, over the paired agents. `on_indexed` runs after each
/// sortie is indexed.
pub async fn retrievals(
    store: &Store,
    var: &Path,
    registry: &Registry,
    agent: &FleetAgent,
    ops: &Ops,
    on_indexed: Arc<dyn Fn() + Send + Sync>,
) -> Result<Retrievals, StoreError> {
    let port = Arc::new(AgentSorties {
        registry: registry.clone(),
        agent: agent.clone(),
    });
    Retrievals::open(RetrievalParts {
        store: store.clone(),
        archive: Archive::new(var.join(ARCHIVE_DIR)),
        guard: ops.guard.clone(),
        vehicles: Arc::clone(&ops.vehicles),
        listings: port.clone(),
        files: port,
        on_indexed,
        chunk_bytes: CHUNK_BYTES,
    })
    .await
}

impl CompanionFilesPort for AgentSorties {
    fn fetch(
        &self,
        sysid: Sysid,
        chunk: ChunkRequest,
    ) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        let paired = self.paired(sysid);
        Box::pin(async move {
            let Some((agent, device)) = paired.filter(|(_, device)| *device == chunk.device) else {
                return Err(ChunkError::DeviceChanged);
            };
            let read = Chunk {
                sortie_id: chunk.sortie.as_str(),
                path: &chunk.path,
                offset: chunk.offset,
                len: chunk.len,
                sha256: &chunk.sha256,
                size: chunk.size,
            };
            fetch_chunk(&self.agent.client(agent), &read)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, sysid = sysid.get(), device = %device, "sortie chunk not read");
                    chunk_error(&error)
                })
        })
    }
}

fn chunk_error(error: &WireChunkError) -> ChunkError {
    match error {
        WireChunkError::Agent(AgentError::TlsPinMismatch(_)) => ChunkError::ResponseForged,
        WireChunkError::Agent(
            AgentError::Unreachable(_) | AgentError::Tls(_) | AgentError::Protocol(_),
        ) => ChunkError::Unreachable,
        WireChunkError::Agent(_) | WireChunkError::RangeNotHonored | WireChunkError::BadLength => {
            ChunkError::Invalid
        }
        WireChunkError::Status(status) => ChunkError::CompanionFailed { status: *status },
        WireChunkError::ContentRangeMismatch | WireChunkError::HashHeaderMismatch => {
            ChunkError::SortieChanged
        }
    }
}

impl CompanionSortiesPort for AgentSorties {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        let paired = self.paired(sysid);
        Box::pin(async move {
            let Some((agent, device)) = paired else {
                return CompanionListing::NotPaired;
            };
            let listing = list_sorties(&self.agent.client(agent))
                .await
                .map(offered)
                .map_err(|error| {
                    tracing::warn!(%error, sysid = sysid.get(), "sortie listing not read");
                    listing_error(&error)
                });
            CompanionListing::Paired { device, listing }
        })
    }
}

fn listing_error(error: &SortieListingError) -> ListingError {
    match error {
        SortieListingError::Agent(error) => match error {
            AgentError::TlsPinMismatch(_) | AgentError::ResponseSignatureInvalid(_) => {
                ListingError::ResponseForged
            }
            AgentError::ResponseTooLarge { .. } => ListingError::ListingTooLarge,
            AgentError::Unreachable(_)
            | AgentError::Tls(_)
            | AgentError::Protocol(_)
            | AgentError::Unsignable(_) => ListingError::Unreachable,
        },
        SortieListingError::Status(status) => ListingError::CompanionFailed { status: *status },
        SortieListingError::Listing(WireError::TooLarge { .. }) => ListingError::ListingTooLarge,
        SortieListingError::Listing(WireError::SchemaUnsupported(_)) => {
            ListingError::SchemaUnsupported
        }
        SortieListingError::Listing(_) => ListingError::ListingInvalid,
    }
}

fn offered(listing: SortieListing) -> OfferedSorties {
    let mut rejected: Vec<RejectedOffer> = listing.rejected.iter().map(rejection).collect();
    let mut sorties = Vec::with_capacity(listing.sorties.len());
    for offer in listing.sorties {
        match SortieId::parse(offer.sortie_id.as_str()) {
            Some(sortie) => sorties.push(sortie_of(sortie, &offer)),
            // The wire contract's ids are always directory names; this would be a contract change.
            None => tracing::error!(sortie_id = %offer.sortie_id, "sortie id is no archive name"),
        }
    }
    rejected.sort_by_key(|rejected| rejected.index);
    OfferedSorties { sorties, rejected }
}

fn sortie_of(sortie: SortieId, offer: &SortieOffer) -> OfferedSortie {
    OfferedSortie {
        sortie,
        generation: offer.generation,
        state: match offer.state {
            SortieState::Closed => OfferState::Closed,
            SortieState::Complete => OfferState::Complete,
            SortieState::Incomplete => OfferState::Incomplete,
        },
        end: EndReason::from_close_reason(offer.close_reason.as_deref()),
        armed_at_ms: gps_utc_ms(offer.armed_at.as_ref()),
        disarmed_at_ms: gps_utc_ms(offer.disarmed_at.as_ref()),
        files: offer.files.iter().map(file).collect(),
    }
}

fn file(file: &SortieFile) -> index::SortieFile {
    index::SortieFile {
        path: file.path.as_str().to_owned(),
        role: file.role.clone(),
        sha256: file.sha256.to_string(),
        bytes: file.bytes,
    }
}

/// A vehicle time in UTC milliseconds, only when it was stamped on GPS UTC. Another clock's time
/// says nothing about the calendar (old GCS `companion_retrieval.gps_utc`).
fn gps_utc_ms(stamp: Option<&Stamp>) -> Option<i64> {
    let stamp = stamp.filter(|stamp| stamp.domain.as_str() == "gps_utc")?;
    i64::try_from(stamp.t_ns / 1_000_000).ok()
}

fn rejection(rejected: &RejectedSortie) -> RejectedOffer {
    RejectedOffer {
        index: u32::try_from(rejected.index).unwrap_or(u32::MAX),
        reason: match rejected.error {
            WireError::DuplicateSortieId(_) => OfferRejection::DuplicateSortieId,
            WireError::DuplicateFile(_) => OfferRejection::DuplicateFile,
            WireError::FileUnderFile(_) => OfferRejection::FileUnderFile,
            _ => OfferRejection::Invalid,
        },
        detail: rejected.error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use fleet_agent::sorties::parse_listing;
    use serde_json::json;

    use super::*;

    fn listing(body: &serde_json::Value) -> SortieListing {
        parse_listing(body.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn a_listing_reads_in_the_index_terms() {
        let sha = "ab".repeat(32);
        let read = offered(listing(&json!({
            "schema_version": 2,
            "sorties": [
                {
                    "sortie_id": "3-20261208T101500Z",
                    "generation": 4,
                    "state": "closed",
                    "close_reason": "disarm",
                    "armed_at": {"t_ns": 1_765_000_000_123_456_789u64, "domain": "gps_utc", "method": "fix", "sigma_ns": null},
                    "disarmed_at": {"t_ns": 5_000_000_000u64, "domain": "fc_boot", "method": "fix", "sigma_ns": null},
                    "files": [{
                        "role": "channel",
                        "path": "channels/position.jsonl",
                        "sha256": sha,
                        "bytes": 12,
                        "url": "/api/v1/sorties/3-20261208T101500Z/files/channels/position.jsonl",
                    }],
                },
                {"sortie_id": "not an id", "files": []},
            ],
        })));
        assert_eq!(read.sorties.len(), 1);
        let sortie = &read.sorties[0];
        assert_eq!(sortie.sortie.as_str(), "3-20261208T101500Z");
        assert_eq!(sortie.generation.get(), 4);
        assert_eq!(sortie.state, OfferState::Closed);
        assert_eq!(sortie.end, EndReason::Disarm);
        assert_eq!(sortie.armed_at_ms, Some(1_765_000_000_123));
        assert_eq!(
            sortie.disarmed_at_ms, None,
            "a boot-clock time has no calendar date"
        );
        assert_eq!(sortie.files[0].sha256, sha);
        assert_eq!(
            read.rejected,
            vec![RejectedOffer {
                index: 1,
                reason: OfferRejection::Invalid,
                detail: "sortie listing has an invalid sortie_id".to_owned(),
            }]
        );
    }

    #[test]
    fn each_failure_keeps_its_own_code() {
        let unsigned = SortieListingError::Agent(AgentError::ResponseTooLarge { limit: 1 });
        assert_eq!(listing_error(&unsigned), ListingError::ListingTooLarge);
        assert_eq!(
            listing_error(&SortieListingError::Status(503)),
            ListingError::CompanionFailed { status: 503 }
        );
        assert_eq!(
            listing_error(&SortieListingError::Listing(WireError::SchemaUnsupported(
                Some(9)
            ))),
            ListingError::SchemaUnsupported
        );
        assert_eq!(
            listing_error(&SortieListingError::Listing(WireError::NotAnObject)),
            ListingError::ListingInvalid
        );
        assert_eq!(
            listing_error(&SortieListingError::Agent(AgentError::Unreachable(
                std::io::ErrorKind::TimedOut.into()
            ))),
            ListingError::Unreachable
        );
    }
}
