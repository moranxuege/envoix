use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use envoix_client::model::Transfer;
use envoix_client::product::default_agent_state_directory;
use envoix_client::product::{
    AgentDiagnostics, AgentOfferDecision, AgentPairingInput, AgentPendingOffer, AgentRequest,
    AgentResponse, AgentStatus, AgentTransferPath, AgentTransferTelemetry, DeviceSummary,
    InboxItem,
};
use envoix_runtime::{AgentHostErrorCode, EnvoixRuntime};
use tokio::sync::{mpsc, oneshot};

const DASHBOARD_INBOX_LIMIT: usize = 50;
const DEFAULT_WINDOWS_DEVICE_NAME: &str = "Envoix Windows";

#[derive(Clone, Debug)]
pub(crate) struct Dashboard {
    pub status: AgentStatus,
    pub diagnostics: AgentDiagnostics,
    pub devices: Vec<DeviceSummary>,
    pub transfers: Vec<Transfer>,
    pub active_paths: Vec<AgentTransferPath>,
    pub telemetry: Vec<AgentTransferTelemetry>,
    pub pending_offers: Vec<AgentPendingOffer>,
    pub inbox: Vec<InboxItem>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Operation {
    Pair,
    JoinPairing,
    CreateTransfer,
    ApproveOffer,
    RejectOffer,
    PauseTransfer,
    ResumeTransfer,
    RetryTransfer,
    CancelTransfer,
    RemoveTransfer,
    RevokeDevice,
    SetInboxDirectory,
}

pub(crate) enum ControllerCommand {
    BrowserShare(crate::browser_share::BrowserShareRequest),
    Refresh,
    Agent {
        operation: Operation,
        request: AgentRequest,
    },
}

pub(crate) enum ControllerEvent {
    Dashboard(Box<Result<Dashboard, String>>),
    Operation {
        operation: Operation,
        result: Result<AgentResponse, String>,
    },
}

pub(crate) struct RuntimeController {
    commands: mpsc::UnboundedSender<ControllerCommand>,
    events: Receiver<ControllerEvent>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl RuntimeController {
    pub fn start(context: egui::Context) -> Self {
        Self::start_with(context, open_runtime)
    }

    pub(super) fn start_with(
        context: egui::Context,
        open: impl Fn() -> Result<EnvoixRuntime, String> + Send + 'static,
    ) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (sender, events) = channel();
        let (stop, stopped) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("envoix-windows-runtime".to_owned())
            .spawn(move || run_worker(receiver, sender, context, stopped, open))
            .expect("start Envoix runtime worker");
        Self {
            commands,
            events,
            stop: Some(stop),
            worker: Some(worker),
        }
    }

    pub fn send(&self, command: ControllerCommand) -> Result<(), String> {
        self.commands
            .send(command)
            .map_err(|_| "传输引擎已经停止".to_owned())
    }

    pub fn try_event(&self) -> Option<ControllerEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for RuntimeController {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn open_runtime() -> Result<EnvoixRuntime, String> {
    let state = default_agent_state_directory().map_err(|error| error.to_string())?;
    let settings = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .ok_or("无法确定 Windows 用户配置目录")?
        .join("Envoix/config/agent.json");
    EnvoixRuntime::open_desktop(&state, &settings, DEFAULT_WINDOWS_DEVICE_NAME)
        .map_err(|error| match error.code() {
            AgentHostErrorCode::StateAlreadyOwned =>
                "数据目录正在使用。请退出其他 Envoix 窗口，或使用 envoix agent stop 停止旧版服务后重试。".into(),
            _ => format!("无法打开传输引擎：{error}"),
        })
}

fn ready_engine<'a>(
    engine: &'a mut Option<EnvoixRuntime>,
    open: &impl Fn() -> Result<EnvoixRuntime, String>,
) -> Result<&'a EnvoixRuntime, String> {
    match engine {
        Some(current) => Ok(current),
        None => Ok(engine.insert(open()?)),
    }
}

fn run_worker(
    mut commands: mpsc::UnboundedReceiver<ControllerCommand>,
    events: Sender<ControllerEvent>,
    context: egui::Context,
    stopped: oneshot::Receiver<()>,
    open: impl Fn() -> Result<EnvoixRuntime, String>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = events.send(ControllerEvent::Dashboard(Box::new(Err(format!(
                "无法启动传输引擎：{error}"
            )))));
            context.request_repaint();
            return;
        }
    };

    runtime.block_on(async {
        let mut engine = None;
        let process = async {
            while let Some(command) = commands.recv().await {
                let event = match command {
                    ControllerCommand::BrowserShare(request) => {
                        // Enumeration and HTTP I/O run on the window's existing runtime.
                        tokio::spawn(request.serve());
                        continue;
                    }
                    ControllerCommand::Refresh => {
                        let dashboard = match ready_engine(&mut engine, &open) {
                            Ok(current) => load_dashboard(current).await,
                            Err(error) => Err(error),
                        };
                        ControllerEvent::Dashboard(Box::new(dashboard))
                    }
                    ControllerCommand::Agent { operation, request } => {
                        let result = match ready_engine(&mut engine, &open) {
                            Ok(current) => Ok(current.call(request).await),
                            Err(error) => Err(error),
                        };
                        ControllerEvent::Operation { operation, result }
                    }
                };
                if events.send(event).is_err() {
                    break;
                }
                context.request_repaint();
            }
        };
        // Drive network tasks while the UI is idle and interrupt pending calls on quit.
        tokio::select! {
            biased;
            _ = stopped => {},
            _ = process => {},
        }
        if let Some(engine) = engine {
            engine.shutdown().await;
        }
    });
}

