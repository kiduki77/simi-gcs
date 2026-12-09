//! The assistant as this server runs it. The provider CLIs run in the operator's desktop shell
//! (G7-04), which this server cannot reach yet, so every provider says so: its state is unknown
//! and a turn finds no provider. Nothing pretends a provider is usable.

use std::sync::Arc;
use std::time::SystemTime;

use assistant::{
    Assistant, BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;

struct ShellNotConnected;

impl Provider for ShellNotConnected {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::Unreachable })
    }

    fn answer<'a>(
        &'a self,
        _: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(async { Err(ProviderFailure::Unreachable) })
    }
}

pub fn assistant(store: Store, secrets: Secrets) -> Assistant {
    let shell: Arc<dyn Provider> = Arc::new(ShellNotConnected);
    Assistant::new(
        store,
        secrets,
        Providers {
            claude_code: Arc::clone(&shell),
            codex: shell,
        },
        Arc::new(SystemTime::now),
    )
}
