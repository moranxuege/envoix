use super::*;
use crate::api::CompressionPolicyV2;
use std::path::Path;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn sealed(path: &Path) -> CanonicalTransferJob {
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(path.to_owned()).await.unwrap();
    job.prepare_all().await.unwrap();
    job.seal_for_send().unwrap();
    job
}

async fn fetch(address: SocketAddrV4, request: &str) -> (String, Vec<u8>) {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    let blank = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let headers = String::from_utf8(bytes[..blank].to_vec()).unwrap();
    (headers, bytes[blank + 4..].to_vec())
}

async fn get(address: SocketAddrV4, path: &str, extra: &str) -> (String, Vec<u8>) {
    fetch(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n{extra}\r\n"),
    )
    .await
}

#[tokio::test]
async fn browser_downloads_are_independent_and_support_resume() {
    let temp = tempfile::tempdir().unwrap();
    let name = "测试 & photos.txt";
    let path = temp.path().join(name);
    let data = (0..3 * STREAM_CHUNK).map(|i| i as u8).collect::<Vec<_>>();
    fs::write(&path, &data).await.unwrap();
    let share = WebShare::bind(
        sealed(&path).await,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    )
    .await
    .unwrap();
    let address = share.address;
    let prefix = share.state.prefix.clone();
    assert_eq!(share.url(), format!("http://{address}{prefix}"));
    let download = format!("{prefix}/d/0");
    let server = tokio::spawn(share.serve());
    let (headers, body) = get(address, &prefix, "").await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers.contains("referrer-policy: no-referrer"));
    assert!(headers.contains("cache-control: no-store"));
    assert!(headers.contains("content-security-policy: default-src 'none'"));
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("测试 &amp; photos.txt"));
    assert!(html.contains(&download));
    assert!(!html.contains(&temp.path().to_string_lossy().to_string()));
    let (full, span, suffix) = tokio::join!(
        get(address, &download, ""),
        get(address, &download, "Range: bytes=5-13\r\n"),
        get(address, &download, "Range: bytes=-8\r\n"),
    );
    assert!(full.0.starts_with("HTTP/1.1 200"));
    assert!(full.0.contains("content-disposition: attachment;"));
    assert!(full.0.contains("filename*=UTF-8''%E6%B5%8B%E8%AF%95"));
    assert!(full.0.contains("accept-ranges: bytes"));
    assert_eq!(full.1, data);
    assert!(span.0.starts_with("HTTP/1.1 206"));
    assert!(
        span.0
            .contains(&format!("content-range: bytes 5-13/{}", data.len()))
    );
    assert_eq!(span.1, data[5..=13]);
    assert_eq!(suffix.1, data[data.len() - 8..]);
    let validator = full
        .0
        .lines()
        .find_map(|line| line.strip_prefix("etag: "))
        .unwrap();
    let resume = format!("Range: bytes=14-\r\nIf-Range: {validator}\r\n");
    let rest = get(address, &download, &resume).await;
    assert!(rest.0.starts_with("HTTP/1.1 206"));
    assert_eq!(rest.1, data[14..]);
    let stale = get(
        address,
        &download,
        "Range: bytes=14-\r\nIf-Range: \"old\"\r\n",
    )
    .await;
    assert!(stale.0.starts_with("HTTP/1.1 200"));
    assert_eq!(stale.1, data);
    let head = fetch(
        address,
        &format!("HEAD {download} HTTP/1.1\r\nHost: {address}\r\n\r\n"),
    )
    .await;
    assert!(head.0.contains(&format!("content-length: {}", data.len())));
    assert!(head.1.is_empty());
    let invalid = get(address, &download, "Range: bytes=999999999-\r\n").await;
    assert!(invalid.0.starts_with("HTTP/1.1 416"));
    assert!(
        invalid
            .0
            .contains(&format!("content-range: bytes */{}", data.len()))
    );
    fs::write(&path, b"new source").await.unwrap();
    let changed = get(address, &download, "").await;
    assert!(changed.0.starts_with("HTTP/1.1 409"));
    assert!(!changed.1.windows(10).any(|s| s == b"new source"));
    server.abort();
    let _ = server.await;
    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn shares_only_list_sealed_files_and_reject_wrong_hosts_and_paths() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("shared");
    fs::create_dir(&dir).await.unwrap();
    fs::write(dir.join("zero.bin"), b"").await.unwrap();
    let job = sealed(&dir).await;
    fs::write(dir.join("late.txt"), b"not selected")
        .await
        .unwrap();
    let share = WebShare::bind(job, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = share.address;
    let prefix = share.state.prefix.clone();
    let server = tokio::spawn(share.serve());
    let (_, page) = get(address, &prefix, "Accept-Language: zh-CN,zh;q=0.9\r\n").await;
    let page = String::from_utf8(page).unwrap();
    assert!(page.contains("下载"));
    assert!(page.contains("zero.bin"));
    assert!(!page.contains("late.txt"));
    assert!(!page.contains(&format!("{prefix}/d/0")));
    let empty = get(address, &format!("{prefix}/d/1"), "").await;
    assert!(empty.0.starts_with("HTTP/1.1 200"));
    assert!(empty.0.contains("content-length: 0"));
    assert!(empty.1.is_empty());
    for uri in [
        "/".into(),
        "/s/invalid".into(),
        format!("{prefix}x"),
        format!("{prefix}/d/0"),
        format!("{prefix}/d/2"),
        format!("{prefix}/d/../late.txt"),
        format!("{prefix}/d/1/extra"),
    ] {
        let (head, body) = get(address, &uri, "").await;
        assert!(head.starts_with("HTTP/1.1 404"), "{uri}");
        assert!(!String::from_utf8_lossy(&body).contains("zero.bin"));
    }
    let bad = fetch(
        address,
        &format!("GET {prefix} HTTP/1.1\r\nHost: wrong.invalid\r\n\r\n"),
    )
    .await;
    assert!(bad.0.starts_with("HTTP/1.1 404"));
    let post = fetch(
        address,
        &format!("POST {prefix} HTTP/1.1\r\nHost: {address}\r\nContent-Length: 0\r\n\r\n"),
    )
    .await;
    assert!(post.0.starts_with("HTTP/1.1 405"));
    server.abort();
}

