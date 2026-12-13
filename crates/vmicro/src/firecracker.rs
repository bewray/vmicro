//! Linux Firecracker provider and its host-side vsock UDS adapter.

#![allow(dead_code)] // Linux-only provider code is not referenced by macOS builds.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub name: String,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub overlay: Option<PathBuf>,
    pub cpu: u32,
    pub memory_mb: u32,
}

pub fn netns_argv(name: &str) -> Vec<String> {
    vec!["netns".into(), "add".into(), format!("vmicro-{name}")]
}

pub fn jailer_argv(name: &str, fc: &Path, chroot: &Path, uid: u32, gid: u32) -> Vec<String> {
    vec![
        "--id".into(),
        name.into(),
        "--exec-file".into(),
        fc.display().to_string(),
        "--uid".into(),
        uid.to_string(),
        "--gid".into(),
        gid.to_string(),
        "--chroot".into(),
        chroot.display().to_string(),
        "--netns".into(),
        format!("/run/netns/vmicro-{name}"),
        "--daemonize".into(),
    ]
}

pub fn boot_json(kernel: &Path) -> serde_json::Value {
    serde_json::json!({"kernel_image_path":kernel,"boot_args":"console=ttyS0 reboot=k panic=1 pci=off i8042.noaux quiet init=/vmagent --vsock"})
}
pub fn machine_json(cpu: u32, memory: u32) -> serde_json::Value {
    serde_json::json!({"vcpu_count":cpu,"mem_size_mib":memory})
}
pub fn drive_json(path: &Path, read_only: bool) -> serde_json::Value {
    serde_json::json!({"drive_id":if read_only {"rootfs"} else {"workspace"},"path_on_host":path,"is_root_device":read_only,"is_read_only":read_only})
}
pub fn vsock_json(cid: u32, path: &Path) -> serde_json::Value {
    serde_json::json!({"guest_cid":cid,"uds_path":path})
}

pub fn cid_for(name: &str) -> u32 {
    3 + name.bytes().fold(2166136261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    }) % 29
}

