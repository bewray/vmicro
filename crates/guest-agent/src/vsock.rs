//! AF_VSOCK transport for the VZ runtime: the guest agent dials the HOST
//! side of the guest's virtio-socket device and serves the same framed
//! protocol as the console mode. The macOS helper
//! (`helpers/vz-micro`, see `docs/vz-helper.md`) registers a listener on
//! the guest vsock control port and bridges each accepted connection to an
//! AF_UNIX socket on the host, so this module is the guest half of that
//! bridge: socket(AF_VSOCK) + connect to CID 2 (`VMADDR_CID_HOST`), then
//! `serve_stream` over the connected fd.
//!
//! The dial is bounded-retry: the helper arms its vsock listener only
//! after `VZVirtualMachine.start`, so a guest that dials earlier is
//! refused and MUST retry (`RETRY_INTERVAL` / `CONNECT_BUDGET`). Giving up
//! is never fatal for the agent — the binary logs to stderr and falls back
//! to console stdio serving, because as PID 1 the agent must never exit on
//! a dial failure.
//!
//! Only the syscall layer is linux-gated (`target_os = "linux"`); the
//! endpoint/port validation and the `sockaddr_vm` layout reproduction are
//! compiled and unit-tested on every unix host. No other platform dials
//! AF_VSOCK at runtime (`SUPPORTED` is false there).

use std::io;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// The default control port: the VZ helper bridge registers its listener
/// on guest vsock port 1024 (the spawn spec's `vsock_port_id` default).
pub const DEFAULT_PORT: u32 = 1024;
/// The host CID from the guest's perspective (`VMADDR_CID_HOST` in
/// linux/vm_sockets.h): Virtualization.framework routes guest dials to
/// CID 2 regardless of the guest's own CID.
pub const VMADDR_CID_HOST: u32 = 2;
/// Linux `AF_VSOCK` (40). Reproduced as a plain constant (instead of
/// `libc::AF_VSOCK`) so the sockaddr construction is testable on every
/// host; a linux-only test pins it to `libc::AF_VSOCK`.
pub const AF_VSOCK: u16 = 40;

/// Interval between connect attempts. The helper documents that a guest
/// dial racing its listener setup is refused and must be retried; 250ms
/// makes the post-boot race invisible without spinning the guest CPU.
pub const RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Total connect budget (~120 attempts at [`RETRY_INTERVAL`]). The helper
/// arms the listener right after `VZVirtualMachine.start`, so 30s is
/// generous even under slow boot; exhaustion falls back to console
/// serving in the binary, never to an exit.
pub const CONNECT_BUDGET: Duration = Duration::from_secs(30);

/// Whether this build can dial AF_VSOCK at all: the syscall layer is
/// linux-only, and the binary rejects `--vsock` with a usage error on any
/// other host before a dial is ever attempted.
pub const SUPPORTED: bool = cfg!(target_os = "linux");

/// Parse and validate a `--vsock [port]` CLI value: a decimal u32 that is
/// not 0 (port 0 is not a valid client target). The `Err` text is a usage
/// message.
pub fn parse_port(value: &str) -> Result<u32, String> {
    let port: u32 = value
        .parse()
        .map_err(|_| format!("port {value:?} is not a decimal u32"))?;
    if port == 0 {
        return Err("port 0 is not a valid client target".into());
    }
    Ok(port)
}

/// Validate an already-parsed port for [`connect`].
fn validate_port(port: u32) -> io::Result<()> {
    if port == 0 {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vsock port 0 is not a valid client target",
        ))
    } else {
        Ok(())
    }
}

/// The Linux `struct sockaddr_vm` UAPI layout
/// (`include/uapi/linux/vm_sockets.h`): family, a reserved u16 that must
/// be zero, then port and cid as native-endian (host byte order, unlike
/// `sockaddr_in`) u32, and four trailing zero bytes — 16 bytes total.
/// Reproduced here rather than taken from `libc::sockaddr_vm` so the
/// construction is compiled and unit-tested on every host; the linux
/// syscall layer copies it field-by-field into the libc type.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockAddrVm {
    /// Address family, set to [`AF_VSOCK`].
    pub svm_family: u16,
    /// Reserved ABI field, which must be zero.
    pub svm_reserved1: u16,
    /// Destination vsock port in host byte order.
    pub svm_port: u32,
    /// Destination context identifier in host byte order.
    pub svm_cid: u32,
    /// Reserved trailing bytes, all zero.
    pub svm_zero: [u8; 4],
}

