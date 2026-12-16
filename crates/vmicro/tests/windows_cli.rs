//! Windows host scaffolding must refuse runtime operations without side effects.

#![cfg(windows)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let path = std::env::temp_dir().join(format!(
            "vmicro-cli-{}-{}",
            std::process::id(),
            stamp.as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vmicro"))
            .args(args)
            .env("VMICRO_CONFIG", self.0.join("invalid.toml"))
            .env("VMICRO_STATE_DIR", self.0.join("state"))
            .current_dir(&self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Keep the input open until exit to catch accidental reads before refusal.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Windows CLI did not return with stdin still open: {args:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn unsupported_commands_refuse_before_stdin_config_or_state() {
    let root = TestRoot::new();
    fs::write(root.0.join("invalid.toml"), b"[broken").unwrap();
    for args in [
        &["spawn"][..],
        &["stop", "--name", "fixture"],
        &["exec", "--name", "fixture", "--", "echo", "fixture"],
        &["copy-in", "--name", "fixture", "--src", "."],
        &["export-diff", "--name", "fixture", "--out", "export.tar"],
    ] {
        let output = root.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("unsupported on Windows"),
            "{args:?}: {:?}",
            output.stderr
        );
    }
    assert!(!root.0.join("state").exists());
    assert!(!root.0.join("export.tar").exists());
}

#[test]
fn status_does_not_report_absence_and_stop_preserves_existing_marker() {
    let root = TestRoot::new();
    let state = root.0.join("state");
    let instance = state.join("fixture");
    fs::create_dir_all(&instance).unwrap();
    let marker = instance.join("instance.json");
    fs::write(&marker, b"unverified marker").unwrap();

    let output = root.run(&["status", "--name", "fixture"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"name":"fixture","state":"unknown","pid":null,"image":null})
    );
    assert_eq!(
        root.run(&["stop", "--name", "fixture"]).status.code(),
        Some(2)
    );
    assert_eq!(fs::read(marker).unwrap(), b"unverified marker");
    assert!(!state.join("vmicro.log").exists());
}

#[test]
fn only_standalone_version_flags_print_the_version() {
    let root = TestRoot::new();
    for flag in ["--version", "-V"] {
        let standalone = root.run(&[flag]);
        assert!(standalone.status.success(), "{flag}");
        assert!(standalone.stderr.is_empty(), "{flag}");
        let version = String::from_utf8(standalone.stdout).unwrap();
        let prefix = concat!("vmicro ", env!("CARGO_PKG_VERSION"), " sha256-");
        let digest = version.trim_end().strip_prefix(prefix).unwrap();
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));

        let forwarded = root.run(&["exec", "--name", "fixture", "--", "fixture", flag]);
        assert_eq!(forwarded.status.code(), Some(2), "{flag}");
        assert!(forwarded.stdout.is_empty(), "{flag}");
        assert!(
            String::from_utf8_lossy(&forwarded.stderr).contains("unsupported on Windows"),
            "{flag}"
        );
        let combined = root.run(&[flag, "spawn"]);
        assert_eq!(combined.status.code(), Some(2), "{flag}");
        assert!(combined.stdout.is_empty(), "{flag}");
    }
    assert!(!root.0.join("state").exists());
}
