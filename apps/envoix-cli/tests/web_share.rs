use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(15);

struct Foreground(Child);

impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn share_publishes_a_ready_url_without_an_agent_and_revokes_it_on_exit() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("report.txt");
    std::fs::write(&file, b"example").unwrap();
    let mut command = Foreground(
        Command::new(env!("CARGO_BIN_EXE_envoix"))
            .args([
                "--json",
                "--agent-endpoint",
                "unused",
                "share",
                "--bind",
                "127.0.0.1",
            ])
            .arg(&file)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = command.0.stdout.take().unwrap();
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(BufReader::new(stdout).lines().next());
    });
    let line = recv
        .recv_timeout(TIMEOUT)
        .unwrap()
        .expect("ready event")
        .unwrap();
    let ready: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ready["kind"], "web_share_ready");
    assert_eq!(ready["file_count"], 1);
    assert_eq!(ready["total_bytes"], 7);
    assert_eq!(ready["expires_in_seconds"], 15 * 60);
    let url = ready["url"].as_str().unwrap();
    let (authority, token) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/s/")
        .unwrap();
    let address: SocketAddr = authority.parse().unwrap();
    assert!(address.ip().is_loopback());
    let mut socket = TcpStream::connect_timeout(&address, TIMEOUT).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(
        socket,
        "GET /s/{token}/d/0 HTTP/1.1\r\nHost: {authority}\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("\r\n\r\nexample"));
    drop(command);
    assert!(TcpStream::connect_timeout(&address, TIMEOUT).is_err());
}