/// Build the connect address for `cid:port`.
pub fn sockaddr_vm(cid: u32, port: u32) -> SockAddrVm {
    SockAddrVm {
        svm_family: AF_VSOCK,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: cid,
        svm_zero: [0; 4],
    }
}

/// Dial the VZ helper bridge: the host CID on the control port.
pub fn connect_host(port: u32) -> io::Result<UnixStream> {
    connect(VMADDR_CID_HOST, port)
}

/// Dial `cid:port`, retrying every [`RETRY_INTERVAL`] for up to
/// [`CONNECT_BUDGET`] (each attempt capped at [`ATTEMPT_TIMEOUT`]). On
/// exhaustion the first attempt's failure is logged here and the last
/// attempt's error is returned wrapped with the dial coordinates; the
/// caller decides the fallback (the binary serves the console instead of
/// exiting).
pub fn connect(cid: u32, port: u32) -> io::Result<UnixStream> {
    validate_port(port)?;
    let deadline = std::time::Instant::now() + CONNECT_BUDGET;
    let mut logged_first = false;
    // Assigned by every iteration before the deadline check reads it.
    let mut last: Option<io::Error>;
    loop {
        match connect_once(cid, port) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                if !logged_first {
                    logged_first = true;
                    eprintln!(
                        "vmagent: vsock CID {cid} port {port} not answering yet ({error}); \
                         retrying every {:?} for up to {:?}",
                        RETRY_INTERVAL, CONNECT_BUDGET
                    );
                }
                last = Some(error);
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            // At least one attempt always precedes this check.
            let last = last.expect("at least one connect attempt was made");
            return Err(io::Error::new(
                last.kind(),
                format!(
                    "vsock connect to CID {cid} port {port} still failing after {CONNECT_BUDGET:?}: {last}"
                ),
            ));
        }
        std::thread::sleep(RETRY_INTERVAL.min(deadline - now));
    }
}

/// One dial attempt, capped at [`ATTEMPT_TIMEOUT`].
#[cfg(target_os = "linux")]
fn connect_once(cid: u32, port: u32) -> io::Result<UnixStream> {
    /// Per-attempt cap for the non-blocking connect: a wedged dial cannot
    /// outlive the overall budget (AF_VSOCK normally refuses instantly).
    const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);

    use std::mem;
    use std::os::unix::io::FromRawFd;
    use std::ptr;

    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut guard = FdGuard(fd);
    unsafe {
        // Close-on-exec: guest EXEC children must never inherit the
        // control fd (an inherited fd would keep the bridge connection
        // alive after the agent's side closed it).
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        // Non-blocking connect so a wedged dial is bounded by the poll
        // below instead of hanging PID 1 forever.
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let addr = sockaddr_vm(cid, port);
    let rc = unsafe {
        libc::connect(
            fd,
            ptr::addr_of!(addr).cast::<libc::sockaddr>(),
            mem::size_of_val(&addr) as libc::socklen_t,
        )
    };
    if rc != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            // ECONNREFUSED before the helper arms its listener is the
            // expected pre-listener race; the retry loop handles it.
            return Err(error);
        }
    }
    // Wait for writability within the attempt cap, then fetch the real
    // result via SO_ERROR (a refused dial arrives as POLLERR with
    // ECONNREFUSED; an established one as POLLOUT with SO_ERROR == 0).
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut poll_fd, 1, ATTEMPT_TIMEOUT.as_millis() as libc::c_int) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    if ready == 0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "connect attempt timed out",
        ));
    }
    let mut so_error: libc::c_int = 0;
    let mut length = mem::size_of::<libc::c_int>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            ptr::addr_of_mut!(so_error).cast(),
            &mut length,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    if so_error != 0 {
        return Err(io::Error::from_raw_os_error(so_error));
    }
    unsafe {
        // Back to blocking I/O for the serve loop (serve_stream reads
        // until a full frame or EOF); CLOEXEC is unaffected by F_SETFL.
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let fd = guard.take();
    // SAFETY: `fd` is an open, connected socket just released by the
    // guard; `UnixStream` takes ownership and closes it on drop. The fd
    // family is irrelevant to reading and writing, which is all
    // `serve_stream` does with it.
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}

