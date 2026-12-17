//! macOS host launch through the Virtualization.framework helper.

use super::{ResolvedPaths, SpawnInput, append_log, resolve_spawn_spec};
use serde::Serialize;
use std::{
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
};

#[derive(Debug, Serialize)]
struct HelperSpawnSpec<'a> {
    kernel: &'a std::path::Path,
    initrd: &'a Option<PathBuf>,
    rootfs: &'a std::path::Path,
    cpu: u32,
    memory_mb: u32,
    name: &'a str,
    overlay: &'a Option<PathBuf>,
    vsock_socket: &'a str,
    vsock_port_id: u16,
}

pub(super) fn spawn(paths: &ResolvedPaths) -> u8 {
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        eprintln!("spawn: stdin: {e}");
        return 2;
    }
    let spec: SpawnInput = match serde_json::from_slice(&input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("spawn: invalid spec: {e}");
            return 2;
        }
    };
    let (kernel, rootfs, spec) = match resolve_spawn_spec(spec) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("spawn: {e}");
            return 2;
        }
    };
    let helper_spec = HelperSpawnSpec {
        kernel: &kernel,
        initrd: &spec.initrd,
        rootfs: &rootfs,
        cpu: spec.cpu,
        memory_mb: spec.memory_mb,
        name: &spec.name,
        overlay: &spec.overlay,
        vsock_socket: &spec.vsock_socket,
        vsock_port_id: spec.vsock_port_id.unwrap_or(1024),
    };
    let bytes = match serde_json::to_vec(&helper_spec) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("spawn: encode spec: {e}");
            return 2;
        }
    };
    let (helper, runtime_source) = match runtime_path(paths) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("spawn: {e}");
            return 2;
        }
    };
    append_log(
        &paths.state_dir,
        &format!(
            "vmicro: runtime={} (source={runtime_source})",
            helper.display()
        ),
    );
    let error = exec_with_stdin(&helper, &bytes, &paths.state_dir);
    eprintln!("spawn: failed to exec runtime: {error}");
    2
}

fn exec_with_stdin(
    helper: &std::path::Path,
    bytes: &[u8],
    state_dir: &std::path::Path,
) -> std::io::Error {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
        return std::io::Error::last_os_error();
    }
    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let child = unsafe { libc::fork() };
    if child == -1 {
        return std::io::Error::last_os_error();
    }
    if child == 0 {
        drop(reader);
        let mut writer = writer;
        let _ = writer.write_all(bytes);
        unsafe { libc::_exit(0) }
    }
    drop(writer);
    let stdin_fd = reader.as_raw_fd();
    if unsafe { libc::dup2(stdin_fd, libc::STDIN_FILENO) } == -1 {
        return std::io::Error::last_os_error();
    }
    std::mem::forget(reader);
    let mut command = std::process::Command::new(helper);
    command.arg("spawn");
    command.env("VMICRO_STATE_DIR", state_dir);
    command.exec()
}

fn runtime_path(paths: &ResolvedPaths) -> Result<(PathBuf, &'static str), String> {
    if let Some(path) = std::env::var_os("VMICRO_VZ_HELPER") {
        let path = PathBuf::from(path);
        if !path.is_file() || !is_executable(&path) {
            return Err(format!(
                "VMICRO_VZ_HELPER is not an executable file: {}",
                path.display()
            ));
        }
        return Ok((path, "env"));
    }
    if let Some(path) = &paths.config.platform_runtime {
        if !path.is_file() || !is_executable(path) {
            return Err(format!(
                "platform_runtime is not an executable file: {}",
                path.display()
            ));
        }
        return Ok((path.clone(), "config"));
    }
    Err(format!(
        "no platform runtime: set VMICRO_VZ_HELPER or platform_runtime in {}",
        paths.config_path.display()
    ))
}

fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}
