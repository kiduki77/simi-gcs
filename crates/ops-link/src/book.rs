//! The links an operator manages: added and removed through the manager and saved in the
//! database, so the same links come back after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ops_api::{
    ArmedGuard, BlockReason, Blocker, GuardDecision, GuardScope, GuardSite, IdentityState,
    LinkAdminError, LinkControl, LinkEndpoint, LinkId, LinkOrigin, LinkRole, LinkSpec, LinkState,
    LinkStatus, Sysid, SysidSet,
};
use simi_store::StoreError;
use simi_store::rusqlite::{self, Transaction};

use crate::manager::LinkManager;
use crate::saved::{LinkStore, SavedLinkId};
use crate::stream::StreamRates;

#[derive(Debug)]
pub enum BookError {
    Admin(LinkAdminError),
    /// The link was not added by an operator, so an operator does not remove it.
    Unmanaged(LinkOrigin),
    /// Removing the link leaves these vehicles with no route, and appendix B does not clear them
    /// (armed, or armed state unknown). Ask again with `vehicle_name` as the confirmation.
    ConfirmRequired {
        vehicle_name: String,
    },
    /// Removing a fixed link leaves these vehicles with no route, and appendix B refuses them
    /// (`GuardSite::FixedEndpointRemove`). Nothing changed.
    Blocked(Vec<Blocker>),
    Store(StoreError),
}

impl std::fmt::Display for BookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BookError::Admin(error) => write!(f, "link manager refused: {error:?}"),
            BookError::Unmanaged(origin) => write!(f, "a {origin:?} link is not an operator's"),
            BookError::ConfirmRequired { vehicle_name } => {
                write!(f, "removal strands {vehicle_name}, confirmation required")
            }
            BookError::Blocked(blockers) => write!(f, "removal strands {blockers:?}"),
            BookError::Store(error) => write!(f, "link store: {error}"),
        }
    }
}

impl std::error::Error for BookError {}

impl From<LinkAdminError> for BookError {
    fn from(error: LinkAdminError) -> Self {
        BookError::Admin(error)
    }
}

impl From<StoreError> for BookError {
    fn from(error: StoreError) -> Self {
        BookError::Store(error)
    }
}

/// The name an operator knows a vehicle by, and types to confirm it.
pub type VehicleNamer = Arc<dyn Fn(Sysid) -> String + Send + Sync>;

pub struct LinkBook {
    manager: LinkManager,
    store: LinkStore,
    guard: ArmedGuard,
    names: VehicleNamer,
    saved: Mutex<BTreeMap<LinkId, SavedLinkId>>,
}

impl LinkBook {
    /// Starts every saved link on `manager`. A saved link the manager refuses is left stopped
    /// with a warning, so it never keeps the others from starting.
    pub async fn open(
        manager: LinkManager,
        store: LinkStore,
        guard: ArmedGuard,
        names: VehicleNamer,
    ) -> Result<Self, BookError> {
        let mut saved = BTreeMap::new();
        for link in store.links().await? {
            let spec = LinkSpec {
                endpoint: link.endpoint,
                role: link.role,
                origin: link.origin,
                signing: None,
            };
            match manager.add_link(spec).await {
                Ok(id) => {
                    saved.insert(id, link.id);
                }
                Err(LinkAdminError::ManagerStopped) => {
                    return Err(LinkAdminError::ManagerStopped.into());
                }
                Err(error) => {
                    tracing::warn!(id = ?link.id, ?error, "saved link not started");
                }
            }
        }
        Ok(Self {
            manager,
            store,
            guard,
            names,
            saved: Mutex::new(saved),
        })
    }

