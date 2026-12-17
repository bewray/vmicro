//! vmicro local instance operations. `exec` returns the guest exit code for
//! values 0..=125; vmicro reserves 126..=130 for transport and tool errors:
//!
//! | Code | Meaning |
//! |---|---|
//! | 126 | Frame or protocol violation |
//! | 127 | Dial or connect failure |
//! | 128 | Deadline timeout |
//! | 129 | Unknown instance |
//! | 130 | Cancelled |
//!
//! The adopted contract is documented in `docs/contract.md`.

use clap::{Parser, Subcommand};
use micro_rpc::{ExecLimits, SerialRpcClient, UnixSocketDialer};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

// Host providers are compiled only on their native target. Tests may
// also compile Firecracker's Unix fixture and Hyper-V's pure model.
#[cfg(any(target_os = "linux", all(unix, test)))]
mod firecracker;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod hyperv;
#[cfg_attr(target_os = "linux", allow(dead_code))]
mod transfer;

#[derive(Debug, Default, Deserialize)]
struct Config {
    platform_runtime: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    fc_bin: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    fc_jailer: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    fc_uid: Option<u32>,
    #[cfg(target_os = "linux")]
    fc_gid: Option<u32>,
    #[cfg(windows)]
    hyperv_powershell: Option<PathBuf>,
    #[serde(flatten)]
    unknown: std::collections::BTreeMap<String, toml::Value>,
}

#[derive(Debug)]
struct ResolvedPaths {
    config_path: PathBuf,
    config: Config,
    state_dir: PathBuf,
}

fn resolve_paths() -> Result<ResolvedPaths, String> {
    let config_path = if let Some(path) = std::env::var_os("VMICRO_CONFIG") {
        PathBuf::from(path)
    } else if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(path).join("vmicro/config.toml")
    } else {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(".config/vmicro/config.toml")
    };
    let (config, config_loaded) = if config_path.exists() {
        let contents = std::fs::read_to_string(&config_path)
            .map_err(|e| format!("cannot read config {}: {e}", config_path.display()))?;
        let config: Config = toml::from_str(&contents)
            .map_err(|e| format!("invalid config {}: {e}", config_path.display()))?;
        if !config.unknown.is_empty() {
            let warning = format!(
                "vmicro: warning: unknown config keys in {}: {}",
                config_path.display(),
                config
                    .unknown
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            eprintln!("{warning}");
        }
        (config, true)
    } else {
        (Config::default(), false)
    };
    let (state_dir, state_source) = if let Some(path) = std::env::var_os("VMICRO_STATE_DIR") {
        (PathBuf::from(path), "env")
    } else if let Some(path) = &config.state_dir {
        (path.clone(), "config")
    } else {
        (PathBuf::from("/tmp/vmicro"), "default")
    };
    append_log(
        &state_dir,
        &format!(
            "vmicro: config={} ({})",
            config_path.display(),
            if config_loaded { "loaded" } else { "absent" }
        ),
    );
    append_log(
        &state_dir,
        &format!(
            "vmicro: state={} (source={state_source})",
            state_dir.display()
        ),
    );
    Ok(ResolvedPaths {
        config_path,
        config,
        state_dir,
    })
}

fn append_log(state_dir: &std::path::Path, line: &str) {
    use std::fs::OpenOptions;
    if std::fs::create_dir_all(state_dir).is_err() {
        return;
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(state_dir.join("vmicro.log"))
    {
        let _ = writeln!(file, "{line}");
    }
}

/// vmicro — local microVM runner (macOS Virtualization.framework /
/// Windows Hyper-V / Linux Firecracker), consumed by vmcrate as a pinned
/// external binary.
#[derive(Parser)]
#[command(name = "vmicro", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Boot a microVM from a JSON spec on stdin
    Spawn,
    /// Run one command inside the guest
    Exec {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 300_000)]
        timeout_ms: u64,
        #[arg(last = true, required = true)]
        argv: Vec<std::ffi::OsString>,
    },
    /// Copy files from the host into the guest
    CopyIn {
        #[arg(long)]
        name: String,
        #[arg(long)]
        src: PathBuf,
        #[arg(long, default_value = "/workspace")]
        dst: PathBuf,
    },
    /// Export the guest filesystem diff as an archive
    ExportDiff {
        #[arg(long)]
        name: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Stop a running microVM
    Stop {
        #[arg(long)]
        name: String,
    },
    /// Report the status of a microVM
    Status {
        #[arg(long)]
        name: String,
    },
}