#[cfg(target_os = "linux")]
fn resolve_executable(path: &Path, label: &str) -> Result<PathBuf, String> {
    let candidates = if path.components().count() > 1 {
        vec![path.to_path_buf()]
    } else {
        std::env::var_os("PATH")
            .unwrap_or_default()
            .to_string_lossy()
            .split(':')
            .map(|dir| PathBuf::from(dir).join(path))
            .collect()
    };
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("{label} binary is missing: {}", path.display()))
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    spec: &SpawnSpec,
    state: &Path,
    fc: &Path,
    jailer: &Path,
    ip: &Path,
    mkfs: &Path,
    uid: u32,
    gid: u32,
) -> Result<(u32, PathBuf), String> {
    use std::process::Command;
    let fc = resolve_executable(fc, "firecracker")?;
    let jailer = resolve_executable(jailer, "jailer")?;
    let ip = resolve_executable(ip, "ip")?;
    let mkfs = resolve_executable(mkfs, "mkfs.ext4")?;
    for (label, p) in [
        ("firecracker", &fc),
        ("jailer", &jailer),
        ("ip", &ip),
        ("mkfs.ext4", &mkfs),
    ] {
        if !p.is_file() {
            return Err(format!("{label} binary is missing: {}", p.display()));
        }
    }
    for p in [&spec.kernel, &spec.rootfs] {
        if !p.is_file() {
            return Err(format!("required image file is missing: {}", p.display()));
        }
    }
    std::fs::create_dir_all(state)
        .map_err(|e| format!("cannot create Firecracker state directory: {e}"))?;
    let add = Command::new(&ip)
        .args(netns_argv(&spec.name))
        .output()
        .map_err(|e| format!("cannot run ip netns add: {e}"))?;
    if !add.status.success()
        && !String::from_utf8_lossy(&add.stderr)
            .to_ascii_lowercase()
            .contains("exists")
    {
        return Err("netns-add-failed: ip netns add failed".into());
    }
    let workspace = state.join(format!("workspace-{}.ext4", spec.name));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&workspace)
        .map_err(|e| format!("cannot create workspace disk: {e}"))?;
    file.set_len(2 * 1024 * 1024 * 1024)
        .map_err(|e| format!("cannot size workspace disk: {e}"))?;
    let out = Command::new(&mkfs)
        .args([
            "-F",
            workspace.to_str().ok_or("workspace path is not UTF-8")?,
        ])
        .output()
        .map_err(|e| format!("cannot run mkfs.ext4: {e}"))?;
    if !out.status.success() {
        return Err("workspace-format-failed: mkfs.ext4 failed".into());
    }
    let chroot = state.join(format!("jail-{}", spec.name));
    let args = jailer_argv(&spec.name, &fc, &chroot, uid, gid);
    let child = Command::new(&jailer)
        .args(args)
        .spawn()
        .map_err(|e| format!("cannot start jailer: {e}"))?;
    let pid = child.id();
    let fc_socket = chroot.join("firecracker").join("run/firecracker.socket");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !fc_socket.exists() {
        if std::time::Instant::now() > deadline {
            return Err("firecracker-socket-timeout: control socket did not appear".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let vsock = state.join(format!("fc-vsock-{}", spec.name));
    let cid = cid_for(&spec.name);
    let mut stream = std::os::unix::net::UnixStream::connect(&fc_socket)
        .map_err(|e| format!("cannot connect Firecracker API: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    stream
        .set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    let calls = [
        ("/boot-source", boot_json(&spec.kernel)),
        ("/machine-config", machine_json(spec.cpu, spec.memory_mb)),
        ("/drives/rootfs", drive_json(&spec.rootfs, true)),
        ("/drives/workspace", drive_json(&workspace, false)),
        ("/vsock", vsock_json(cid, &vsock)),
        (
            "/actions",
            serde_json::json!({"action_type":"InstanceStart"}),
        ),
    ];
    for (uri, body) in calls {
        let body = serde_json::to_vec(&body).unwrap();
        let req = format!(
            "PUT {uri} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        use std::io::{Read, Write};
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.write_all(&body))
            .map_err(|e| format!("firecracker-api-write-failed: {e}"))?;
        let mut response = Vec::new();
        let mut byte = [0];
        while !response.ends_with(b"\r\n\r\n") {
            stream
                .read_exact(&mut byte)
                .map_err(|e| format!("firecracker-api-read-failed: {e}"))?;
            response.push(byte[0]);
            if response.len() > 8192 {
                return Err("firecracker-api-invalid-response: headers too large".into());
            }
        }
        let line = String::from_utf8_lossy(&response);
        let code = line
            .split_whitespace()
            .nth(1)
            .unwrap_or("0")
            .parse::<u16>()
            .unwrap_or(0);
        if !(200..300).contains(&code) {
            return Err(format!(
                "firecracker-api-http-{code}: endpoint {uri} rejected"
            ));
        }
        let len = line
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        let mut discard = vec![0; len];
        stream
            .read_exact(&mut discard)
            .map_err(|e| format!("firecracker-api-read-failed: {e}"))?;
    }
    Ok((pid, vsock))
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    _: &SpawnSpec,
    _: &Path,
    _: &Path,
    _: &Path,
    _: &Path,
    _: &Path,
    _: u32,
    _: u32,
) -> Result<(u32, PathBuf), String> {
    Err("firecracker provider is linux-only".into())
}

// firecracker vsock protocol (published): each packet has an 8-byte LE
// {op,len} header. REQUEST carries a 24-byte address payload; RESPONSE echoes
// the address, and subsequent stream data uses RW packets.
const VSOCK_REQUEST: u32 = 1;
const VSOCK_RESPONSE: u32 = 2;
const VSOCK_RST: u32 = 3;
const VSOCK_RW: u32 = 4;
const VSOCK_CREDIT_UPDATE: u32 = 6;
const VSOCK_HEADER_LEN: usize = 8;
const VSOCK_CONNECT_LEN: usize = 24;
pub struct VsockDialer {
    path: PathBuf,
    cid: u32,
    port: u32,
}
impl VsockDialer {
    pub fn new(path: PathBuf, cid: u32, port: u32) -> Self {
        Self { path, cid, port }
    }
}
pub struct VsockStream {
    socket: std::os::unix::net::UnixStream,
    read_buf: Vec<u8>,
    read_offset: usize,
}
impl std::io::Read for VsockStream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        loop {
            if self.read_offset < self.read_buf.len() {
                let n = b.len().min(self.read_buf.len() - self.read_offset);
                b[..n].copy_from_slice(&self.read_buf[self.read_offset..self.read_offset + n]);
                self.read_offset += n;
                if self.read_offset == self.read_buf.len() {
                    self.read_buf.clear();
                    self.read_offset = 0;
                }
                return Ok(n);
            }
            let (op, len) = read_vsock_header(&mut self.socket)?;
            match op {
                VSOCK_RW => {
                    self.read_buf.resize(len, 0);
                    self.socket.read_exact(&mut self.read_buf)?;
                    if len == 0 {
                        continue;
                    }
                }
                VSOCK_CREDIT_UPDATE => {
                    discard_vsock_payload(&mut self.socket, len)?;
                }
                VSOCK_RST => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "Firecracker vsock reset",
                    ));
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("unexpected Firecracker vsock op {op}"),
                    ));
                }
            }
        }
    }
}
impl std::io::Write for VsockStream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        write_vsock_packet(&mut self.socket, VSOCK_RW, b)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::Write::flush(&mut self.socket)
    }
}
impl micro_rpc::ByteStream for VsockStream {
    fn set_deadline(&mut self, d: std::time::Instant) -> std::io::Result<()> {
        let t = d
            .saturating_duration_since(std::time::Instant::now())
            .max(std::time::Duration::from_millis(1));
        self.socket.set_read_timeout(Some(t))?;
        self.socket.set_write_timeout(Some(t))
    }
}
impl micro_rpc::ByteStreamDialer for VsockDialer {
    type Stream = VsockStream;
    fn dial(&self, d: std::time::Instant) -> std::io::Result<VsockStream> {
        use std::io::Read;
        if std::time::Instant::now() >= d {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "vsock dial deadline",
            ));
        }
        let mut s = std::os::unix::net::UnixStream::connect(&self.path)?;
        let mut p = Vec::with_capacity(VSOCK_CONNECT_LEN);
        p.extend_from_slice(&0u64.to_le_bytes());
        p.extend_from_slice(&u64::from(self.cid).to_le_bytes());
        let src_port = ephemeral_vsock_port();
        p.extend_from_slice(&src_port.to_le_bytes());
        p.extend_from_slice(&self.port.to_le_bytes());
        write_vsock_packet(&mut s, VSOCK_REQUEST, &p)?;
        let timeout = d
            .saturating_duration_since(std::time::Instant::now())
            .max(std::time::Duration::from_millis(1));
        s.set_read_timeout(Some(timeout))?;
        let (op, len) = read_vsock_header(&mut s)?;
        if op == VSOCK_RST {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "Firecracker rejected vsock connection",
            ));
        }
        if op != VSOCK_RESPONSE || len != VSOCK_CONNECT_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid Firecracker vsock RESPONSE",
            ));
        }
        let mut response = [0u8; VSOCK_CONNECT_LEN];
        s.read_exact(&mut response)?;
        if u64::from_le_bytes(response[0..8].try_into().unwrap()) != 0
            || u64::from_le_bytes(response[8..16].try_into().unwrap()) != u64::from(self.cid)
            || u32::from_le_bytes(response[16..20].try_into().unwrap()) != src_port
            || u32::from_le_bytes(response[20..24].try_into().unwrap()) != self.port
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Firecracker vsock RESPONSE address mismatch",
            ));
        }
        Ok(VsockStream {
            socket: s,
            read_buf: Vec::new(),
            read_offset: 0,
        })
    }
}

