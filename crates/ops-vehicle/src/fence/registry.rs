//! The fence registry: the table, and the [`Fences`] every vehicle actor watches.
//!
//! Every write commits to the table and then rereads the whole table, so what the actors judge
//! by is always exactly what is stored. Writes take turns. Until the table has been read, and
//! whenever a reread fails, the registry is unread and every fenced move is `geofence_unknown`;
//! a failed read is retried until it succeeds.

use std::sync::Arc;
use std::time::Duration;

use ops_api::FenceName;
use simi_store::rusqlite::{self, Transaction};
use simi_store::{Store, StoreError};
use tokio::sync::{Mutex, watch};

use super::store::{FenceStore, LoadError};
use super::{Fence, Fences};

pub use super::store::FenceDraft;

/// How long the registry waits before reading the table again after a failed read.
pub const RETRY_EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub struct FenceWrite {
    pub fence: Arc<Fence>,
}

#[derive(Debug)]
pub enum FenceWriteError {
    UnknownFence,
    Store(StoreError),
    /// The write committed, but the table could not be read back, so the registry is unread
    /// until a retry succeeds.
    Reload,
}

#[derive(Clone)]
pub struct FenceRegistry {
    inner: Arc<Inner>,
}

struct Inner {
    store: FenceStore,
    fences: watch::Sender<Fences>,
    turn: Mutex<()>,
}

impl FenceRegistry {
    /// Starts unread and reads the table in the background. `store` must have
    /// [`super::MIGRATIONS`] applied.
    pub fn open(store: Store) -> Self {
        let registry = Self {
            inner: Arc::new(Inner {
                store: FenceStore::new(store),
                fences: watch::Sender::new(Fences::NotLoaded),
                turn: Mutex::new(()),
            }),
        };
        tokio::spawn(registry.clone().read_until_loaded());
        registry
    }

    pub fn subscribe(&self) -> watch::Receiver<Fences> {
        self.inner.fences.subscribe()
    }

    pub fn current(&self) -> Fences {
        self.inner.fences.borrow().clone()
    }

    /// Writes the fence and runs `also` with its new revision in the same transaction.
    pub async fn put<F>(
        &self,
        draft: FenceDraft,
        updated_by: String,
        also: F,
    ) -> Result<FenceWrite, FenceWriteError>
    where
        F: FnOnce(&Transaction<'_>, u64) -> rusqlite::Result<()> + Send + 'static,
    {
        let name = draft.name.clone();
        let _turn = self.inner.turn.lock().await;
        self.inner
            .store
            .put(draft, updated_by, also)
            .await
            .map_err(FenceWriteError::Store)?;
        match self.reread().await {
            Fences::Loaded(set) => set
                .get(&name)
                .map(|fence| FenceWrite {
                    fence: Arc::clone(fence),
                })
                .ok_or(FenceWriteError::Reload),
            Fences::NotLoaded => Err(FenceWriteError::Reload),
        }
    }

    /// Deletes the fence and runs `also` in the same transaction.
    pub async fn delete<F>(&self, name: FenceName, also: F) -> Result<(), FenceWriteError>
    where
        F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
    {
        let _turn = self.inner.turn.lock().await;
        let deleted = self
            .inner
            .store
            .delete(name, also)
            .await
            .map_err(FenceWriteError::Store)?;
        if !deleted {
            return Err(FenceWriteError::UnknownFence);
        }
        match self.reread().await {
            Fences::Loaded(_) => Ok(()),
            Fences::NotLoaded => Err(FenceWriteError::Reload),
        }
    }

    /// Reads the table and publishes the result. Call with the turn held.
    async fn reread(&self) -> Fences {
        let fences = match self.inner.store.load().await {
            Ok(set) => Fences::Loaded(Arc::new(set)),
            Err(error) => {
                log_load_failure(&error);
                tokio::spawn(self.clone().read_until_loaded());
                Fences::NotLoaded
            }
        };
        self.inner.fences.send_replace(fences.clone());
        fences
    }

    async fn read_until_loaded(self) {
        loop {
            {
                let _turn = self.inner.turn.lock().await;
                if matches!(*self.inner.fences.borrow(), Fences::Loaded(_)) {
                    return;
                }
                match self.inner.store.load().await {
                    Ok(set) => {
                        self.inner
                            .fences
                            .send_replace(Fences::Loaded(Arc::new(set)));
                        return;
                    }
                    Err(error) => log_load_failure(&error),
                }
            }
            tokio::time::sleep(RETRY_EVERY).await;
        }
    }
}

fn log_load_failure(error: &LoadError) {
    tracing::error!(%error, "fence registry unread; fenced moves are refused as geofence_unknown");
}
