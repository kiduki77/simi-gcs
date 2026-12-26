//! The desktop shell: it runs in the operator's Windows session, starts the `SimiGCS` service,
//! lives in the tray, and serves the assistant bridge pipe through which the GCS server reaches
//! the operator's own `claude` and `codex` CLIs.

pub mod account;
pub mod codex_catalog;
pub mod lifecycle;
pub mod locator;
pub mod pipe;
pub mod quit;
pub mod runner;
pub mod services;
#[cfg(windows)]
pub mod tray;
