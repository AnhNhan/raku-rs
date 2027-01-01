//! Transport-level behaviour of the streamed zip: what happens when the body dies mid
//! transfer — the real-world `error decoding response body` on a multi-GB archive.
//!
//! wiremock can only answer with a complete body, so this file drives a raw HTTP server
//! that half-writes the archive and drops the socket on the first connection — promising
//! more bytes than it delivers, exactly the shape of `error decoding response body`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rakuten_drive::api::{ApiClient, TransferMeta};
use rakuten_drive::fetch::{FetchError, FetchOptions, Fetcher};
use rakuten_drive::stream::{extract_zip_stream, ZipStreamError};

const CODE: &str = "TESTCODE123";
const TAIL: usize = 1 << 20;

/// Pass 1 dies inside `two.bin`; pass 2 (the restart) serves the whole archive. The run
/// must complete, and the file pass 1 already placed must survive untouched.
#[tokio::test]
async fn a_restarted_stream_completes_without_rewriting_placed_files() {
    let dir = tempfile::tempdir().unwrap();
    let gets = Arc::new(AtomicUsize::new(0));
    let base = spawn_zip_server(gets.clone(), true, true).await;
    let fetcher = fetcher(&base, 1);

    let m = meta(&base);
    let report = extract_zip_stream(&fetcher, &m, dir.path(), Box::new(|_| {}), |_| {})
        .await
        .expect("the restart should finish the transfer");

    assert_eq!(gets.load(Ordering::Relaxed), 2, "one pass + one restart");
    assert!(report.central_directory_ok, "{report:?}");
    assert_eq!(
        (report.extracted, report.unchanged, report.deduped),
        (1, 1, 0),
        "`one.bin` came from the dead pass: {report:?}"
    );
    assert_eq!(report.unique_files(), 2);
    assert_eq!(report.bytes, 5 + TAIL as u64, "skipped entries still count");
    assert_eq!(std::fs::read(dir.path().join("one.bin")).unwrap(), b"first");
    assert_eq!(
        std::fs::read(dir.path().join("two.bin")).unwrap(),
        vec![7u8; TAIL]
    );
    assert_eq!(part_files(dir.path()), 0, "no .rakuten-part leftovers");
}

/// With no restart budget, a mid-entry body death stays a *transport* error, and the
/// tree is left with only the entry that had completed.
#[tokio::test]
async fn without_a_restart_budget_a_dropped_body_is_a_network_error() {
    let dir = tempfile::tempdir().unwrap();
    let gets = Arc::new(AtomicUsize::new(0));
    let base = spawn_zip_server(gets.clone(), true, true).await;
    let fetcher = fetcher(&base, 0);

    let m = meta(&base);
    let err = extract_zip_stream(&fetcher, &m, dir.path(), Box::new(|_| {}), |_| {})
        .await
        .expect_err("a truncated body must not report success");
    let ZipStreamError::Fetch(FetchError::Network(_)) = err else {
        panic!("expected a network fetch error, got {err:?}");
    };
    assert_eq!(gets.load(Ordering::Relaxed), 1);
    assert_eq!(std::fs::read(dir.path().join("one.bin")).unwrap(), b"first");
    assert!(!dir.path().join("two.bin").exists());
    assert_eq!(part_files(dir.path()), 0);
}

fn fetcher(base: &str, zip_retries: u32) -> Fetcher {
    Fetcher::new(
        ApiClient::with_api_base(base.to_string()),
        FetchOptions {
            zip_retries,
            ..Default::default()
        },
    )
}

fn meta(base: &str) -> TransferMeta {
    TransferMeta {
        code: CODE.into(),
        transfer_id: "tid".into(),
        server: base.to_string(),
        file_count: 2,
        file_size: (5 + TAIL) as u64,
        expires_at: 4_102_444_800,
        has_password: false,
        summary: None,
    }
}

fn part_files(dir: &std::path::Path) -> usize {
    let mut stack = vec![dir.to_path_buf()];
    let mut n = 0;
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".rakuten-part")
            {
                n += 1;
            }
        }
    }
    n
}

