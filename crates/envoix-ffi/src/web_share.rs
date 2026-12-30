//! A foreground-only, read-only browser share. Neither the link nor the
//! listener belongs to the application Engine or the durable transfer queue.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use envoix_client::web_share::WebShare;
use tokio::task::JoinHandle;

use crate::{EnvoixError, FfiTransferJobV2, ffi_runtime, op_err, spawn_on_ffi_runtime};

/// Offer concrete private IPv4 addresses. Choosing one is a user action,
/// especially on devices with both a VPN and a Wi-Fi connection.
#[uniffi::export]
pub fn web_share_addresses() -> Result<Vec<String>, EnvoixError> {
    Ok(if_addrs::get_if_addrs()
        .map_err(op_err)?
        .into_iter()
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) if ip.is_private() => Some(ip),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|ip| ip.to_string())
        .collect())
}

#[derive(uniffi::Object)]
pub struct FfiWebShareV2 {
    url: String,
    expires_unix_ms: u64,
    task: JoinHandle<()>,
}

#[uniffi::export]
impl FfiWebShareV2 {
    /// Bearer URL. Never persist it or include it in diagnostics.
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// New requests expire here. Existing downloads may still be running.
    pub fn expires_unix_ms(&self) -> u64 {
        self.expires_unix_ms
    }

    pub fn is_running(&self) -> bool {
        !self.task.is_finished()
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for FfiWebShareV2 {
    fn drop(&mut self) {
        self.stop();
    }
}

#[uniffi::export]
pub async fn start_web_share_v2(
    job: Arc<FfiTransferJobV2>,
    bind_address: String,
) -> Result<Arc<FfiWebShareV2>, EnvoixError> {
    let ip = bind_address.parse::<Ipv4Addr>().map_err(op_err)?;
    // Keep manifest validation off the UI executor. If the host abandons
    // startup, a bound but unclaimed listener never starts serving requests.
    let share = spawn_on_ffi_runtime(async move {
        let selection = job.seal_browser_selection().await?;
        WebShare::bind(selection, SocketAddrV4::new(ip, 0))
            .await
            .map_err(op_err)
    })
    .await?;
    let expires_unix_ms = share
        .expires_at()
        .duration_since(UNIX_EPOCH)
        .map_err(op_err)?
        .as_millis();
    let expires_unix_ms = u64::try_from(expires_unix_ms).map_err(op_err)?;
    let url = share.url();
    let task = ffi_runtime().spawn(async move {
        if let Err(error) = share.serve().await {
            tracing::warn!(kind = ?error.kind(), "browser share stopped unexpectedly");
        }
    });
    Ok(Arc::new(FfiWebShareV2 {
        url,
        expires_unix_ms,
        task,
    }))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::{FfiCompressionPolicyV2, create_transfer_job_v2, restore_transfer_job_v2};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    const LOCAL: &str = "127.0.0.1";

    async fn assert_closed(address: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while TcpStream::connect(address).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("released share must close its listener");
    }

    #[test]
    fn explicit_foreground_share_leaves_the_native_draft_editable_and_revokes_on_release() {
        let info = crate::envoix_core_info();
        assert_eq!(info.ffi_api_version, 31);
        assert!(
            info.capabilities
                .iter()
                .any(|c| c == "foreground_web_share_v1")
        );
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("jobs").to_string_lossy().into_owned();
        let source = dir.path().join("note.txt");
        std::fs::write(&source, b"shared note").unwrap();
        ffi_runtime().block_on(async {
            let job = create_transfer_job_v2(store.clone(), FfiCompressionPolicyV2::Never)
                .await
                .unwrap();
            let start = |ip: &str| start_web_share_v2(job.clone(), ip.into());
            assert!(start(LOCAL).await.is_err());
            let draft = job
                .add_local_paths(vec![source.to_string_lossy().into_owned()])
                .await
                .unwrap();
            for invalid in ["", "localhost", "0.0.0.0", "8.8.8.8", "::1"] {
                assert!(start(invalid).await.is_err());
            }

            let share = start(LOCAL).await.unwrap();
            assert!(share.is_running());
            assert!(
                UNIX_EPOCH + Duration::from_millis(share.expires_unix_ms()) > SystemTime::now()
            );
            let url = share.url();
            let (address, path) = url
                .strip_prefix("http://")
                .unwrap()
                .split_once('/')
                .unwrap();
            let mut socket = TcpStream::connect(address).await.unwrap();
            let request =
                format!("GET /{path}/d/0 HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "));
            assert!(response.ends_with("shared note"));
            assert_eq!(job.snapshot().await, draft);
            let restored = restore_transfer_job_v2(store.clone(), draft.job_id.clone())
                .await
                .unwrap();
            assert_eq!(restored.snapshot().await, draft);

            share.stop();
            share.stop();
            assert_closed(address).await;
            let reopened = start(LOCAL).await.unwrap();
            let next = reopened.url();
            let (new_address, new_path) = next
                .strip_prefix("http://")
                .unwrap()
                .split_once('/')
                .unwrap();
            assert!(new_path != path);
            drop(reopened);
            assert_closed(new_address).await;

            job.seal_for_send().await.unwrap();
            assert!(start(LOCAL).await.is_err());
            let canceled = create_transfer_job_v2(store, FfiCompressionPolicyV2::Never)
                .await
                .unwrap();
            canceled
                .add_local_paths(vec![source.to_string_lossy().into_owned()])
                .await
                .unwrap();
            canceled.cancel_job().await.unwrap();
            assert!(start_web_share_v2(canceled, LOCAL.into()).await.is_err());
        });
    }
}
