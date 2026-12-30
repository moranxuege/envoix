//! In-process desktop runtime. A caller can opt into a local control endpoint
//! by running an `AgentHost` instead of opening an `EnvoixRuntime`.

#[cfg(any(unix, windows))]
mod runtime;

#[cfg(any(unix, windows))]
pub use runtime::{
    AgentHost, AgentHostConfiguration, AgentHostError, AgentHostErrorCode, AgentHostFailure,
    AgentHostLifecycleHandle, AgentHostLifecycleState, AgentShutdownHandle, EnvoixRuntime,
    desktop_client, read_agent_settings,
};