fn version_line() -> String {
    let digest = sha256_hex(
        &std::fs::read(std::env::current_exe().expect("current executable path"))
            .expect("read current executable for version checksum"),
    );
    format!("vmicro {} sha256-{digest}", env!("CARGO_PKG_VERSION"))
}

fn main() -> ExitCode {
    #[cfg(windows)]
    if let Some(args) = std::env::args_os()
        .skip(1)
        .collect::<Vec<_>>()
        .strip_prefix(&["__hyperv-bridge".into()])
    {
        if args.len() == 2 {
            let name = args[0].to_string_lossy();
            let text = args[1].to_string_lossy();
            let bytes = match parse_guid(&text) {
                Some(v) => v,
                None => return ExitCode::from(2),
            };
            if let Err(error) = hyperv::bridge_main(&name, &bytes) {
                eprintln!("vmicro bridge: {error}");
                return ExitCode::from(1);
            }
            return ExitCode::SUCCESS;
        }
    }
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("{}", version_line());
        return ExitCode::SUCCESS;
    }
    let cli = Cli::parse();
    ExitCode::from(run(cli.command))
}

#[derive(Debug, Serialize, Deserialize)]
struct Instance {
    pid: u32,
    socket_path: PathBuf,
    image: String,
    created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hyperv_vmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_run_id: Option<String>,
    #[serde(default)]
    forwards: Vec<ForwardSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct ForwardSpec {
    port: u16,
    guest_socket: String,
}

#[cfg(windows)]
fn parse_guid(value: &str) -> Option<[u8; 16]> {
    let compact = value.replace('-', "");
    if compact.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&compact[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn instance_dir(name: &str, state_dir: &std::path::Path) -> Result<PathBuf, String> {
    validate_name(name)?;
    Ok(state_dir.join(name))
}
fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        || name == "."
        || name == ".."
    {
        return Err("invalid instance name".into());
    }
    Ok(())
}
fn read_instance(name: &str, paths: &ResolvedPaths) -> Result<(PathBuf, Instance), String> {
    let dir = instance_dir(name, &paths.state_dir)?;
    let path = dir.join("instance.json");
    let bytes = std::fs::read(path).map_err(|e| format!("unknown instance: {e}"))?;
    let instance: Instance =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid instance metadata: {e}"))?;
    if instance.pid <= 1 || instance.pid == std::process::id() {
        return Err("invalid instance process id".into());
    }
    Ok((dir, instance))
}
fn run(command: Command) -> u8 {
    let paths = match resolve_paths() {
        Ok(paths) => paths,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    match command {
        Command::Exec {
            name,
            timeout_ms,
            argv,
        } => exec(&name, timeout_ms, argv, &paths),
        Command::Status { name } => status(&name, &paths),
        Command::Stop { name } => stop(&name, &paths),
        Command::CopyIn { name, src, dst } => copy(&name, &src, &dst, &paths),
        Command::ExportDiff { name, out } => export(&name, &out, &paths),
        Command::Spawn => spawn(&paths),
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct SpawnInput {
    name: String,
    image: Option<PathBuf>,
    kernel: Option<PathBuf>,
    rootfs: Option<PathBuf>,
    initrd: Option<PathBuf>,
    overlay: Option<PathBuf>,
    cpu: u32,
    memory_mb: u32,
    vsock_socket: String,
    vsock_port_id: Option<u16>,
    #[serde(default)]
    owner_run_id: Option<String>,
    #[serde(default)]
    forwards: Vec<ForwardSpec>,
}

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

fn resolve_spawn_spec(mut spec: SpawnInput) -> Result<(PathBuf, PathBuf, SpawnInput), String> {
    validate_name(&spec.name)?;
    if let Some(owner) = &spec.owner_run_id {
        validate_name(owner).map_err(|_| "invalid owner_run_id".to_string())?;
    }
    validate_forwards(&spec.forwards)?;
    forwarded_cmdline(&spec.forwards)?;
    if spec.cpu == 0 {
        return Err("cpu must be positive".into());
    }
    if spec.memory_mb == 0 {
        return Err("memory_mb must be positive".into());
    }
    if spec.vsock_socket.is_empty() {
        return Err("vsock_socket is required".into());
    }
    let (kernel, rootfs) = match (spec.image.take(), spec.kernel.take(), spec.rootfs.take()) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err("specify image OR kernel and rootfs, not both".into());
        }
        (Some(image), None, None) => {
            let kernel = image.join("vmlinux");
            let rootfs = image.join("rootfs.ext4");
            for path in [&kernel, &rootfs] {
                if !path.is_file() {
                    return Err(format!(
                        "image missing required file: {}",
                        path.file_name().unwrap().to_string_lossy()
                    ));
                }
            }
            (kernel, rootfs)
        }
        (None, Some(kernel), Some(rootfs)) => (kernel, rootfs),
        _ => return Err("specify image OR both kernel and rootfs".into()),
    };
    Ok((kernel, rootfs, spec))
}

fn validate_forwards(forwards: &[ForwardSpec]) -> Result<(), String> {
    if forwards.len() > 8 {
        return Err("forwards exceeds limit 8".into());
    }
    let mut ports = std::collections::BTreeSet::new();
    for f in forwards {
        if !(1025..=u16::MAX).contains(&f.port) {
            return Err(format!(
                "forward port {} must be 1025-65535 (control port 1024 reserved)",
                f.port
            ));
        }
        if !ports.insert(f.port) {
            return Err(format!("duplicate forward port {}", f.port));
        }
        if !f.guest_socket.starts_with('/') || f.guest_socket.as_bytes().contains(&0) {
            return Err(format!(
                "forward {} guest_socket must be an absolute unix path",
                f.port
            ));
        }
    }
    Ok(())
}

fn forwarded_cmdline(forwards: &[ForwardSpec]) -> Result<String, String> {
    const MAX: usize = 2048;
    let mut line = String::from(
        "console=ttyS0 reboot=k panic=1 pci=off i8042.noaux quiet init=/vmagent --vsock",
    );
    for f in forwards {
        line.push_str(&format!(" --forward {}:{}", f.port, f.guest_socket));
    }
    if line.len() > MAX {
        return Err(format!(
            "vmagent kernel command line exceeds limit {MAX} bytes"
        ));
    }
    Ok(line)
}

#[cfg(unix)]
fn spawn(paths: &ResolvedPaths) -> u8 {
    #[cfg(target_os = "linux")]
    if std::env::var_os("VMICRO_FC_BIN").is_some() || paths.config.fc_bin.is_some() {
        return spawn_firecracker(paths);
    }
    if !cfg!(target_os = "macos") {
        eprintln!("no platform runtime for this host yet");
        return 2;
    }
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

#[cfg(target_os = "linux")]
fn spawn_firecracker(paths: &ResolvedPaths) -> u8 {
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
    let fc = std::env::var_os("VMICRO_FC_BIN")
        .map(PathBuf::from)
        .or_else(|| paths.config.fc_bin.clone())
        .unwrap_or_else(|| "firecracker".into());
    let jailer = std::env::var_os("VMICRO_FC_JAILER")
        .map(PathBuf::from)
        .or_else(|| paths.config.fc_jailer.clone())
        .unwrap_or_else(|| "jailer".into());
    let result = firecracker::spawn(
        &firecracker::SpawnSpec {
            name: spec.name.clone(),
            kernel: kernel.clone(),
            rootfs: rootfs.clone(),
            overlay: spec.overlay.clone(),
            cpu: spec.cpu,
            memory_mb: spec.memory_mb,
        },
        &paths.state_dir,
        &fc,
        &jailer,
        &PathBuf::from("ip"),
        &PathBuf::from("mkfs.ext4"),
        paths.config.fc_uid.unwrap_or(1000),
        paths.config.fc_gid.unwrap_or(1000),
    );
    match result {
        Ok((pid, socket_path)) => {
            let dir = paths.state_dir.join(&spec.name);
            if let Err(e) = std::fs::create_dir_all(&dir) {
                eprintln!("spawn: state directory: {e}");
                return 2;
            }
            let instance = Instance {
                pid,
                socket_path,
                image: kernel.parent().unwrap_or(&kernel).display().to_string(),
                created_unix: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                service_id: None,
                hyperv_vmid: None,
                owner_run_id: spec.owner_run_id.clone(),
                forwards: spec.forwards.clone(),
            };
            match serde_json::to_vec(&instance) {
                Ok(b) => match std::fs::write(dir.join("instance.json"), b) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("spawn: write instance registry: {e}");
                        2
                    }
                },
                Err(e) => {
                    eprintln!("spawn: write instance registry: {e}");
                    2
                }
            }
        }
        Err(e) => {
            eprintln!("spawn: {e}");
            2
        }
    }
}

#[cfg(windows)]
fn spawn(paths: &ResolvedPaths) -> u8 {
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
    if let Err(e) = validate_name(&spec.name).and_then(|_| {
        if spec.cpu == 0 {
            return Err("cpu must be positive".into());
        }
        if spec.memory_mb == 0 {
            return Err("memory_mb must be positive".into());
        }
        Ok(())
    }) {
        eprintln!("spawn: {e}");
        return 2;
    }
    let image = match (
        spec.image.clone(),
        spec.kernel.as_ref(),
        spec.rootfs.as_ref(),
    ) {
        (Some(image), None, None) => image,
        _ => {
            eprintln!(
                "spawn: Windows Hyper-V requires image (vhdx + boot ESP); kernel/rootfs input is unsupported"
            );
            return 2;
        }
    };
    let dir = paths.state_dir.join(&spec.name);
    let overlay = spec
        .overlay
        .clone()
        .unwrap_or_else(|| dir.join("rootfs-overlay.vhdx"));
    let hyper_spec = hyperv::SpawnSpec {
        name: spec.name.clone(),
        image: image.clone(),
        overlay,
        cpu: spec.cpu,
        memory_mb: spec.memory_mb,
    };
    let powershell = paths
        .config
        .hyperv_powershell
        .clone()
        .unwrap_or_else(|| PathBuf::from("powershell"));
    if let Err(e) = hyperv::spawn_hyper_v(&hyper_spec, &paths.state_dir, &powershell) {
        eprintln!("spawn: {e}");
        return 2;
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("spawn: state directory: {e}");
        return 2;
    }
    let instance = Instance {
        pid: std::process::id(),
        socket_path: hyperv::rpc_pipe(&spec.name),
        image: image.to_string_lossy().into_owned(),
        created_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        service_id: Some(hyperv::format_guid(&hyperv::service_id(&spec.name))),
        hyperv_vmid: Some("00000000-0000-0000-0000-000000000000 (listener wildcard)".into()),
        owner_run_id: spec.owner_run_id.clone(),
        forwards: spec.forwards.clone(),
    };
    match serde_json::to_vec(&instance)
        .and_then(|bytes| std::fs::write(dir.join("instance.json"), bytes).map_err(Into::into))
    {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("spawn: write instance registry: {e}");
            2
        }
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}
#[cfg(target_os = "linux")]
fn transfer_client(
    name: &str,
    paths: &ResolvedPaths,
) -> Result<SerialRpcClient<HostDialer>, String> {
    let (_, instance) = read_instance(name, paths)?;
    #[cfg(target_os = "linux")]
    let dialer = if instance
        .socket_path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("fc-vsock-"))
    {
        HostDialer::Firecracker(firecracker::VsockDialer::new(
            instance.socket_path,
            firecracker::cid_for(name),
            1024,
        ))
    } else {
        HostDialer::Unix(UnixSocketDialer::new(instance.socket_path).map_err(|e| e.to_string())?)
    };
    #[cfg(not(target_os = "linux"))]
    let dialer = UnixSocketDialer::new(instance.socket_path).map_err(|e| e.to_string())?;
    Ok(SerialRpcClient::new(dialer))
}
#[cfg(not(target_os = "linux"))]
fn transfer_client(
    name: &str,
    paths: &ResolvedPaths,
) -> Result<SerialRpcClient<UnixSocketDialer>, String> {
    let (_, instance) = read_instance(name, paths)?;
    let dialer = UnixSocketDialer::new(instance.socket_path).map_err(|e| e.to_string())?;
    Ok(SerialRpcClient::new(dialer))
}

#[cfg(target_os = "linux")]
enum HostDialer {
    Unix(UnixSocketDialer),
    Firecracker(firecracker::VsockDialer),
}
#[cfg(target_os = "linux")]
enum HostStream {
    Unix(std::os::unix::net::UnixStream),
    Firecracker(firecracker::VsockStream),
}
#[cfg(target_os = "linux")]
impl Read for HostStream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(b),
            Self::Firecracker(s) => s.read(b),
        }
    }
}
#[cfg(target_os = "linux")]
impl Write for HostStream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(b),
            Self::Firecracker(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Firecracker(s) => s.flush(),
        }
    }
}
#[cfg(target_os = "linux")]
impl micro_rpc::ByteStream for HostStream {
    fn set_deadline(&mut self, d: std::time::Instant) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => micro_rpc::ByteStream::set_deadline(s, d),
            Self::Firecracker(s) => micro_rpc::ByteStream::set_deadline(s, d),
        }
    }
}
#[cfg(target_os = "linux")]
impl micro_rpc::ByteStreamDialer for HostDialer {
    type Stream = HostStream;
    fn dial(&self, d: std::time::Instant) -> std::io::Result<Self::Stream> {
        match self {
            Self::Unix(s) => micro_rpc::ByteStreamDialer::dial(s, d).map(HostStream::Unix),
            Self::Firecracker(s) => {
                micro_rpc::ByteStreamDialer::dial(s, d).map(HostStream::Firecracker)
            }
        }
    }
}
fn copy(name: &str, src: &std::path::Path, dst: &std::path::Path, paths: &ResolvedPaths) -> u8 {
    if dst != std::path::Path::new("/workspace") {
        eprintln!("COPY_IN destination must be /workspace");
        return 2;
    }
    #[cfg(target_os = "linux")]
    let result = transfer_client(name, paths).and_then(|client| {
        let entries = transfer::collect(src)?;
        client
            .copy_in(&entries, Duration::from_secs(300))
            .map_err(|e| e.to_string())
    });
    #[cfg(not(target_os = "linux"))]
    let result = transfer_client(name, paths).and_then(|client| transfer::copy_in(&client, src));
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("copy-in: {e}");
            126
        }
    }
}
#[cfg(target_os = "linux")]
fn write_export_tar(
    out: &std::path::Path,
    entries: &[micro_rpc::TransferEntry],
) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::File::create(out).map_err(|e| e.to_string())?;
    for e in entries {
        transfer::validate_path(std::path::Path::new(
            std::str::from_utf8(&e.path).map_err(|x| x.to_string())?,
        ))?;
        let name = std::str::from_utf8(&e.path).map_err(|x| x.to_string())?;
        if name.len() > 100 {
            return Err(format!("ustar path too long: {name}"));
        }
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        tar_octal(&mut h[100..108], e.mode as u64);
        tar_octal(&mut h[108..116], 0);
        tar_octal(&mut h[116..124], 0);
        tar_octal(&mut h[124..136], e.data.len() as u64);
        tar_octal(&mut h[136..148], 0);
        h[148..156].fill(b' ');
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u64 = h.iter().map(|b| *b as u64).sum();
        tar_octal(&mut h[148..156], sum);
        f.write_all(&h)
            .and_then(|_| f.write_all(&e.data))
            .map_err(|e| e.to_string())?;
        let pad = (512 - e.data.len() % 512) % 512;
        f.write_all(&vec![0; pad]).map_err(|e| e.to_string())?;
    }
    f.write_all(&[0; 1024]).map_err(|e| e.to_string())
}
#[cfg(target_os = "linux")]
fn tar_octal(field: &mut [u8], value: u64) {
    let s = format!("{:0width$o}\0", value, width = field.len() - 1);
    field.copy_from_slice(&s.as_bytes()[s.len() - field.len()..]);
}
fn export(name: &str, out: &std::path::Path, paths: &ResolvedPaths) -> u8 {
    #[cfg(target_os = "linux")]
    let result = transfer_client(name, paths).and_then(|client| {
        let entries = client
            .export_diff(Duration::from_secs(300))
            .map_err(|e| e.to_string())?;
        write_export_tar(out, &entries)
    });
    #[cfg(not(target_os = "linux"))]
    let result = transfer_client(name, paths).and_then(|client| transfer::export(&client, out));
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("export-diff: {e}");
            126
        }
    }
}
fn status(name: &str, paths: &ResolvedPaths) -> u8 {
    let (pid, image, state) = match read_instance(name, paths) {
        Ok((_, i)) => {
            let state = if !process_alive(i.pid) {
                "stopped"
            } else {
                #[cfg(target_os = "linux")]
                let rpc = client_for_instance(name, &i)
                    .is_some_and(|client| client.probe(Duration::from_secs(1)).is_ok());
                #[cfg(not(target_os = "linux"))]
                let rpc = UnixSocketDialer::new(i.socket_path)
                    .ok()
                    .map(SerialRpcClient::new)
                    .is_some_and(|client| client.probe(Duration::from_secs(1)).is_ok());
                if rpc { "running" } else { "unknown" }
            };
            (Some(i.pid), Some(i.image), state)
        }
        Err(e) if e.starts_with("invalid instance name") => {
            eprintln!("{e}");
            return 129;
        }
        Err(_) => (None, None, "unknown"),
    };
    println!(
        "{}",
        serde_json::json!({"name":name,"state":state,"pid":pid,"image":image})
    );
    if state == "unknown" { 129 } else { 0 }
}
fn process_alive(pid: u32) -> bool {
    unsafe {
        libc::kill(pid as i32, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}
#[cfg(target_os = "linux")]
fn client_for_instance(name: &str, i: &Instance) -> Option<SerialRpcClient<HostDialer>> {
    let d = if i
        .socket_path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("fc-vsock-"))
    {
        HostDialer::Firecracker(firecracker::VsockDialer::new(
            i.socket_path.clone(),
            firecracker::cid_for(name),
            1024,
        ))
    } else {
        HostDialer::Unix(UnixSocketDialer::new(i.socket_path.clone()).ok()?)
    };
    Some(SerialRpcClient::new(d))
}
/// Stop an instance, treating successful SIGKILL delivery as termination.
/// A process owned by an external parent may remain as a zombie until that
/// parent reaps it; vmicro cannot observe or act on that residual state.
fn stop(name: &str, paths: &ResolvedPaths) -> u8 {
    let (dir, instance) = match read_instance(name, paths) {
        Ok(v) => v,
        Err(e) if e.starts_with("unknown instance") => return 0,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let pid = instance.pid as i32;
    let signal = |target, sig| unsafe { libc::kill(target, sig) };
    // Group signalling covers helpers, while direct signalling handles relays
    // that deliberately run in their own session (and group-kill EPERM).
    let _ = signal(-pid, libc::SIGTERM);
    let _ = signal(pid, libc::SIGTERM);
    let alive = || unsafe {
        if libc::kill(pid, 0) == 0 {
            Ok(true)
        } else {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => Ok(false),
                Some(libc::EPERM) => Err(()),
                _ => Err(()),
            }
        }
    };
    let mut dead = false;
    for _ in 0..20 {
        match alive() {
            Ok(false) => {
                dead = true;
                break;
            }
            Err(()) => break,
            Ok(true) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    if !dead {
        if signal(pid, libc::SIGKILL) == 0 {
            dead = true;
        } else {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => dead = true,
                Some(libc::EPERM) => {
                    eprintln!("failed to stop instance {name}: permission denied sending SIGKILL");
                    return 1;
                }
                _ => {
                    eprintln!("failed to stop instance {name}: could not send SIGKILL");
                    return 1;
                }
            }
        }
    }
    if !dead {
        eprintln!("failed to stop instance {name}: process is still alive or inaccessible");
        return 1;
    }
    let _ = std::fs::remove_file(&instance.socket_path);
    #[cfg(target_os = "linux")]
    if instance
        .socket_path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("fc-vsock-"))
    {
        let ip = PathBuf::from("ip");
        let _ = std::process::Command::new(ip)
            .args(["netns", "del", &format!("vmicro-{name}")])
            .status();
    }
    let _ = std::fs::remove_file(dir.join("instance.json"));
    0
}
#[cfg(target_os = "linux")]
fn exec(name: &str, timeout_ms: u64, argv: Vec<std::ffi::OsString>, paths: &ResolvedPaths) -> u8 {
    let (_, instance) = match read_instance(name, paths) {
        Ok(v) => v,
        Err(e) if e.starts_with("unknown instance") => {
            eprintln!("{e}");
            return 129;
        }
        Err(e) => {
            eprintln!("{e}");
            return 126;
        }
    };
    let Some(client) = client_for_instance(name, &instance) else {
        eprintln!("RPC dialer setup failed");
        return 126;
    };
    exec_with_client(client, timeout_ms, argv)
}
#[cfg(not(target_os = "linux"))]
fn exec(name: &str, timeout_ms: u64, argv: Vec<std::ffi::OsString>, paths: &ResolvedPaths) -> u8 {
    let (_, instance) = match read_instance(name, paths) {
        Ok(v) => v,
        Err(e) if e.starts_with("unknown instance") => {
            eprintln!("{e}");
            return 129;
        }
        Err(e) => {
            eprintln!("{e}");
            return 126;
        }
    };
    let dialer = match UnixSocketDialer::new(instance.socket_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            return 126;
        }
    };
    let client = SerialRpcClient::new(dialer);
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        eprintln!("stdin: {e}");
        return 126;
    }
    let timeout = Duration::from_millis(timeout_ms);
    let limits = ExecLimits {
        timeout,
        max_stdin_bytes: micro_rpc::MAX_FRAME_BYTES,
        max_stdout_bytes: micro_rpc::MAX_FRAME_BYTES,
        max_stderr_bytes: micro_rpc::MAX_FRAME_BYTES,
    };
    match client.exec(&argv, Some(&input), limits) {
        Ok(out) => {
            let _ = std::io::stdout().write_all(&out.stdout);
            let _ = std::io::stderr().write_all(&out.stderr);
            out.exit_code.min(125)
        }
        Err(e) => {
            let message = e.to_string();
            eprintln!("exec: {message}");
            if message.contains("timed out") || message.contains("deadline exceeded") {
                128
            } else if message.contains("cannot stat")
                || message.contains("connect to")
                || message.contains("cannot exec argv[0]")
            {
                127
            } else if message.contains("relay reported an error") {
                if message.to_ascii_lowercase().contains("not found")
                    || message.to_ascii_lowercase().contains("no such file")
                {
                    127
                } else {
                    126
                }
            } else {
                126
            }
        }
    }
}
#[cfg(target_os = "linux")]
fn exec_with_client<D: micro_rpc::ByteStreamDialer>(
    client: SerialRpcClient<D>,
    timeout_ms: u64,
    argv: Vec<std::ffi::OsString>,
) -> u8 {
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        eprintln!("stdin: {e}");
        return 126;
    }
    let limits = ExecLimits {
        timeout: Duration::from_millis(timeout_ms),
        max_stdin_bytes: micro_rpc::MAX_FRAME_BYTES,
        max_stdout_bytes: micro_rpc::MAX_FRAME_BYTES,
        max_stderr_bytes: micro_rpc::MAX_FRAME_BYTES,
    };
    match client.exec(&argv, Some(&input), limits) {
        Ok(out) => {
            let _ = std::io::stdout().write_all(&out.stdout);
            let _ = std::io::stderr().write_all(&out.stderr);
            out.exit_code.min(125)
        }
        Err(e) => {
            eprintln!("exec: {e}");
            if e.to_string().contains("timed out") {
                128
            } else {
                126
            }
        }
    }
}