    /// Adds and saves an operator's link, and runs `record` with its id in the transaction that
    /// saves it.
    pub async fn add<F>(
        &self,
        endpoint: LinkEndpoint,
        role: LinkRole,
        created_by: &str,
        record: F,
    ) -> Result<LinkId, BookError>
    where
        F: FnOnce(&Transaction<'_>, LinkId) -> rusqlite::Result<()> + Send + 'static,
    {
        let spec = LinkSpec {
            endpoint: endpoint.clone(),
            role,
            origin: LinkOrigin::Manual,
            signing: None,
        };
        let link = self.manager.add_link(spec).await?;
        match self
            .store
            .insert(&endpoint, role, LinkOrigin::Manual, created_by, move |tx| {
                record(tx, link)
            })
            .await
        {
            Ok(id) => {
                self.lock().insert(link, id);
                Ok(link)
            }
            Err(error) => {
                let _ = self.manager.remove_link(link).await;
                Err(error.into())
            }
        }
    }

    /// Removes an operator's link. When that leaves a vehicle the guard does not clear with no
    /// route (`GuardSite::LinkRemoveSoleRoute`), the removal waits for `confirm` to name those
    /// vehicles, and then runs `record` in the transaction that deletes the row.
    pub async fn remove<F>(
        &self,
        link: LinkId,
        confirm: Option<&str>,
        record: F,
    ) -> Result<(), BookError>
    where
        F: FnOnce(&Transaction<'_>, &str) -> rusqlite::Result<()> + Send + 'static,
    {
        let statuses = self.manager.link_statuses();
        let Some(status) = statuses.iter().find(|status| status.id == link) else {
            return Err(LinkAdminError::UnknownLink(link).into());
        };
        let Some(id) = self.lock().get(&link).copied() else {
            return Err(BookError::Unmanaged(status.origin));
        };
        if status.origin != LinkOrigin::Manual {
            return Err(BookError::Unmanaged(status.origin));
        }
        let confirmed = match self.unconfirmed(link, &statuses) {
            None => None,
            Some(vehicle_name) if confirm == Some(vehicle_name.as_str()) => Some(vehicle_name),
            Some(vehicle_name) => return Err(BookError::ConfirmRequired { vehicle_name }),
        };
        self.store
            .delete(id, move |tx| match confirmed {
                Some(vehicle_name) => record(tx, &vehicle_name),
                None => Ok(()),
            })
            .await?;
        self.lock().remove(&link);
        match self.manager.remove_link(link).await {
            Ok(()) | Err(LinkAdminError::UnknownLink(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Saves the rates, running `record` in that transaction, then asks every vehicle again.
    pub async fn set_stream_rates<F>(&self, rates: StreamRates, record: F) -> Result<(), BookError>
    where
        F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
    {
        self.store.set_stream_rates(rates, record).await?;
        self.manager.set_stream_rates(rates).await?;
        Ok(())
    }

    pub async fn stream_rates(&self) -> Result<StreamRates, BookError> {
        Ok(self.store.stream_rates().await?)
    }

    /// Makes the saved fixed links exactly `endpoints`, at once and without a restart: starts the
    /// new ones and removes the others. When removing them leaves a vehicle the guard refuses
    /// with no route (`GuardSite::FixedEndpointRemove`), nothing changes. Returns the fixed links
    /// in the order of `endpoints`, a repeated endpoint once.
    pub async fn set_fixed(
        &self,
        endpoints: &[LinkEndpoint],
        created_by: &str,
    ) -> Result<Vec<LinkId>, BookError> {
        let mut wanted: Vec<&LinkEndpoint> = Vec::new();
        for endpoint in endpoints {
            if !wanted.contains(&endpoint) {
                wanted.push(endpoint);
            }
        }
        let statuses = self.manager.link_statuses();
        let fixed: Vec<(LinkId, SavedLinkId, LinkEndpoint)> = {
            let saved = self.lock();
            statuses
                .iter()
                .filter(|status| status.origin == LinkOrigin::Fixed)
                .filter_map(|status| {
                    let id = saved.get(&status.id)?;
                    Some((status.id, *id, status.endpoint.clone()))
                })
                .collect()
        };
        let removing: Vec<(LinkId, SavedLinkId)> = fixed
            .iter()
            .filter(|(_, _, endpoint)| !wanted.contains(&endpoint))
            .map(|(link, id, _)| (*link, *id))
            .collect();
        let gone: BTreeSet<LinkId> = removing.iter().map(|(link, _)| *link).collect();
        let blockers = self.refused(&gone, &statuses, GuardSite::FixedEndpointRemove);
        if !blockers.is_empty() {
            return Err(BookError::Blocked(
                blockers
                    .into_iter()
                    .map(|(sysid, reason)| Blocker { sysid, reason })
                    .collect(),
            ));
        }
        let mut added = Vec::new();
        for endpoint in wanted.iter().copied() {
            if fixed.iter().any(|(_, _, kept)| kept == endpoint) {
                continue;
            }
            match self.add_fixed(endpoint, created_by).await {
                Ok(link) => added.push(link),
                Err(error) => {
                    for link in added {
                        self.forget(link).await;
                    }
                    return Err(error);
                }
            }
        }
        for (link, id) in removing {
            self.store.delete(id, |_| Ok(())).await?;
            self.lock().remove(&link);
            match self.manager.remove_link(link).await {
                Ok(()) | Err(LinkAdminError::UnknownLink(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let statuses = self.manager.link_statuses();
        Ok(wanted
            .iter()
            .filter_map(|endpoint| {
                statuses
                    .iter()
                    .find(|status| {
                        status.origin == LinkOrigin::Fixed && &&status.endpoint == endpoint
                    })
                    .map(|status| status.id)
            })
            .collect())
    }

    async fn add_fixed(
        &self,
        endpoint: &LinkEndpoint,
        created_by: &str,
    ) -> Result<LinkId, BookError> {
        let origin = LinkOrigin::Fixed;
        let spec = LinkSpec {
            endpoint: endpoint.clone(),
            role: LinkRole::Primary,
            origin,
            signing: None,
        };
        let link = self.manager.add_link(spec).await?;
        match self
            .store
            .insert(endpoint, LinkRole::Primary, origin, created_by, |_| Ok(()))
            .await
        {
            Ok(id) => {
                self.lock().insert(link, id);
                Ok(link)
            }
            Err(error) => {
                let _ = self.manager.remove_link(link).await;
                Err(error.into())
            }
        }
    }

    /// Undoes [`LinkBook::add_fixed`] after a later step failed.
    async fn forget(&self, link: LinkId) {
        let id = self.lock().remove(&link);
        if let Some(id) = id
            && let Err(error) = self.store.delete(id, |_| Ok(())).await
        {
            tracing::error!(?link, %error, "a fixed link added before a failure stays saved");
        }
        let _ = self.manager.remove_link(link).await;
    }

    /// The names to confirm, joined, when removing `link` strands a vehicle the guard refuses.
    fn unconfirmed(&self, link: LinkId, statuses: &[LinkStatus]) -> Option<String> {
        let refused = self.refused(
            &BTreeSet::from([link]),
            statuses,
            GuardSite::LinkRemoveSoleRoute,
        );
        if refused.is_empty() {
            return None;
        }
        Some(
            refused
                .into_keys()
                .map(|sysid| (self.names)(sysid))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }

    /// The vehicles that removing `gone` strands and `site` refuses, with why. A vehicle is
    /// stranded when a link in `gone` hears it, is its route, or was its route when it went
    /// quiet, and no other link both hears it and may carry its commands. A vehicle whose kept
    /// board no link can reach (`Restricted` with no `routable` link) counts as armed state
    /// unknown.
    fn refused(
        &self,
        gone: &BTreeSet<LinkId>,
        statuses: &[LinkStatus],
        site: GuardSite,
    ) -> BTreeMap<Sysid, BlockReason> {
        let elsewhere: BTreeSet<Sysid> = statuses
            .iter()
            .filter(|status| !gone.contains(&status.id))
            .flat_map(|status| {
                status
                    .vehicles
                    .iter()
                    .filter(|sysid| !status.restricted.contains(sysid))
                    .copied()
            })
            .collect();
        let heard_here = statuses
            .iter()
            .filter(|status| gone.contains(&status.id))
            .flat_map(|status| status.vehicles.iter().copied());
        let vehicles = self.manager.vehicle_links().borrow().clone();
        let stranded: BTreeSet<Sysid> = vehicles
            .iter()
            .filter(|(_, vehicle)| routed_on(vehicle.link).is_some_and(|link| gone.contains(&link)))
            .map(|(sysid, _)| *sysid)
            .chain(heard_here)
            .filter(|sysid| !elsewhere.contains(sysid))
            .collect();
        let Some(scope) = SysidSet::new(stranded.iter().copied()) else {
            return BTreeMap::new();
        };
        let mut refused: BTreeMap<Sysid, BlockReason> = stranded
            .iter()
            .copied()
            .filter(|sysid| {
                matches!(
                    vehicles.get(sysid).map(|vehicle| &vehicle.identity),
                    Some(IdentityState::Restricted { routable, .. }) if routable.is_empty()
                )
            })
            .map(|sysid| (sysid, BlockReason::ArmedUnknown))
            .collect();
        if let GuardDecision::Blocked(blockers) =
            self.guard.check(site, &GuardScope::Vehicles(scope))
        {
            refused.extend(
                blockers
                    .iter()
                    .map(|blocker| (blocker.sysid, blocker.reason)),
            );
        }
        refused
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<LinkId, SavedLinkId>> {
        self.saved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The link a vehicle's commands take, or took when its route was lost.
fn routed_on(state: LinkState) -> Option<LinkId> {
    match state {
        LinkState::NeverSeen => None,
        LinkState::Alive { route, .. } => Some(route.link),
        LinkState::Lost { last_route, .. } => Some(last_route.link),
    }
}
