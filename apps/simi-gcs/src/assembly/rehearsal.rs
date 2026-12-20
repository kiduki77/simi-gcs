//! The rehearsal's paired Studio (G4-27): the newest live pairing with an address, reached over
//! mutual TLS with the GCS identity certificate and the pairing's Studio certificate pinned. Also
//! the vehicle's linked design and the imported world packages the rehearsal reads.

use std::sync::Arc;

use accounts::Accounts;
use design_api::VehicleDesignRef;
use fleet_registry::{Registry, RegistryError};
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use ops_mission::rehearsal::{
    DesignUnavailable, PairedStudio, Pairing, PairingUnavailable, RehearsalApi, RehearsalDesigns,
    RehearsalWorlds, Rehearsals, StudioPairing, WorldPackage, WorldsUnavailable,
};
use ops_mission::upload::http::UploadApi;
use ops_mission::world_import::WorldPackages;
use sim_api::client::RehearsalClient;
use sim_api::rehearsal::RehearsalPort;
use simi_identity::GcsIdentity;

use super::studio_link::{PinnedStudio, StudioTransport};

#[cfg(test)]
#[path = "rehearsal_tests.rs"]
mod tests;

/// The rehearsal routes and book over the upload's parts.
pub(crate) fn rehearsals(
    upload: UploadApi,
    accounts: Accounts,
    identity: Arc<GcsIdentity>,
    registry: Registry,
    worlds: WorldPackages,
) -> Rehearsals {
    Rehearsals::new(RehearsalApi {
        upload,
        pairing: paired_studios(accounts, identity),
        designs: Arc::new(LinkedDesigns(registry)),
        worlds: Arc::new(ImportedWorlds(worlds)),
    })
}

/// The [`StudioPairing`] the rehearsal routes take.
pub(crate) fn paired_studios(
    accounts: Accounts,
    identity: Arc<GcsIdentity>,
) -> Arc<dyn StudioPairing> {
    Arc::new(AccountsPairing { accounts, identity })
}

struct AccountsPairing {
    accounts: Accounts,
    identity: Arc<GcsIdentity>,
}

impl StudioPairing for AccountsPairing {
    fn paired(&self) -> BoxFuture<'_, Result<Pairing, PairingUnavailable>> {
        Box::pin(async move {
            let unavailable = |error: accounts::AuthError| {
                tracing::warn!(?error, "Studio pairing not read");
                PairingUnavailable
            };
            if let Some(studio) = self.accounts.paired_studio().await.map_err(unavailable)? {
                return Ok(Pairing::Paired(PairedStudio {
                    name: studio.name,
                    fingerprint: studio.peer_fingerprint,
                    addr: studio.addr,
                }));
            }
            Ok(
                if self.accounts.studio_paired().await.map_err(unavailable)? {
                    Pairing::NoAddress
                } else {
                    Pairing::None
                },
            )
        })
    }

    fn port(&self, studio: &PairedStudio) -> Box<dyn RehearsalPort> {
        let config = self
            .identity
            .tls_client_config(Arc::new(PinnedStudio::new(&studio.fingerprint)));
        Box::new(RehearsalClient::new(StudioTransport::new(
            studio.addr,
            config,
        )))
    }
}

/// The registry's design link. An unregistered vehicle has no design.
struct LinkedDesigns(Registry);

impl RehearsalDesigns for LinkedDesigns {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesignRef>, DesignUnavailable>> {
        Box::pin(async move {
            match self.0.design_of(sysid).await {
                Ok(linked) => Ok(linked.map(|(file, _)| file.reference().clone())),
                Err(RegistryError::VehicleNotRegistered) => Ok(None),
                Err(error) => {
                    tracing::warn!(%error, sysid = sysid.get(), "linked design not read");
                    Err(DesignUnavailable)
                }
            }
        })
    }
}

struct ImportedWorlds(WorldPackages);

impl RehearsalWorlds for ImportedWorlds {
    fn packages(&self) -> BoxFuture<'_, Result<Vec<WorldPackage>, WorldsUnavailable>> {
        Box::pin(async move {
            let list = self.0.list().await.map_err(|error| {
                tracing::warn!(?error, "world packages not read");
                WorldsUnavailable
            })?;
            Ok(list
                .packages
                .into_iter()
                .map(|package| WorldPackage {
                    id: package.id,
                    extent: package.extent,
                    imported_at_ms: package.imported_at,
                })
                .collect())
        })
    }
}
