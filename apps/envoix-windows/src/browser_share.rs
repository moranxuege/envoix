//! One temporary share per open window. The window owns both cancellation
//! channels, including while its selection is still being enumerated.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::time::SystemTime;

use envoix_client::web_share::{WebShare, private_addresses};
use envoix_qr::render_qr_luma;
use tokio::sync::oneshot;

use crate::controller::{ControllerCommand, RuntimeController};
use crate::presentation::{human_bytes, path_display_name};
use crate::theme::{ACCENT, DANGER, MUTED, WARNING};

const QR_POINTS: f32 = 224.0;

pub(crate) struct BrowserShareRequest {
    paths: Vec<PathBuf>,
    address: Ipv4Addr,
    ready: oneshot::Sender<io::Result<BrowserLink>>,
}

struct BrowserLink {
    url: String,
    expires: SystemTime,
    file_count: u32,
    total_bytes: u64,
    stop: oneshot::Sender<()>,
}

impl BrowserShareRequest {
    pub(crate) async fn serve(mut self) {
        let listen = SocketAddrV4::new(self.address, 0);
        let share = tokio::select! {
            biased;
            _ = self.ready.closed() => return,
            result = WebShare::bind_paths(self.paths, listen) => match result {
                Ok(share) => share,
                Err(error) => {
                    let _ = self.ready.send(Err(error));
                    return;
                }
            },
        };
        let (stop, stopped) = oneshot::channel();
        let link = BrowserLink {
            url: share.url(),
            expires: share.expires_at(),
            file_count: share.totals().file_count,
            total_bytes: share.totals().total_plaintext_bytes,
            stop,
        };
        if self.ready.send(Ok(link)).is_ok() {
            tokio::select! {
                biased;
                _ = stopped => {},
                _ = share.serve() => {},
            }
        }
    }
}

enum Phase {
    Selecting,
    Preparing(oneshot::Receiver<io::Result<BrowserLink>>),
    Sharing(BrowserLink, Option<egui::TextureHandle>),
    Ended,
    Failed,
}

pub(crate) struct BrowserShareWindow {
    paths: Vec<PathBuf>,
    addresses: Vec<Ipv4Addr>,
    selected: Option<Ipv4Addr>,
    phase: Phase,
}

impl BrowserShareWindow {
    pub(crate) fn new() -> Self {
        let mut window = Self {
            paths: Vec::new(),
            addresses: Vec::new(),
            selected: None,
            phase: Phase::Selecting,
        };
        window.refresh_addresses();
        window
    }

    fn refresh_addresses(&mut self) {
        self.addresses = private_addresses().unwrap_or_default();
        self.selected = match self.addresses.as_slice() {
            [address] => Some(*address),
            _ => self
                .selected
                .filter(|address| self.addresses.contains(address)),
        };
    }

    fn start(&mut self, controller: &RuntimeController) {
        let Some(address) = self.selected else { return };
        if self.paths.is_empty() || matches!(self.phase, Phase::Sharing(..) | Phase::Preparing(_)) {
            return;
        }
        let (ready, pending) = oneshot::channel();
        let request = BrowserShareRequest {
            address,
            paths: self.paths.clone(),
            ready,
        };
        self.phase = match controller.send(ControllerCommand::BrowserShare(request)) {
            Ok(()) => Phase::Preparing(pending),
            Err(_) => Phase::Failed,
        };
    }

    fn poll(&mut self, context: &egui::Context) {
        match &mut self.phase {
            Phase::Preparing(pending) => {
                self.phase = match pending.try_recv() {
                    Err(oneshot::error::TryRecvError::Empty) => return,
                    Ok(Ok(link)) => {
                        let qr = render_qr_luma(&link.url).map(|(side, pixels)| {
                            context.load_texture(
                                "browser-share-qr",
                                egui::ColorImage::from_gray([side, side], &pixels),
                                egui::TextureOptions::NEAREST,
                            )
                        });
                        Phase::Sharing(link, qr)
                    }
                    _ => Phase::Failed,
                };
            }
            Phase::Sharing(link, _) if link.stop.is_closed() => {
                self.phase = if SystemTime::now() < link.expires {
                    Phase::Failed
                } else {
                    Phase::Ended
                };
            }
            _ => {}
        }
    }