// Small std-only SHA-256 implementation so --version hashes the executable
// without adding a runtime dependency.
fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (state, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *state = state.wrapping_add(value);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        ForwardSpec, SpawnInput, forwarded_cmdline, resolve_spawn_spec, sha256_hex,
        validate_forwards, version_line,
    };

    #[test]
    fn sha256_matches_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn version_has_package_version_and_sha256() {
        let version = version_line();
        let fields: Vec<_> = version.split_whitespace().collect();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0], "vmicro");
        assert_eq!(fields[1], env!("CARGO_PKG_VERSION"));
        assert!(fields[2].strip_prefix("sha256-").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        }));
    }

    #[test]
    fn spawn_image_resolution_and_validation() {
        let root = std::env::temp_dir().join(format!("vmicro-spec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let input = |image: &std::path::Path| SpawnInput {
            name: "demo".into(),
            image: Some(image.to_path_buf()),
            kernel: None,
            rootfs: None,
            initrd: None,
            overlay: None,
            cpu: 2,
            memory_mb: 512,
            vsock_socket: "/tmp/demo.sock".into(),
            vsock_port_id: None,
            owner_run_id: None,
            forwards: vec![],
        };
        std::fs::write(root.join("vmlinux"), b"kernel").unwrap();
        std::fs::write(root.join("rootfs.ext4"), b"rootfs").unwrap();
        let (kernel, rootfs, _) = resolve_spawn_spec(input(&root)).unwrap();
        assert_eq!(kernel, root.join("vmlinux"));
        assert_eq!(rootfs, root.join("rootfs.ext4"));
        std::fs::remove_file(root.join("rootfs.ext4")).unwrap();
        assert!(
            resolve_spawn_spec(input(&root))
                .unwrap_err()
                .contains("rootfs.ext4")
        );
        let mut bad = input(&root);
        bad.kernel = Some("kernel".into());
        assert!(resolve_spawn_spec(bad).unwrap_err().contains("image OR"));
        let mut bad = input(&root);
        bad.vsock_socket.clear();
        assert!(
            resolve_spawn_spec(bad)
                .unwrap_err()
                .contains("vsock_socket")
        );
        let mut bad = input(&root);
        bad.cpu = 0;
        assert!(resolve_spawn_spec(bad).unwrap_err().contains("cpu"));
        let mut bad = input(&root);
        bad.memory_mb = 0;
        assert!(resolve_spawn_spec(bad).unwrap_err().contains("memory_mb"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn forward_spec_validation_and_cmdline() {
        let good = vec![ForwardSpec {
            port: 2375,
            guest_socket: "/run/docker.sock".into(),
        }];
        validate_forwards(&good).unwrap();
        assert!(
            forwarded_cmdline(&good)
                .unwrap()
                .contains("--forward 2375:/run/docker.sock")
        );
        for bad in [
            vec![ForwardSpec {
                port: 1024,
                guest_socket: "/a".into(),
            }],
            vec![ForwardSpec {
                port: 2375,
                guest_socket: "relative".into(),
            }],
            vec![
                ForwardSpec {
                    port: 2375,
                    guest_socket: "/a".into(),
                },
                ForwardSpec {
                    port: 2375,
                    guest_socket: "/b".into(),
                },
            ],
            (0..9)
                .map(|i| ForwardSpec {
                    port: 2000 + i,
                    guest_socket: format!("/{i}"),
                })
                .collect(),
        ] {
            assert!(validate_forwards(&bad).is_err());
        }
    }
}
