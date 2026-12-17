//! Windows Hyper-V model and retained, inactive provider implementation.
//!
//! The model has unit tests. Native effects remain excluded until the
//! Windows ownership and rollback contract has been implemented and tested.

#[cfg(any())]
use std::path::Path;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub name: String,
    pub image: PathBuf,
    pub overlay: PathBuf,
    pub cpu: u32,
    pub memory_mb: u32,
}

pub fn vm_name(name: &str) -> String {
    format!("vmicro-{name}")
}

pub fn console_pipe(name: &str) -> String {
    format!(r"\\.\pipe\vmicro-{name}-console")
}

pub fn rpc_pipe(name: &str) -> PathBuf {
    PathBuf::from(format!(r"\\.\pipe\vmicro-{name}"))
}

/// Stable service UUID shared with the Linux guest's `--hypervsock-service`.
/// This is a deterministic UUID-shaped name hash (not a security primitive).
pub fn service_id(name: &str) -> [u8; 16] {
    let mut a = 0xcbf29ce484222325u64;
    let mut b = 0x84222325cbf29ce4u64;
    for byte in name.bytes() {
        a = (a ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        b = (b ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        b ^= a.rotate_left(17);
    }
    let mut out = [0; 16];
    out[..8].copy_from_slice(&a.to_be_bytes());
    out[8..].copy_from_slice(&b.to_be_bytes());
    out[6] = (out[6] & 0x0f) | 0x50;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

pub fn format_guid(bytes: &[u8; 16]) -> String {
    let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

pub fn spawn_argv(spec: &SpawnSpec) -> Result<Vec<Vec<String>>, String> {
    let parent = spec.image.join("rootfs.vhdx");
    let esp = spec.image.join("boot-esp.vhdx");
    if !parent.is_file() {
        return Err(format!("image missing required file: {}", parent.display()));
    }
    if !esp.is_file() {
        return Err(format!("image missing required file: {}", esp.display()));
    }
    let name = vm_name(&spec.name);
    Ok(vec![
        vec![
            "New-VHD".into(),
            "-Differencing".into(),
            "-ParentPath".into(),
            parent.display().to_string(),
            "-Path".into(),
            spec.overlay.display().to_string(),
        ],
        vec![
            "New-VM".into(),
            "-Name".into(),
            name.clone(),
            "-Generation".into(),
            "2".into(),
            "-VHDPath".into(),
            spec.overlay.display().to_string(),
            "-MemoryStartupBytes".into(),
            format!("{}MB", spec.memory_mb),
            "-ProcessorCount".into(),
            spec.cpu.to_string(),
        ],
        vec![
            "Disconnect-VMNetworkAdapter".into(),
            "-VMName".into(),
            name.clone(),
        ],
        vec![
            "Set-VMComPort".into(),
            "-VMName".into(),
            name.clone(),
            "-Path".into(),
            console_pipe(&spec.name),
        ],
        vec!["Start-VM".into(), "-Name".into(), name],
    ])
}

pub fn stop_argv(name: &str) -> Vec<Vec<String>> {
    vec![vec![
        "Stop-VM".into(),
        "-Name".into(),
        vm_name(name),
        "-TurnOff".into(),
        "-Force".into(),
    ]]
}

#[cfg(any())]
mod runtime {
    use super::*;
    use std::{
        process::{Command, Stdio},
        time::Duration,
    };

    pub fn invoke(powershell: &Path, argv: &[String], state: &Path) -> Result<(), String> {
        crate::append_log(state, &format!("vmicro: powershell argv={argv:?}"));
        let mut child = Command::new(powershell)
            .args(["-NoProfile", "-Command"])
            .args(argv)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start PowerShell: {e}"))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("PowerShell failed: {status}"))
                };
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("PowerShell call timed out after 60 seconds".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn spawn(spec: &SpawnSpec, state: &Path, powershell: &Path) -> Result<(), String> {
        let commands = spawn_argv(spec)?;
        let service = service_id(&spec.name);
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot locate vmicro executable: {e}"))?;
        let mut bridge = Command::new(exe)
            .arg("__hyperv-bridge")
            .arg(&spec.name)
            .arg(format_guid(&service))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start Hyper-V socket bridge: {e}"))?;
        std::thread::sleep(Duration::from_millis(500));
        if let Some(status) = bridge.try_wait().map_err(|e| e.to_string())? {
            return Err(format!(
                "Hyper-V socket bridge exited before VM start: {status}"
            ));
        }
        for argv in commands {
            invoke(powershell, &argv, state)?;
        }
        Ok(())
    }

    pub fn stop(name: &str, state: &Path, powershell: &Path) -> Result<(), String> {
        for argv in stop_argv(name) {
            invoke(powershell, &argv, state)?;
        }
        Ok(())
    }
}

#[cfg(any())]
pub fn bridge_main(name: &str, service: &[u8; 16]) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::raw::{c_char, c_int};
    #[repr(C)]
    struct WsaData {
        _data: [u8; 408],
    }
    #[repr(C)]
    struct SockAddrHv {
        family: u16,
        reserved: u16,
        vmid: [u8; 16],
        service: [u8; 16],
    }
    #[link(name = "Ws2_32")]
    unsafe extern "system" {
        fn WSAStartup(version: u16, data: *mut WsaData) -> c_int;
        fn socket(af: c_int, kind: c_int, protocol: c_int) -> usize;
        fn bind(s: usize, addr: *const SockAddrHv, len: c_int) -> c_int;
        fn listen(s: usize, backlog: c_int) -> c_int;
        fn accept(s: usize, addr: *mut c_char, len: *mut c_int) -> usize;
        fn recv(s: usize, buf: *mut c_char, len: c_int, flags: c_int) -> c_int;
        fn send(s: usize, buf: *const c_char, len: c_int, flags: c_int) -> c_int;
        fn shutdown(s: usize, how: c_int) -> c_int;
        fn closesocket(s: usize) -> c_int;
    }
    let mut data = WsaData { _data: [0; 408] };
    if unsafe { WSAStartup(0x0202, &mut data) } != 0 {
        return Err("WSAStartup failed".into());
    }
    let listener = unsafe { socket(43, 1, 0) };
    if listener == usize::MAX {
        return Err("AF_HYPERV socket unavailable".into());
    }
    let addr = SockAddrHv {
        family: 43,
        reserved: 0,
        vmid: [0; 16],
        service: *service,
    };
    if unsafe { bind(listener, &addr, std::mem::size_of::<SockAddrHv>() as c_int) } != 0
        || unsafe { listen(listener, 16) } != 0
    {
        unsafe {
            closesocket(listener);
        }
        return Err(format!(
            "cannot bind Hyper-V socket service {}",
            format_guid(service)
        ));
    }
    loop {
        let socket = unsafe { accept(listener, std::ptr::null_mut(), std::ptr::null_mut()) };
        if socket == usize::MAX {
            continue;
        }
        let mut pipe = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(rpc_pipe(name))
        {
            Ok(file) => file,
            Err(_) => {
                unsafe {
                    closesocket(socket);
                }
                continue;
            }
        };
        let raw = socket;
        let pipe_read = match pipe.try_clone() {
            Ok(v) => v,
            Err(_) => {
                unsafe {
                    closesocket(socket);
                }
                continue;
            }
        };
        let outbound = std::thread::spawn(move || {
            let mut reader = pipe_read;
            let mut buf = [0u8; 16384];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let sent = unsafe { send(raw, buf.as_ptr().cast(), n as c_int, 0) };
                        if sent <= 0 {
                            break;
                        }
                    }
                }
            }
            unsafe {
                shutdown(raw, 1);
            }
        });
        let mut buf = [0u8; 16384];
        loop {
            let n = unsafe { recv(socket, buf.as_mut_ptr().cast(), buf.len() as c_int, 0) };
            if n <= 0 {
                break;
            }
            if pipe.write_all(&buf[..n as usize]).is_err() {
                break;
            }
        }
        unsafe {
            shutdown(socket, 2);
            closesocket(socket);
        }
        let _ = outbound.join();
    }
}

#[cfg(any())]
pub use runtime::{spawn as spawn_hyper_v, stop as stop_hyper_v};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plans_hyperv_lifecycle_and_refuses_incomplete_image() {
        let dir = std::env::temp_dir().join(format!("vmicro-hv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = SpawnSpec {
            name: "demo".into(),
            image: dir.clone(),
            overlay: dir.join("overlay.vhdx"),
            cpu: 2,
            memory_mb: 512,
        };
        assert!(spawn_argv(&spec).unwrap_err().contains("rootfs.vhdx"));
        std::fs::write(dir.join("rootfs.vhdx"), b"vhd").unwrap();
        std::fs::write(dir.join("boot-esp.vhdx"), b"esp").unwrap();
        assert_eq!(
            spawn_argv(&spec).unwrap(),
            vec![
                vec![
                    "New-VHD",
                    "-Differencing",
                    "-ParentPath",
                    dir.join("rootfs.vhdx").to_string_lossy().as_ref(),
                    "-Path",
                    dir.join("overlay.vhdx").to_string_lossy().as_ref()
                ],
                vec![
                    "New-VM",
                    "-Name",
                    "vmicro-demo",
                    "-Generation",
                    "2",
                    "-VHDPath",
                    dir.join("overlay.vhdx").to_string_lossy().as_ref(),
                    "-MemoryStartupBytes",
                    "512MB",
                    "-ProcessorCount",
                    "2"
                ],
                vec!["Disconnect-VMNetworkAdapter", "-VMName", "vmicro-demo"],
                vec![
                    "Set-VMComPort",
                    "-VMName",
                    "vmicro-demo",
                    "-Path",
                    r"\\.\pipe\vmicro-demo-console"
                ],
                vec!["Start-VM", "-Name", "vmicro-demo"],
            ]
            .into_iter()
            .map(|v: Vec<&str>| v.into_iter().map(str::to_owned).collect())
            .collect::<Vec<Vec<String>>>()
        );
        assert_eq!(
            stop_argv("demo"),
            vec![
                vec!["Stop-VM", "-Name", "vmicro-demo", "-TurnOff", "-Force"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn service_id_is_stable_and_name_specific() {
        assert_eq!(service_id("demo"), service_id("demo"));
        assert_ne!(service_id("demo"), service_id("other"));
        assert_eq!(format_guid(&service_id("demo")).len(), 36);
    }
}
