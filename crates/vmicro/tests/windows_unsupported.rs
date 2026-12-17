//! Native Windows CLI checks for the intentionally unavailable host backend.

#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn fixture() -> PathBuf {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let root = std::env::temp_dir().join(format!(
        "bewray-vmicro-windows-unsupported-{}-{}",
        std::process::id(),
        since_epoch.as_nanos(),
    ));
    fs::create_dir(&root).unwrap();
    root
}

fn invoke(root: &Path, state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vmicro"))
        .current_dir(root)
        .args(args)
        .env("VMICRO_CONFIG", root.join("invalid.toml"))
        .env("VMICRO_STATE_DIR", state)
        .env_remove("VMICRO_VZ_HELPER")
        .env_remove("VMICRO_FC_BIN")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn windows_portable_cli_and_all_operational_paths_fail_closed() {
    let root = fixture();
    let config = root.join("invalid.toml");
    let malformed = b"state_dir = [\n";
    fs::write(&config, malformed).unwrap();
    let nonexistent = root.join("not-created");
    let blocked = root.join("not-a-directory");
    let sentinel = b"must remain unchanged";
    fs::write(&blocked, sentinel).unwrap();

    let help = invoke(&root, &nonexistent, &["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
    for flag in ["--version", "-V"] {
        let version = invoke(&root, &nonexistent, &[flag]);
        assert!(version.status.success());
        let stdout = String::from_utf8(version.stdout).unwrap();
        assert!(stdout.starts_with(&format!("vmicro {} sha256-", env!("CARGO_PKG_VERSION"))));
    }

    let cases: &[&[&str]] = &[
        &["spawn"],
        &["status", "--name", "owned-fixture"],
        &["stop", "--name", "owned-fixture"],
        &[
            "exec",
            "--name",
            "owned-fixture",
            "--",
            "guest-command",
            "--version",
        ],
        &["copy-in", "--name", "owned-fixture", "--src", "not-created"],
        &[
            "export-diff",
            "--name",
            "owned-fixture",
            "--out",
            "export.tar",
        ],
        &[
            "__hyperv-bridge",
            "owned-fixture",
            "not-an-actual-service-id",
        ],
        &["__hyperv-bridge", "--version"],
    ];
    for state in [&nonexistent, &blocked] {
        for args in cases {
            let unsupported = invoke(&root, state, args);
            assert_eq!(unsupported.status.code(), Some(2), "{args:?}");
            assert!(unsupported.stdout.is_empty(), "{args:?}");
            assert_eq!(
                String::from_utf8_lossy(&unsupported.stderr).trim_end(),
                "vmicro: native Windows operations are unsupported",
                "{args:?}",
            );
        }
    }

    assert_eq!(fs::read(&config).unwrap(), malformed);
    assert_eq!(fs::read(&blocked).unwrap(), sentinel);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    assert!(!nonexistent.exists());
    fs::remove_file(config).unwrap();
    fs::remove_file(blocked).unwrap();
    fs::remove_dir(root).unwrap();
}
