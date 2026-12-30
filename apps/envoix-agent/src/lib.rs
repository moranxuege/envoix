//! Standalone desktop service and compatibility exports for existing host callers.

#[cfg(any(unix, windows))]
mod cli;

#[cfg(any(unix, windows))]
pub use cli::run_cli;
#[cfg(any(unix, windows))]
pub use envoix_runtime::{
    AgentHost, AgentHostConfiguration, AgentHostError, AgentHostErrorCode, AgentHostFailure,
    AgentHostLifecycleHandle, AgentHostLifecycleState, AgentShutdownHandle, EnvoixRuntime,
};
