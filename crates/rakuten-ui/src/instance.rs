//! Single-instance hand-off for `rakuten-ui`.
//!
//! A second launch (e.g. from a launcher or passing a share link via `%U`) forwards its
//! arguments to the already-running window over a Unix domain socket in `Paths::state_dir`
//! and exits cleanly instead of opening a duplicate window.
//!
//! The sender uses a blocking `std::os::unix::net::UnixStream` so it can run safely before
//! the event loop starts, even after the tokio runtime has been entered.

use rakuten_drive::config::Paths;
use tokio::sync::mpsc::UnboundedReceiver;

/// Arguments forwarded from each subsequent activation, in argv order (excluding argv[0]).
pub type Incoming = UnboundedReceiver<Vec<String>>;

/// Result of attempting to claim the single-instance socket.
pub enum Claim {
    /// This process owns the socket and should open the window.
    Primary(Incoming),
    /// Another running window accepted the forwarded arguments; this process should exit.
    Forwarded,
    /// Single-instance hand-off is unavailable on this platform or environment; launch normally.
    Unsupported,
}

static STAGED: std::sync::Mutex<Option<Incoming>> = std::sync::Mutex::new(None);

/// Stage the incoming queue for the root component to claim once.
pub fn stage(incoming: Incoming) {
    *STAGED.lock().unwrap() = Some(incoming);
}

/// Claim the staged incoming queue (at most once).
#[cfg_attr(test, allow(dead_code))]
pub fn take_incoming() -> Option<Incoming> {
    STAGED.lock().unwrap().take()
}

/// Claim the socket, or forward `args` to an already-running `rakuten-ui` instance.
pub fn claim(paths: &Paths, args: &[String]) -> Claim {
    socket::claim(paths, args)
}

#[cfg(unix)]
mod socket {
    use std::io::Write;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::Path;
    use std::time::Duration;

    use rakuten_drive::config::Paths;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc::unbounded_channel;

    use super::{Claim, Incoming};

    const SOCKET: &str = "rakuten-ui.sock";

    enum Forwarded {
        Done,
        Nobody,
        Stale,
    }

    pub fn claim(paths: &Paths, args: &[String]) -> Claim {
        let path = paths.state_dir.join(SOCKET);
        match forward(&path, args) {
            Forwarded::Done => return Claim::Forwarded,
            Forwarded::Nobody => {}
            Forwarded::Stale => {
                if let Some(listener) = take_over(&path) {
                    return Claim::Primary(accept(listener));
                }
                return match forward(&path, args) {
                    Forwarded::Done => Claim::Forwarded,
                    _ => Claim::Unsupported,
                };
            }
        }
        match bind(&path) {
            Ok(listener) => Claim::Primary(accept(listener)),
            Err(e) => {
                tracing::debug!("hand-off socket unavailable: {e}");
                Claim::Unsupported
            }
        }
    }

    fn forward(path: &Path, args: &[String]) -> Forwarded {
        let mut stream = match std::os::unix::net::UnixStream::connect(path) {
            Ok(stream) => stream,
            Err(e) => {
                return match e.kind() {
                    std::io::ErrorKind::NotFound => Forwarded::Nobody,
                    _ => Forwarded::Stale,
                };
            }
        };
        for arg in args.iter().filter(|arg| !arg.contains('\n')) {
            if writeln!(stream, "{arg}").is_err() {
                return Forwarded::Stale;
            }
        }
        let _ = stream.shutdown(std::net::Shutdown::Write);
        Forwarded::Done
    }

    fn bind(path: &Path) -> std::io::Result<UnixListener> {
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                let meta = std::fs::symlink_metadata(path)?;
                if !meta.file_type().is_socket() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "existing path is not a socket",
                    ));
                }
                std::fs::remove_file(path)?;
                UnixListener::bind(path)?
            }
            Err(e) => return Err(e),
        };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(listener)
    }

    fn take_over(path: &Path) -> Option<UnixListener> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_socket() {
            return None;
        }
        std::fs::remove_file(path).ok()?;
        let listener = UnixListener::bind(path).ok()?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Some(listener)
    }

    fn accept(listener: UnixListener) -> Incoming {
        const READ_TIMEOUT: Duration = Duration::from_secs(2);
        const MAX_BYTES: u64 = 64 * 1024;
        const MAX_ARGS: usize = 64;

        let (tx, rx) = unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let args = tokio::time::timeout(READ_TIMEOUT, async move {
                    let mut lines = BufReader::new(stream.take(MAX_BYTES)).lines();
                    let mut args = Vec::new();
                    while args.len() < MAX_ARGS {
                        match lines.next_line().await {
                            Ok(Some(line)) => args.push(line),
                            _ => break,
                        }
                    }
                    args
                })
                .await;
                let Ok(args) = args else {
                    tracing::debug!("hand-off connection timed out");
                    continue;
                };
                tracing::debug!("hand-off received {} argument(s)", args.len());
                if tx.send(args).is_err() {
                    break;
                }
            }
        });
        rx
    }

    #[cfg(test)]
    mod tests {
        use std::time::Duration;

        use rakuten_drive::config::Paths;

        use super::{claim, Claim, SOCKET};

        fn paths(dir: &std::path::Path) -> Paths {
            Paths {
                config_dir: dir.to_path_buf(),
                state_dir: dir.to_path_buf(),
                config_file: dir.join("config.toml"),
                defaults_file: dir.join("defaults.toml"),
                system_config_file: dir.join("system.toml"),
            }
        }

        #[test]
        fn second_start_forwards_args_to_primary() {
            let tmp = tempfile::tempdir().unwrap();
            let p = paths(tmp.path());
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let _guard = rt.enter();

            let Claim::Primary(mut incoming) = claim(&p, &[]) else {
                panic!("first claim should be Primary");
            };

            let forwarded = claim(
                &p,
                &["https://www.rakuten-drive.com/dl/ABC123".to_string()],
            );
            assert!(matches!(forwarded, Claim::Forwarded));

            let received = rt
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(2), incoming.recv()).await
                })
                .unwrap()
                .unwrap();
            assert_eq!(received, vec!["https://www.rakuten-drive.com/dl/ABC123"]);
        }

        #[test]
        fn stale_socket_is_taken_over() {
            let tmp = tempfile::tempdir().unwrap();
            let p = paths(tmp.path());
            let sock = p.state_dir.join(SOCKET);
            // Bind and drop a std listener to leave a dead socket file on disk.
            let dead = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            drop(dead);
            assert!(sock.exists());

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let _guard = rt.enter();

            let claimed = claim(&p, &[]);
            assert!(matches!(claimed, Claim::Primary(_)));
        }
    }
}

#[cfg(not(unix))]
mod socket {
    use rakuten_drive::config::Paths;

    use super::Claim;

    pub fn claim(_paths: &Paths, _args: &[String]) -> Claim {
        Claim::Unsupported
    }
}