    pub(crate) fn show(
        &mut self,
        context: &egui::Context,
        controller: &RuntimeController,
        picker: fn(&mut egui::Ui, &mut Vec<PathBuf>),
    ) -> bool {
        self.poll(context);
        let mut open = true;
        egui::Window::new("通过浏览器分享")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .vscroll(true)
            .show(context, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                match &self.phase {
                    Phase::Preparing(_) => {
                        ui.spinner();
                        ui.label("正在整理文件清单…");
                        if ui.button("取消").clicked() {
                            self.phase = Phase::Selecting;
                        }
                    }
                    Phase::Sharing(link, qr) => {
                        if show_link(ui, link, qr.as_ref()) {
                            self.phase = Phase::Ended;
                        }
                    }
                    _ => self.setup(ui, controller, picker),
                }
            });
        open
    }

    fn setup(
        &mut self,
        ui: &mut egui::Ui,
        controller: &RuntimeController,
        picker: fn(&mut egui::Ui, &mut Vec<PathBuf>),
    ) {
        if matches!(self.phase, Phase::Failed) {
            ui.colored_label(DANGER, "无法继续分享。请检查文件和网络地址后重试。");
        } else if matches!(self.phase, Phase::Ended) {
            ui.colored_label(MUTED, "分享已结束，原链接已失效。");
        }
        ui.colored_label(
            WARNING,
            "知道链接的人都能下载所选文件。HTTP 传输未加密，请仅在可信局域网内使用。",
        );
        picker(ui, &mut self.paths);
        if !self.paths.is_empty() {
            let height = ui.spacing().interact_size.y;
            let mut removed = None;
            egui::ScrollArea::vertical()
                .max_height(4.0 * (height + ui.spacing().item_spacing.y))
                .show_rows(ui, height, self.paths.len(), |ui, rows| {
                    for index in rows {
                        let path = &self.paths[index];
                        ui.horizontal(|ui| {
                            if ui.small_button("移除").clicked() {
                                removed = Some(index);
                            }
                            ui.add(egui::Label::new(path_display_name(path)).truncate())
                                .on_hover_text(path.display().to_string());
                        });
                    }
                });
            if let Some(index) = removed {
                self.paths.remove(index);
            }
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("本机 IPv4 地址");
            if ui.small_button("刷新地址").clicked() {
                self.refresh_addresses();
            }
        });
        if self.addresses.is_empty() {
            ui.colored_label(MUTED, "未找到私有 IPv4 地址。请连接局域网后刷新。");
        }
        for address in &self.addresses {
            ui.radio_value(&mut self.selected, Some(*address), address.to_string());
        }
        let enabled = self.selected.is_some() && !self.paths.is_empty();
        if ui
            .add_enabled(
                enabled,
                egui::Button::new(
                    egui::RichText::new("创建下载链接")
                        .strong()
                        .color(egui::Color32::WHITE),
                )
                .fill(ACCENT)
                .min_size(egui::vec2(132.0, 42.0)),
            )
            .clicked()
        {
            self.start(controller);
        }
    }
}

fn show_link(ui: &mut egui::Ui, link: &BrowserLink, qr: Option<&egui::TextureHandle>) -> bool {
    ui.vertical_centered(|ui| {
        ui.strong(format!(
            "{} 个文件 · {}",
            link.file_count,
            human_bytes(link.total_bytes)
        ));
        if let Ok(remaining) = link.expires.duration_since(SystemTime::now()) {
            ui.label("请在同一网络下扫码或打开链接。");
            if let Some(texture) = qr {
                // Keep each module an integer number of physical pixels at any Windows DPI.
                let pixels = ui.ctx().pixels_per_point();
                let modules = texture.size()[0] as f32;
                let scale = (QR_POINTS * pixels / modules).floor().max(1.0);
                ui.image((texture.id(), egui::Vec2::splat(modules * scale / pixels)));
            }
            ui.monospace(&link.url);
            if ui.button("复制链接").clicked() {
                ui.ctx().copy_text(link.url.clone());
            }
            let seconds = remaining.as_secs();
            ui.colored_label(
                MUTED,
                format!("还可在 {:02}:{:02} 内发起下载", seconds / 60, seconds % 60),
            );
        } else {
            ui.label("链接已过期。保持窗口打开，已开始的下载可以继续。");
        }
        ui.colored_label(MUTED, "关闭分享窗口会中断所有下载。");
        ui.button(egui::RichText::new("停止分享").color(DANGER))
            .clicked()
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn share_window_is_independent_of_the_engine_and_owns_its_listener() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("note.txt");
        let ctx = egui::Context::default();
        let controller = RuntimeController::start_with(ctx.clone(), || {
            panic!("browser sharing must not open an Engine or credential store")
        });
        let mut window = BrowserShareWindow::new();
        window.selected = Some(Ipv4Addr::LOCALHOST);
        window.paths.push(file.clone());
        window.start(&controller);
        wait_until(|| {
            window.poll(&ctx);
            matches!(window.phase, Phase::Failed)
        });
        std::fs::write(&file, b"first").unwrap();
        // Abandon one request in flight. It cannot publish into the next window state.
        window.start(&controller);
        window.phase = Phase::Selecting;
        window.start(&controller);
        wait_until(|| {
            window.poll(&ctx);
            matches!(window.phase, Phase::Sharing(..))
        });
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(window.show(ui.ctx(), &controller, |_, _| panic!("draft must be locked")));
        });
        let Phase::Sharing(link, Some(texture)) = &window.phase else {
            panic!("expected a live preview");
        };
        assert_eq!(link.file_count, 1);
        assert_eq!(link.total_bytes, 5);
        assert_eq!(texture.size()[0], texture.size()[1]);
        let (address, path) = link
            .url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let mut socket = TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            socket,
            "GET /{path}/d/0 HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 ") && response.ends_with("first"));
        let address = address.to_owned();
        drop(window);
        wait_until(|| TcpStream::connect(&address).is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"first");
    }
}