#[tokio::test]
async fn links_are_temporary_and_never_listen_on_all_interfaces() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("test.txt");
    fs::write(&path, b"local").await.unwrap();
    let job = sealed(&path).await;
    for ip in [
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
        Ipv4Addr::new(203, 0, 113, 1),
    ] {
        let result = WebShare::bind(job.clone(), SocketAddrV4::new(ip, 0)).await;
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
    }
    let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let mut canceled = job.clone();
    canceled.cancel().unwrap();
    assert!(WebShare::bind(canceled, local).await.is_err());
    let mut a = WebShare::bind(job.clone(), local).await.unwrap();
    let mut b = WebShare::bind(job, local).await.unwrap();
    assert_ne!(a.state.prefix, b.state.prefix);
    Arc::get_mut(&mut b.state).unwrap().wall_expiry = SystemTime::now();

    // Even a client already accepted before expiry needs a fresh request
    // check. Model the late request without keeping the listener open.
    let accepted = async {
        let (socket, _) = b.listener.accept().await.unwrap();
        serve_client(socket, b.state.clone()).await;
    };
    let (_, late) = tokio::join!(accepted, get(b.address, &b.state.prefix, ""));
    assert!(late.0.starts_with("HTTP/1.1 404"));

    // Exercise either clock expiring on its own. No client needs to wake
    // the listener for it to close and release its foreground owner.
    Arc::get_mut(&mut a.state).unwrap().expires = Instant::now();
    Arc::get_mut(&mut b.state).unwrap().wall_expiry = SystemTime::now() + Duration::from_millis(30);
    for share in [a, b] {
        let address = share.address;
        tokio::time::timeout(Duration::from_secs(2), share.serve())
            .await
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(address).await.is_err());
    }
}

#[test]
fn browser_ranges_are_bounded_to_the_advertised_length() {
    assert_eq!(byte_range("bytes=0-", 10), Some(0..10));
    assert_eq!(byte_range("bytes=2-9", 10), Some(2..10));
    assert_eq!(byte_range("bytes=-200", 10), Some(0..10));
    assert_eq!(byte_range("bytes=5-18446744073709551615", 10), Some(5..10));
    for bad in [
        "bytes=-",
        "bytes=3-2",
        "bytes=-0",
        "bytes=10-",
        "bytes=1-2,5-7",
        "bytes=+1-4",
        "items=2-4",
        "bytes=18446744073709551616-",
    ] {
        assert_eq!(byte_range(bad, 10), None, "{bad}");
    }
    assert_eq!(byte_range("bytes=0-", 0), None);
}

#[tokio::test]
async fn long_lists_use_bounded_pages_and_do_not_expose_local_paths() {
    let temp = tempfile::tempdir().unwrap();
    for id in 0..=page::PAGE_SIZE {
        fs::write(temp.path().join(format!("image-{id:03}.png")), b"photo")
            .await
            .unwrap();
    }
    let share = WebShare::bind(
        sealed(temp.path()).await,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    )
    .await
    .unwrap();
    let address = share.address;
    let prefix = share.state.prefix.clone();
    let task = tokio::spawn(share.serve());
    let (_, page1) = get(address, &prefix, "").await;
    let (_, page2) = get(address, &format!("{prefix}?page=2"), "").await;
    let first = String::from_utf8(page1).unwrap();
    let last = String::from_utf8(page2).unwrap();
    assert_eq!(first.matches("<li>").count(), page::PAGE_SIZE);
    assert_eq!(last.matches("<li>").count(), 1);
    assert!(first.contains("?page=2"));
    assert!(last.contains("?page=1"));
    for bad in ["0", "3", "-1", "18446744073709551616"] {
        let (head, _) = get(address, &format!("{prefix}?page={bad}"), "").await;
        assert!(head.starts_with("HTTP/1.1 404"));
    }
    task.abort();
}
