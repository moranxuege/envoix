use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use envoix_client::product::{default_agent_control_endpoint, default_agent_state_directory};
use envoix_client::{DEFAULT_RELAY_URL, DEFAULT_RENDEZVOUS_BROKER};
use envoix_runtime::{
    AgentHost, AgentHostConfiguration, AgentHostLifecycleState, desktop_client, read_agent_settings,
};

#[derive(Debug, Parser)]
#[command(
    name = "envoix-agent",
    version,
    about = "Persistent Envoix receiver and local Inbox service"
)]
struct Cli {
    /// Managed Agent settings written by `envoix agent install`.
    #[arg(long)]
    settings: Option<PathBuf>,
    /// Product metadata, protected credentials, and transfer state.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Directory where completed incoming roots are saved.
    #[arg(long)]
    inbox: Option<PathBuf>,
    /// Unix socket or Windows Named Pipe used by local controllers.
    #[arg(long, visible_aliases = ["socket", "pipe"])]
    control_endpoint: Option<PathBuf>,
    /// Human-readable name for this Agent host.
    #[arg(long)]
    device_name: Option<String>,
    /// Rendezvous broker; overrides the managed settings file.
    #[arg(long)]
    broker: Option<String>,
    /// Relay URL; overrides managed settings. Use `none` to disable it.
    #[arg(long)]
    relay: Option<String>,
    /// Optional transport-only runtime TOML.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Increase logging verbosity.
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,
}

pub async fn run_cli() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);
    let settings = cli
        .settings
        .as_deref()
        .map(read_agent_settings)
        .transpose()?;
    let state_directory = match cli.state_dir {
        Some(path) => path,
        None => default_agent_state_directory()?,
    };
    let inbox_directory = cli
        .inbox
        .or_else(|| {
            settings
                .as_ref()
                .map(|settings| settings.inbox_directory.clone())
        })
        .unwrap_or_else(|| state_directory.join("inbox"));
    let device_name = cli
        .device_name
        .or_else(|| {
            settings
                .as_ref()
                .map(|settings| settings.device_name.clone())
        })
        .unwrap_or_else(|| "WSL".into());
    let control_endpoint = cli
        .control_endpoint
        .map(Ok)
        .unwrap_or_else(default_agent_control_endpoint)?;
    let broker = cli
        .broker
        .or_else(|| settings.as_ref().map(|settings| settings.broker.clone()))
        .unwrap_or_else(|| DEFAULT_RENDEZVOUS_BROKER.to_string());
    let relay = match cli.relay {
        Some(value) => parse_relay_override(&value),
        None => settings
            .as_ref()
            .map(|settings| settings.relay.clone())
            .unwrap_or_else(|| Some(DEFAULT_RELAY_URL.to_string())),
    };

    let client = desktop_client(cli.config.as_deref())?;
    let host = AgentHost::with_desktop_vault(
        AgentHostConfiguration {
            state_directory,
            inbox_directory,
            control_endpoint,
            device_name,
            broker,
            relay,
        },
        client,
    );
    let mut lifecycle = host.lifecycle_handle();
    let shutdown = host.shutdown_handle();
    let running = host.run();
    tokio::pin!(running);
    let termination = termination_signal();
    tokio::pin!(termination);
    let mut readiness_reported = false;
    loop {
        tokio::select! {
            result = &mut running => return result.map_err(Into::into),
            state = lifecycle.changed(), if !readiness_reported => {
                match state {
                    Some(AgentHostLifecycleState::Ready) => {
                        if let Err(error) = notify_service_manager_ready() {
                            shutdown.shutdown();
                            let _ = running.await;
                            return Err(error);
                        }
                        readiness_reported = true;
                    }
                    Some(AgentHostLifecycleState::Failed { .. } | AgentHostLifecycleState::Stopped) | None => {
                        readiness_reported = true;
                    }
                    Some(AgentHostLifecycleState::Starting | AgentHostLifecycleState::Stopping) => {}
                }
            }
            signal = &mut termination => {
                shutdown.shutdown();
                return match signal {
                    Ok(()) => {
                        tracing::info!("shutting down");
                        running.await.map_err(Into::into)
                    }
                    Err(error) => {
                        let _ = running.await;
                        Err(error.into())
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
const SYSTEMD_READY_NOTIFICATION: &[u8] = b"READY=1";

#[cfg(target_os = "linux")]
fn notify_service_manager_ready() -> Result<()> {
    let Some(socket) = std::env::var_os("NOTIFY_SOCKET").filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    send_service_manager_notification(&socket, SYSTEMD_READY_NOTIFICATION)
        .context("notify the service manager that Envoix Agent is ready")
}

#[cfg(target_os = "linux")]
fn send_service_manager_notification(socket: &std::ffi::OsStr, message: &[u8]) -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    if message.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service-manager notification must not be empty",
        ));
    }
    let socket_bytes = socket.as_bytes();
    let address = match socket_bytes.first() {
        Some(b'@') if socket_bytes.len() > 1 => SocketAddr::from_abstract_name(&socket_bytes[1..])?,
        Some(b'@') => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "abstract NOTIFY_SOCKET name must not be empty",
            ));
        }
        Some(_) => SocketAddr::from_pathname(Path::new(socket))?,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "NOTIFY_SOCKET must not be empty",
            ));
        }
    };
    let datagram = UnixDatagram::unbound()?;
    let sent = datagram.send_to_addr(message, &address)?;
    if sent != message.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "service-manager notification was truncated",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn notify_service_manager_ready() -> Result<()> {
    Ok(())
}

fn parse_relay_override(value: &str) -> Option<String> {
    match value.trim() {
        "" | "none" | "off" => None,
        value => Some(value.to_string()),
    }
}

fn init_tracing(verbosity: u8) {
    use tracing_subscriber::EnvFilter;
    let default = match verbosity {
        0 => "envoix_agent=info,envoix_runtime=info,warn",
        1 => "envoix_agent=debug,envoix=debug,warn",
        _ => "envoix_agent=trace,envoix=trace,iroh=debug,warn",
    };
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| default.into()))
        .with_target(false)
        .init();
}

#[cfg(unix)]
async fn termination_signal() -> io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(windows)]
async fn termination_signal() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_flags_keep_their_legacy_names_and_overrides() {
        for alias in ["--control-endpoint", "--pipe", "--socket"] {
            let cli =
                Cli::try_parse_from(["envoix-agent", alias, "endpoint", "--relay", "none", "-vv"])
                    .unwrap();
            assert_eq!(cli.control_endpoint, Some(PathBuf::from("endpoint")));
            assert_eq!(cli.verbose, 2);
            assert_eq!(parse_relay_override(cli.relay.as_deref().unwrap()), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn service_manager_notification_reaches_a_path_socket() {
        use std::os::unix::net::UnixDatagram;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("notify.sock");
        let receiver = UnixDatagram::bind(&socket).unwrap();

        send_service_manager_notification(socket.as_os_str(), SYSTEMD_READY_NOTIFICATION).unwrap();

        let mut message = [0_u8; 32];
        let received = receiver.recv(&mut message).unwrap();
        assert_eq!(&message[..received], SYSTEMD_READY_NOTIFICATION);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn service_manager_notification_rejects_empty_inputs() {
        assert!(send_service_manager_notification(std::ffi::OsStr::new(""), b"ready").is_err());
        assert!(send_service_manager_notification(std::ffi::OsStr::new("@"), b"ready").is_err());
        assert!(
            send_service_manager_notification(std::ffi::OsStr::new("/tmp/notify"), b"").is_err()
        );
    }
}
