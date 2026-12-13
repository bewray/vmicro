#![cfg(unix)]
//! CLI contract checks against a local reference relay process.

use serde_json::json;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Monotonic per-process relay counter. Both tests in this binary run as
/// threads of the SAME process (same `std::process::id()`), and the
/// nanosecond bucket in the root name (`suffix % 100_000`) repeats every
/// 100 µs: two `Relay::start()` calls landing in the same bucket used to
/// share one root. The losing relay then died on `bind: EADDRINUSE` and the
/// loser's `Drop` (`remove_dir_all`) tore the shared state down under the
/// winner, so `vmicro status` failed with 129 (unknown instance) — an
/// intermittent ~1-in-5 failure. The counter makes roots unique within the
/// process no matter how close the start timestamps land.
static RELAY_SEQ: AtomicU64 = AtomicU64::new(0);

struct Relay {
    child: std::process::Child,
    root: PathBuf,
    state: PathBuf,
    stderr_path: PathBuf,
}
impl Relay {
    /// Relay location and captured stderr for panic messages. `Drop` deletes
    /// the root, so callers must embed the text itself, not just the path.
    fn diagnostics(&self) -> String {
        format!(
            "relay root: {}\nrelay stderr:\n{}",
            self.root.display(),
            std::fs::read_to_string(&self.stderr_path)
                .unwrap_or_else(|e| format!("<unreadable: {e}>"))
        )
    }
    fn start() -> Self {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // Keep the AF_UNIX socket path well under macOS's 104-char sun_path limit.
        let root = PathBuf::from("/tmp").join(format!(
            "vmc-{}-{}-{}",
            std::process::id(),
            RELAY_SEQ.fetch_add(1, Ordering::Relaxed),
            suffix % 100_000
        ));
        let state = root.join("state");
        std::fs::create_dir_all(state.join("test")).unwrap();
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../guest/agent-linux-x86_64/serial_relay.py");
        let python = Command::new("which").arg("python3").output().unwrap();
        let python = String::from_utf8(python.stdout).unwrap().trim().to_owned();
        let socket = state.join("test/relay.sock");
        // A stale socket left by a crashed earlier run would fail the bind or
        // let the wait below accept a dead endpoint; start clean.
        let _ = std::fs::remove_file(&socket);
        let stderr_path = root.join("relay.stderr");
        let stderr = std::fs::File::create(&stderr_path).unwrap();
        let mut cmd = Command::new(python);
        cmd.arg(script)
            .arg("--listen")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut relay = Self {
            child: cmd.spawn().unwrap(),
            root,
            state,
            stderr_path,
        };
        // Wait for the socket AND relay liveness: a relay that dies before
        // (or right after) binding must fail here with its stderr instead of
        // surfacing later as a confusing 129.
        let mut bound = false;
        for _ in 0..300 {
            if socket.exists() {
                bound = true;
                break;
            }
            if let Ok(Some(status)) = relay.child.try_wait() {
                panic!(
                    "relay exited ({status}) before binding {}:\n{}",
                    socket.display(),
                    relay.diagnostics()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            bound,
            "relay socket did not appear:\n{}",
            relay.diagnostics()
        );
        if let Ok(Some(status)) = relay.child.try_wait() {
            panic!(
                "relay exited ({status}) right after binding:\n{}",
                relay.diagnostics()
            );
        }
        std::fs::write(
            relay.state.join("test/instance.json"),
            serde_json::to_vec(&json!({
                "pid": relay.child.id(), "socket_path": &socket, "image": "test-image", "created_unix": 1
            }))
            .unwrap(),
        )
        .unwrap();
        // Gate on the same contract `vmicro status` applies (dial + PING
        // probe), so "socket file exists but nothing serves it" fails loudly
        // here rather than as an intermittent 129 in the assertions.
        let client =
            micro_rpc::SerialRpcClient::new(micro_rpc::UnixSocketDialer::new(&socket).unwrap());
        client.probe(Duration::from_secs(5)).unwrap_or_else(|e| {
            panic!(
                "relay did not answer PING on {}: {e}:\n{}",
                socket.display(),
                relay.diagnostics()
            )
        });
        relay
    }
    fn vmicro(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vmicro"));
        command.env("VMICRO_STATE_DIR", &self.state);
        command
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn bin(name: &str) -> String {
    let path = format!("/bin/{name}");
    if std::path::Path::new(&path).exists() {
        path
    } else {
        format!("/usr/bin/{name}")
    }
}

#[test]
fn exec_status_stop_and_deadline_contract() {
    let relay = Relay::start();
    let status = relay
        .vmicro()
        .args(["status", "--name", "test"])
        .output()
        .unwrap();
    assert_eq!(
        status.status.code(),
        Some(0),
        "status exited {:?}: stdout={:?} stderr={:?}\n{}",
        status.status.code(),
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr),
        relay.diagnostics()
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()["state"],
        "running",
        "status body: {:?}\n{}",
        String::from_utf8_lossy(&status.stdout),
        relay.diagnostics()
    );

    let exec = relay
        .vmicro()
        .args([
            "exec",
            "--name",
            "test",
            "--",
            &bin("sh"),
            "-c",
            "printf hello; printf err >&2; exit 23",
        ])
        .output()
        .unwrap();
    assert_eq!(exec.status.code(), Some(23));
    assert_eq!(exec.stdout, b"hello");
    assert_eq!(exec.stderr, b"err");

    let timeout = relay
        .vmicro()
        .args([
            "exec",
            "--name",
            "test",
            "--timeout-ms",
            "100",
            "--",
            &bin("sleep"),
            "2",
        ])
        .output()
        .unwrap();
    assert_eq!(timeout.status.code(), Some(128));

    let stop = relay
        .vmicro()
        .args(["stop", "--name", "test"])
        .status()
        .unwrap();
    assert_eq!(stop.code(), Some(0));
    let missing_status = relay
        .vmicro()
        .args(["status", "--name", "test"])
        .output()
        .unwrap();
    assert_eq!(missing_status.status.code(), Some(129));
    assert_eq!(
        relay
            .vmicro()
            .args(["stop", "--name", "test"])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
}

#[test]
fn exec_unknown_name_is_129() {
    let relay = Relay::start();
    assert_eq!(
        relay
            .vmicro()
            .args(["exec", "--name", "missing", "--", &bin("true")])
            .status()
            .unwrap()
            .code(),
        Some(129)
    );
}