async fn load_dashboard(engine: &EnvoixRuntime) -> Result<Dashboard, String> {
    let snapshot = match engine
        .call(AgentRequest::Snapshot {
            inbox_limit: DASHBOARD_INBOX_LIMIT,
        })
        .await
    {
        AgentResponse::Snapshot { snapshot } => snapshot,
        response => return Err(unexpected_response("snapshot", &response)),
    };
    let devices = match engine.call(AgentRequest::ListDevices).await {
        AgentResponse::Devices { devices } => devices,
        response => return Err(unexpected_response("devices", &response)),
    };
    let transfers = match engine.call(AgentRequest::ListTransfers).await {
        AgentResponse::Transfers { transfers } => transfers,
        response => return Err(unexpected_response("transfers", &response)),
    };
    let diagnostics = match engine.call(AgentRequest::Diagnostics).await {
        AgentResponse::Diagnostics { diagnostics } => diagnostics,
        response => return Err(unexpected_response("diagnostics", &response)),
    };
    Ok(Dashboard {
        status: snapshot.status,
        diagnostics,
        devices,
        transfers,
        active_paths: snapshot.active_paths,
        telemetry: snapshot.telemetry,
        pending_offers: snapshot.pending_offers,
        inbox: snapshot.inbox,
    })
}

fn unexpected_response(operation: &str, response: &AgentResponse) -> String {
    match response {
        AgentResponse::Error { code, message } => {
            format!("传输引擎 {operation} 失败（{code}）：{message}")
        }
        _ => format!("传输引擎 {operation} 返回了不兼容的响应"),
    }
}

pub(crate) fn join_request(
    label: String,
    invitation: String,
    verification_code: String,
) -> AgentRequest {
    AgentRequest::JoinPairing {
        pairing: AgentPairingInput {
            label,
            invitation,
            verification_code,
        },
    }
}

pub(crate) fn offer_decision_request(
    offer_id: String,
    decision: AgentOfferDecision,
) -> AgentRequest {
    AgentRequest::DecidePendingOffer { offer_id, decision }
}

#[cfg(test)]
mod tests {
    use super::*;
    use envoix_client::product::AgentControlTransport;
    use std::time::Duration;

    #[test]
    fn window_owns_runtime_until_quit_and_can_retry_after_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        let start = || {
            let state = state.clone();
            RuntimeController::start_with(egui::Context::default(), move || {
                EnvoixRuntime::open_desktop(&state, &state.join("config/agent.json"), "test")
                    .map_err(|error| format!("{:?}", error.code()))
            })
        };
        let refresh = |controller: &RuntimeController| {
            controller.send(ControllerCommand::Refresh).unwrap();
            let ControllerEvent::Dashboard(result) = controller
                .events
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
            else {
                panic!("expected dashboard");
            };
            *result
        };
        let first = start();
        let dashboard = refresh(&first).unwrap();
        assert_eq!(
            dashboard.diagnostics.control_transport,
            AgentControlTransport::InProcess
        );
        assert_eq!(dashboard.status.pid, std::process::id());
        let second = start();
        assert_eq!(refresh(&second).unwrap_err(), "StateAlreadyOwned");
        let inbox = directory.path().join("alternate");
        first
            .send(ControllerCommand::Agent {
                operation: Operation::SetInboxDirectory,
                request: AgentRequest::SetInboxDirectory {
                    path: inbox.clone(),
                },
            })
            .unwrap();
        assert!(matches!(
            first.events.recv_timeout(Duration::from_secs(5)).unwrap(),
            ControllerEvent::Operation {
                result: Ok(AgentResponse::PreferencesUpdated { .. }),
                ..
            }
        ));
        drop(first);
        assert_eq!(
            refresh(&second).unwrap().status.inbox_directory,
            inbox.canonicalize().unwrap().display().to_string()
        );
    }
}
