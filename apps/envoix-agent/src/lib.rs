//! Application-owned runtime and standalone desktop Agent host.

#[cfg(any(unix, windows))]
#[path = "unix_agent.rs"]
mod agent;

#[cfg(any(unix, windows))]
pub use agent::{
    AgentHost, AgentHostConfiguration, AgentHostError, AgentHostErrorCode, AgentHostFailure,
    AgentHostLifecycleHandle, AgentHostLifecycleState, AgentShutdownHandle, EnvoixRuntime, run_cli,
};
