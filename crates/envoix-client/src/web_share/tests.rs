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
    assert!(!html.contains("Download all"));
    let archive = get(address, &format!("{prefix}/all.zip"), "").await;
    assert!(archive.0.starts_with("HTTP/1.1 404"));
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

async fn checked_archive(bytes: Vec<u8>) -> std::collections::BTreeMap<String, Vec<u8>> {
    use async_zip::base::read::mem::ZipFileReader;

    let zip = ZipFileReader::new(bytes).await.unwrap();
    let mut contents = std::collections::BTreeMap::new();
    for (index, entry) in zip.file().entries().iter().enumerate() {
        let name = entry.filename().as_str().unwrap();
        let mut reader = zip.reader_with_entry(index).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end_checked(&mut bytes).await.unwrap();
        assert_eq!(bytes.len() as u64, entry.uncompressed_size());
        assert!(contents.insert(name.to_owned(), bytes).is_none());
    }
    contents
}

#[tokio::test]
async fn archive_disambiguates_roots_and_streams_independent_file_cursors() {
    let temp = tempfile::tempdir().unwrap();
    let left = temp.path().join("first");
    let right = temp.path().join("second");
    fs::create_dir(&left).await.unwrap();
    fs::create_dir(&right).await.unwrap();
    let original = left.join("Report.txt");
    let duplicate = right.join("report.TXT");
    let data = (0..3 * STREAM_CHUNK + 7)
        .map(|i| i as u8)
        .collect::<Vec<_>>();
    fs::write(&original, &data).await.unwrap();
    fs::write(&duplicate, b"").await.unwrap();
    let share = WebShare::bind_paths(
        vec![original, duplicate],
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    )
    .await
    .unwrap();
    let address = share.address;
    let prefix = share.state.prefix.clone();
    let server = tokio::spawn(share.serve());
    // A Range header on the generated representation requests the entire ZIP.
    let request =
        format!("GET {prefix}/all.zip HTTP/1.0\r\nHost: {address}\r\nRange: bytes=3-8\r\n\r\n");
    let path = format!("{prefix}/d/0");
    let (zip, part) = tokio::join!(
        fetch(address, &request),
        get(address, &path, "Range: bytes=3-8\r\n")
    );
    assert!(zip.0.contains("200 OK"));
    assert!(zip.0.contains("accept-ranges: none"));
    assert!(part.0.contains("206 Partial Content"));
    assert_eq!(part.1, &data[3..=8]);
    let mut contents = checked_archive(zip.1).await;
    assert_eq!(contents.remove("Report.txt").unwrap(), data);
    assert_eq!(contents.remove("report (1).TXT").unwrap(), b"");
    assert!(contents.is_empty());
    server.abort();
}

#[tokio::test]
async fn archive_production_stops_on_body_drop_and_source_change() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("payload");
    fs::write(&file, vec![7; 8 * STREAM_CHUNK]).await.unwrap();
    let share = WebShare::bind(
        sealed(temp.path()).await,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    )
    .await
    .unwrap();
    let state = &share.state;
    let mut body = state.archive_response(false).into_body();
    let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(frame.len() <= STREAM_CHUNK);
    drop(body);
    assert_eq!(Arc::strong_count(state), 1);

    let mut body = state.archive_response(false).into_body();
    assert!(body.frame().await.unwrap().is_ok());
    fs::write(&file, b"truncated").await.unwrap();
    assert!(body.collect().await.is_err());
    fs::remove_file(file).await.unwrap();
    assert!(
        state
            .archive_response(false)
            .into_body()
            .collect()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn folder_share_offers_one_archive_without_replacing_individual_downloads() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("project");
    fs::create_dir_all(folder.join("empty")).await.unwrap();
    fs::write(folder.join("说明.txt"), "正文").await.unwrap();
    fs::write(folder.join("second.bin"), b"second")
        .await
        .unwrap();
    let share = WebShare::bind(
        sealed(&folder).await,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    )
    .await
    .unwrap();
    let address = share.address;
    let prefix = share.state.prefix.clone();
    let path = format!("{prefix}/all.zip");
    let server = tokio::spawn(share.serve());
    fs::write(folder.join("late.txt"), "not selected")
        .await
        .unwrap();

    let (_, page) = get(address, &prefix, "Accept-Language: zh-CN\r\n").await;
    let html = String::from_utf8(page).unwrap();
    assert!(html.contains(&format!("href=\"{path}\"")));
    assert!(html.contains("下载全部"));
    assert_eq!(html.matches("/d/").count(), 2);
    for invalid in [
        "/all.zip".to_owned(),
        format!("{path}?entry=1"),
        format!("{path}/"),
    ] {
        assert!(
            get(address, &invalid, "")
                .await
                .0
                .starts_with("HTTP/1.1 404")
        );
    }
    let (headers, data) = fetch(
        address,
        &format!("HEAD {path} HTTP/1.1\r\nHost: {address}\r\n\r\n"),
    )
    .await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers.contains("content-type: application/zip"));
    assert!(headers.contains("cache-control: no-store"));
    assert!(data.is_empty());

    // HTTP/1.0 uses connection close for framing so this tiny client can
    // inspect the archive without implementing a chunk decoder.
    let request = format!("GET {path} HTTP/1.0\r\nHost: {address}\r\n\r\n");
    let (one, two) = tokio::join!(fetch(address, &request), fetch(address, &request));
    assert!(one.0.contains("200 OK"));
    assert_eq!(one.1, two.1);
    let mut contents = checked_archive(one.1).await;
    assert_eq!(contents.remove("project/").unwrap(), b"");
    assert_eq!(contents.remove("project/empty/").unwrap(), b"");
    assert_eq!(
        contents.remove("project/说明.txt").unwrap(),
        "正文".as_bytes()
    );
    assert_eq!(contents.remove("project/second.bin").unwrap(), b"second");
    assert!(contents.is_empty());
    server.abort();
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
    assert!(first.contains("Download all as ZIP"));
    assert!(last.contains("Download all as ZIP"));
    let request = format!("GET {prefix}/all.zip HTTP/1.0\r\nHost: {address}\r\n\r\n");
    let (_, archive) = fetch(address, &request).await;
    let contents = checked_archive(archive).await;
    assert_eq!(
        contents
            .values()
            .filter(|data| data.as_slice() == b"photo")
            .count(),
        page::PAGE_SIZE + 1
    );
    for bad in ["0", "3", "-1", "18446744073709551616"] {
        let (head, _) = get(address, &format!("{prefix}?page={bad}"), "").await;
        assert!(head.starts_with("HTTP/1.1 404"));
    }
    task.abort();
}