/// Owns a raw socket fd across every early-error path of
/// [`connect_once`]; `take` releases it to `UnixStream::from_raw_fd` on
/// success.
#[cfg(target_os = "linux")]
struct FdGuard(libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for FdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
        }
    }
}

#[cfg(target_os = "linux")]
impl FdGuard {
    fn take(&mut self) -> libc::c_int {
        let fd = self.0;
        self.0 = -1;
        fd
    }
}

/// Non-linux hosts never dial AF_VSOCK: `SUPPORTED` is false and the
/// binary refuses `--vsock` up front; this stub keeps the module
/// compilable (and its validation unit-tested) everywhere.
#[cfg(not(target_os = "linux"))]
fn connect_once(_cid: u32, _port: u32) -> io::Result<UnixStream> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "AF_VSOCK is only implemented for linux guests",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_port_accepts_decimal_nonzero() {
        assert_eq!(parse_port("1024"), Ok(DEFAULT_PORT));
        assert_eq!(parse_port("1"), Ok(1));
        assert_eq!(parse_port("65535"), Ok(65535));
        assert_eq!(parse_port(&u32::MAX.to_string()), Ok(u32::MAX));
    }

    #[test]
    fn parse_port_rejects_zero_and_garbage() {
        assert!(parse_port("0").is_err());
        assert!(parse_port("").is_err());
        assert!(parse_port("-1").is_err());
        assert!(parse_port(" 1024").is_err());
        assert!(parse_port("port").is_err());
        assert!(parse_port("4294967296").is_err());
    }

    #[test]
    fn connect_rejects_an_invalid_port_before_any_dial() {
        let error = connect(VMADDR_CID_HOST, 0).expect_err("port 0 must be refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn retry_bounds_match_the_helper_contract() {
        assert_eq!(RETRY_INTERVAL, Duration::from_millis(250));
        assert_eq!(CONNECT_BUDGET, Duration::from_secs(30));
    }

    #[test]
    fn control_endpoint_is_host_cid_and_fixed_port() {
        assert_eq!(DEFAULT_PORT, 1024);
        assert_eq!(VMADDR_CID_HOST, 2);
        let addr = sockaddr_vm(VMADDR_CID_HOST, DEFAULT_PORT);
        assert_eq!(addr.svm_family, AF_VSOCK);
        assert_eq!(addr.svm_family, 40);
        assert_eq!(addr.svm_reserved1, 0);
        assert_eq!(addr.svm_port, 1024);
        assert_eq!(addr.svm_cid, 2);
        assert_eq!(addr.svm_zero, [0; 4]);
    }

    #[test]
    fn sockaddr_vm_is_16_bytes_with_zeroed_tail_and_native_port_cid() {
        assert_eq!(size_of::<SockAddrVm>(), 16);
        let addr = sockaddr_vm(VMADDR_CID_HOST, u32::MAX);
        assert_eq!(addr.svm_port, u32::MAX);
        assert_eq!(addr.svm_cid, VMADDR_CID_HOST);
        assert_eq!(addr.svm_zero, [0u8; 4]);
    }

    /// The syscall layer is linux-only; pin the reproduced constants and
    /// layout to the real UAPI when the crate is built for linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_layout_matches_libc_sockaddr_vm() {
        assert_eq!(AF_VSOCK as libc::c_int, libc::AF_VSOCK);
        assert_eq!(VMADDR_CID_HOST as libc::c_uint, libc::VMADDR_CID_HOST);
        assert_eq!(std::mem::size_of::<libc::sockaddr_vm>(), 16);
        let ours = sockaddr_vm(1, 2);
        let theirs = libc::sockaddr_vm {
            svm_family: ours.svm_family as libc::sa_family_t,
            svm_reserved1: ours.svm_reserved1,
            svm_port: ours.svm_port,
            svm_cid: ours.svm_cid,
            svm_zero: ours.svm_zero,
        };
        assert_eq!(theirs.svm_family, ours.svm_family as libc::sa_family_t);
        assert_eq!(theirs.svm_reserved1, ours.svm_reserved1);
        assert_eq!(theirs.svm_port, ours.svm_port);
        assert_eq!(theirs.svm_cid, ours.svm_cid);
        assert_eq!(theirs.svm_zero, ours.svm_zero);
    }
}