fn ephemeral_vsock_port() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(49152);
    49152 + (NEXT.fetch_add(1, Ordering::Relaxed) - 49152) % (65536 - 49152)
}

fn write_vsock_packet(
    s: &mut std::os::unix::net::UnixStream,
    op: u32,
    payload: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    let len = u32::try_from(payload.len()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "vsock packet too large")
    })?;
    s.write_all(&op.to_le_bytes())?;
    s.write_all(&len.to_le_bytes())?;
    s.write_all(payload)
}

fn read_vsock_header(s: &mut std::os::unix::net::UnixStream) -> std::io::Result<(u32, usize)> {
    use std::io::Read;
    let mut h = [0u8; VSOCK_HEADER_LEN];
    s.read_exact(&mut h)?;
    let len = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
    Ok((u32::from_le_bytes(h[0..4].try_into().unwrap()), len))
}

fn discard_vsock_payload(
    s: &mut std::os::unix::net::UnixStream,
    len: usize,
) -> std::io::Result<()> {
    use std::io::Read;
    let mut remaining = len;
    let mut buf = [0u8; 1024];
    while remaining > 0 {
        let n = remaining.min(buf.len());
        s.read_exact(&mut buf[..n])?;
        remaining -= n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn argv_and_json_shapes() {
        assert_eq!(netns_argv("demo"), ["netns", "add", "vmicro-demo"]);
        assert_eq!(
            jailer_argv("x", Path::new("/fc"), Path::new("/jail"), 1000, 1000),
            [
                "--id",
                "x",
                "--exec-file",
                "/fc",
                "--uid",
                "1000",
                "--gid",
                "1000",
                "--chroot",
                "/jail",
                "--netns",
                "/run/netns/vmicro-x",
                "--daemonize"
            ]
        );
        let b = boot_json(Path::new("/img/vmlinux"));
        assert_eq!(b["kernel_image_path"], "/img/vmlinux");
        assert!(
            b["boot_args"]
                .as_str()
                .unwrap()
                .contains("init=/vmagent --vsock")
        );
        assert_eq!(
            machine_json(2, 512),
            serde_json::json!({"vcpu_count":2,"mem_size_mib":512})
        );
        assert_eq!(drive_json(Path::new("/root"), true)["is_read_only"], true);
        assert_eq!(vsock_json(3, Path::new("/sock"))["guest_cid"], 3);
    }

    #[cfg(unix)]
    #[test]
    fn vsock_connect_handshake_then_rw_stream() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        let path =
            std::env::temp_dir().join(format!("vmicro-fc-vsock-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let peer = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut h = [0; 8];
            s.read_exact(&mut h).unwrap();
            assert_eq!(
                u32::from_le_bytes(h[..4].try_into().unwrap()),
                VSOCK_REQUEST
            );
            let len = u32::from_le_bytes(h[4..].try_into().unwrap());
            assert_eq!(len, 24);
            let mut p = vec![0; len as usize];
            s.read_exact(&mut p).unwrap();
            assert_eq!(u64::from_le_bytes(p[0..8].try_into().unwrap()), 0);
            assert_eq!(u64::from_le_bytes(p[8..16].try_into().unwrap()), 7);
            assert!((49152..65536).contains(&u32::from_le_bytes(p[16..20].try_into().unwrap())));
            assert_eq!(u32::from_le_bytes(p[20..24].try_into().unwrap()), 1024);
            assert_eq!(VSOCK_HEADER_LEN + len as usize, 32);
            s.write_all(&VSOCK_RESPONSE.to_le_bytes()).unwrap();
            s.write_all(&24u32.to_le_bytes()).unwrap();
            s.write_all(&p).unwrap();
            let (op, len) = read_vsock_header(&mut s).unwrap();
            assert_eq!(op, VSOCK_RW);
            assert_eq!(len, 4);
            let mut b = [0; 4];
            s.read_exact(&mut b).unwrap();
            assert_eq!(&b, b"ping");
            s.write_all(&VSOCK_RW.to_le_bytes()).unwrap();
            s.write_all(&2u32.to_le_bytes()).unwrap();
            s.write_all(b"po").unwrap();
            s.write_all(&VSOCK_RW.to_le_bytes()).unwrap();
            s.write_all(&2u32.to_le_bytes()).unwrap();
            s.write_all(b"ng").unwrap();
        });
        let d = VsockDialer::new(path.clone(), 7, 1024);
        let mut s = micro_rpc::ByteStreamDialer::dial(
            &d,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .unwrap();
        use micro_rpc::ByteStream;
        s.set_deadline(std::time::Instant::now() + std::time::Duration::from_secs(2))
            .unwrap();
        s.write_all(b"ping").unwrap();
        let mut b = [0; 4];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"pong");
        peer.join().unwrap();
        let _ = std::fs::remove_file(path);
    }
}