/// Serves `key/search` + `download/web`, then `/zip`: the first request dies mid-`two.bin`
/// when `cut_first` (with a `Content-Length` that promises the rest, if `lie`), the rest
/// get the complete archive.
async fn spawn_zip_server(gets: Arc<AtomicUsize>, cut_first: bool, lie: bool) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = url.clone();
    tokio::spawn(async move {
        let full = full_archive();
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut req = [0u8; 4096];
            let n = sock.read(&mut req).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&req[..n]).into_owned();
            let cut = head.starts_with("GET") && cut_first && gets.load(Ordering::Relaxed) == 0;
            let body = if cut {
                full[..full.len() - TAIL / 2].to_vec()
            } else {
                full.clone()
            };
            // A lying Content-Length makes the early FIN a transport failure; an honest one
            // leaves the archive simply short (`ExtractError::Truncated`).
            let promised = if cut && lie { full.len() } else { body.len() };
            let served = served.clone();
            let gets = gets.clone();
            tokio::spawn(async move {
                let reply = if head.starts_with("POST") {
                    let json = if head.contains("download/web") {
                        format!("{{\"url\":\"{served}/zip\"}}")
                    } else {
                        "{}".into()
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}",
                        json.len()
                    )
                } else {
                    gets.fetch_add(1, Ordering::Relaxed);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\n\r\n",
                        promised
                    )
                };
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                drop(sock); // FIN: a cut body simply stops
            });
        }
    });
    url
}

/// One entry's local header + payload (no descriptor): the entry the stream dies inside.
fn local(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0x0808u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // stored
    out.extend_from_slice(&[0; 4]); // time + date
    out.extend_from_slice(&[0; 12]); // crc + sizes unknown yet
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(data);
    h.finalize()
}

/// The case an idle timeout exists for: the server sends headers and a first chunk, then
/// **holds the connection open** forever. Without a `read_timeout` the run hangs; with one
/// it fails as a transport error and the restart budget applies.
#[tokio::test]
async fn a_stalled_stream_fails_instead_of_hanging() {
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let base = spawn_stalling_server().await;
    let fetcher = Fetcher::new(
        ApiClient::with_api_base(base.clone()),
        FetchOptions {
            zip_retries: 0,
            stream_idle_timeout: std::time::Duration::from_millis(300),
            ..Default::default()
        },
    );
    let m = meta(&base);
    let started = Instant::now();
    let err = extract_zip_stream(&fetcher, &m, dir.path(), Box::new(|_| {}), |_| {})
        .await
        .expect_err("a stalled body must fail, not hang");
    let elapsed = started.elapsed();
    assert!(
        matches!(err, ZipStreamError::Fetch(FetchError::Network(_))),
        "{err:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "stalled {elapsed:?} instead of timing out"
    );
}

/// Accepts the mint POSTs, then for `/zip` writes a valid prefix and keeps the socket open.
async fn spawn_stalling_server() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = url.clone();
    tokio::spawn(async move {
        let full = full_archive();
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut req = [0u8; 4096];
            let n = sock.read(&mut req).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&req[..n]).into_owned();
            let served = served.clone();
            let body = full.clone();
            tokio::spawn(async move {
                if head.starts_with("POST") {
                    let json = if head.contains("download/web") {
                        format!("{{\"url\":\"{served}/zip\"}}")
                    } else {
                        "{}".into()
                    };
                    let _ = sock
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}",
                                json.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                } else {
                    // Promise the archive, deliver the first entries, then go silent.
                    let _ = sock
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                    let _ = sock.write_all(&body[..body.len() - TAIL / 2]).await;
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                }
            });
        }
    });
    url
}

/// An archive shaped like the server's: flags 0x0808, zero sizes in the local headers,
/// descriptors after the data, central directory + EOCD at the end.
fn full_archive() -> Vec<u8> {
    let big = vec![7u8; TAIL];
    let entries = [("one.bin", &b"first"[..]), ("two.bin", big.as_slice())];
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in entries {
        let crc = crc32(data);
        let offset = out.len() as u32;
        out.extend_from_slice(&local(name, data));
        out.extend_from_slice(b"PK\x07\x08");
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());

        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0x0808u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&[0; 4]);
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 8]);
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
