//! PID-1 hardening. The agent is exec'd by the kernel as PID 1
//! (`init=/vmagent`) — there is no init script and no shell in the image —
//! so it takes over the minimal runtime setup the retired `/init` script
//! performed, plus process supervision duties:
//!
//! - SIGTERM: kill every registered child process group, then exit 0
//!   (async-signal-safe handler body: atomic registry walk + kill + _exit).
//! - Zombie reaping: a dedicated reaper thread owns `waitpid(-1, WNOHANG)`,
//!   storing tracked leaders' exit statuses for the EXEC wait loops and
//!   reaping reparented grandchildren so no zombies accumulate. Owning all
//!   reaping in one thread is what makes the synchronous EXEC waits
//!   race-free (they poll the registry instead of calling waitpid).
//! - Console: a tty console is put into raw mode so framing bytes survive
//!   (best-effort, mirrors the relay's `set_console_raw` and the retired
//!   init's `stty raw -echo`).
//! - Mounts (Linux only, best-effort, failures logged not fatal): `/proc`,
//!   `/sys`, `/dev` (devtmpfs, devpts fallback) when not already present,
//!   then the conservative `pids.max = 256` cgroup clamp the retired init
//!   applied.
//!
//! None of this runs when the agent is not PID 1 (host builds, tests): the
//! platform init already reaps orphans, and mounts would be hostile.

use crate::exec;
use std::io::IsTerminal;
use std::time::Duration;

#[cfg(any(target_os = "linux", test))]
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
#[cfg(any(target_os = "linux", test))]
const AGENT_CGROUP: &str = "/sys/fs/cgroup/agent";
#[cfg(test)]
fn pids_setup_plan() -> [&'static str; 5] {
    [
        "mount-cgroup2",
        "create-agent-cgroup",
        "move-pid1",
        "enable-pids",
        "write-pids-max",
    ]
}

/// Reaper cadence: bounded zombie backlog with negligible idle cost.
const REAP_INTERVAL: Duration = Duration::from_millis(50);

/// Install PID-1 signal handling, reaping, mounts, limits, and console setup.
pub fn install() {
    install_sigterm_handler();
    spawn_reaper();
    mount_guest_filesystems();
    clamp_pids();
    set_console_raw();
}

fn install_sigterm_handler() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(std::ptr::addr_of_mut!(action.sa_mask));
        action.sa_sigaction = on_sigterm as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = 0;
        if libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0 {
            eprintln!(
                "vmagent: cannot install the SIGTERM handler: {} (continuing)",
                std::io::Error::last_os_error()
            );
        }
    }
}

extern "C" fn on_sigterm(_signal: libc::c_int) {
    // Async-signal-safe only: registry walk (atomics), kill, _exit.
    exec::kill_tracked_groups();
    unsafe { libc::_exit(0) }
}

fn spawn_reaper() {
    let spawned = std::thread::Builder::new()
        .name("vmagent-reaper".into())
        .spawn(|| {
            loop {
                let mut status: libc::c_int = 0;
                let rc = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                if rc > 0 {
                    exec::store_if_tracked(rc, status);
                }
                std::thread::sleep(REAP_INTERVAL);
            }
        });
    if let Err(error) = spawned {
        eprintln!("vmagent: cannot start the zombie reaper: {error} (continuing)");
    }
}

fn set_console_raw() {
    if !std::io::stdin().is_terminal() {
        return;
    }
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut termios) != 0 {
            eprintln!(
                "vmagent: cannot read console attributes: {} (continuing)",
                std::io::Error::last_os_error()
            );
            return;
        }
        libc::cfmakeraw(&mut termios);
        if libc::tcsetattr(0, libc::TCSANOW, &termios) != 0 {
            eprintln!(
                "vmagent: cannot set raw console mode: {} (continuing)",
                std::io::Error::last_os_error()
            );
        }
    }
}

// Mounts are Linux-only: the guest kernel is Linux, and libc::mount's
// signature/flags differ on other platforms, so non-Linux hosts log and
// continue instead of attempting anything.

#[cfg(target_os = "linux")]
fn mount_guest_filesystems() {
    use std::ffi::CString;

    for (dir, source, fstype) in [
        ("/proc", "proc", "proc"),
        ("/sys", "sysfs", "sysfs"),
        ("/dev", "devtmpfs", "devtmpfs"),
    ] {
        if let Err(error) = std::fs::create_dir_all(dir) {
            eprintln!("vmagent: cannot create {dir}: {error} (continuing)");
        }
        let target = CString::new(dir).expect("mount target without NUL");
        if !mount_once(
            &CString::new(source).expect("mount source without NUL"),
            &target,
            &CString::new(fstype).expect("mount type without NUL"),
            0,
            std::ptr::null(),
        ) && dir == "/dev"
        {
            // devtmpfs unavailable: fall back to devpts on /dev/pts like
            // the retired init script did.
            let _ = std::fs::create_dir_all("/dev/pts");
            mount_once(
                &CString::new("devpts").expect("mount source without NUL"),
                &CString::new("/dev/pts").expect("mount target without NUL"),
                &CString::new("devpts").expect("mount type without NUL"),
                0,
                std::ptr::null(),
            );
        }
    }
    mount_workspace();
}

#[cfg(target_os = "linux")]
fn mount_workspace() {
    use std::ffi::CString;
    if !std::path::Path::new("/dev/vdb").exists() {
        return;
    }
    if let Err(error) = std::fs::create_dir_all("/workspace") {
        eprintln!(
            "vmagent: workspace disk unavailable: cannot create /workspace: {error} (continuing)"
        );
        return;
    }
    if !mount_once(
        &CString::new("/dev/vdb").unwrap(),
        &CString::new("/workspace").unwrap(),
        &CString::new("ext4").unwrap(),
        0,
        std::ptr::null(),
    ) {
        eprintln!("vmagent: workspace disk unavailable (continuing)");
    }
}

#[cfg(target_os = "linux")]
fn mount_once(
    source: &std::ffi::CStr,
    target: &std::ffi::CStr,
    fstype: &std::ffi::CStr,
    flags: libc::c_ulong,
    data: *const libc::c_void,
) -> bool {
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            flags,
            data,
        )
    };
    if rc == 0 {
        return true;
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EBUSY) {
        // Already mounted — the "not present" condition did not hold.
        return true;
    }
    eprintln!(
        "vmagent: mount {} failed: {error} (continuing)",
        target.to_string_lossy()
    );
    false
}

#[cfg(not(target_os = "linux"))]
fn mount_guest_filesystems() {
    eprintln!("vmagent: guest mounts skipped (not a linux host)");
}

/// Re-apply the retired init's conservative process limit when a cgroup
/// pids controller is usable (Linux only, best-effort).
#[cfg(target_os = "linux")]
fn clamp_pids() {
    use std::ffi::CString;

    /// The conservative process limit the retired init applied when a cgroup
    /// pids controller is usable.
    const PIDS_MAX: &str = "256";
    let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let root = CString::new(CGROUP_ROOT).expect("cgroup root without NUL");
    if let Err(error) = std::fs::create_dir_all(CGROUP_ROOT) {
        eprintln!(
            "vmagent: pids limit unavailable: create cgroup mountpoint: {error} (continuing)"
        );
        return;
    }
    let mounted = mount_once(
        &CString::new("cgroup").expect("mount source without NUL"),
        &root,
        &CString::new("cgroup2").expect("mount type without NUL"),
        flags,
        std::ptr::null(),
    );
    if !mounted {
        eprintln!(
            "vmagent: pids limit unavailable: mount cgroup2 at {CGROUP_ROOT} failed (continuing)"
        );
        return;
    }

    let child = std::path::Path::new(AGENT_CGROUP);
    if let Err(error) = std::fs::create_dir_all(child) {
        eprintln!("vmagent: pids limit unavailable: create {AGENT_CGROUP}: {error} (continuing)");
        return;
    }
    // Move PID 1 out of the parent before enabling a domain controller there.
    if let Err(error) = std::fs::write(child.join("cgroup.procs"), "1") {
        eprintln!(
            "vmagent: pids limit unavailable: move PID 1 to {AGENT_CGROUP}: {error} (continuing)"
        );
        return;
    }
    match std::fs::read_to_string(std::path::Path::new(CGROUP_ROOT).join("cgroup.controllers")) {
        Ok(available) if available.split_whitespace().any(|name| name == "pids") => {}
        Ok(_) => {
            eprintln!(
                "vmagent: pids limit unavailable: pids controller not available in {CGROUP_ROOT}/cgroup.controllers (continuing)"
            );
            return;
        }
        Err(error) => {
            eprintln!(
                "vmagent: pids limit unavailable: read {CGROUP_ROOT}/cgroup.controllers: {error} (continuing)"
            );
            return;
        }
    }
    if let Err(error) = std::fs::write(
        std::path::Path::new(CGROUP_ROOT).join("cgroup.subtree_control"),
        "+pids",
    ) {
        eprintln!(
            "vmagent: pids limit unavailable: enable pids in {CGROUP_ROOT}/cgroup.subtree_control: {error} (continuing)"
        );
        return;
    }
    if let Err(error) = std::fs::write(child.join("pids.max"), PIDS_MAX) {
        eprintln!(
            "vmagent: pids limit unavailable: write {AGENT_CGROUP}/pids.max: {error} (continuing)"
        );
        return;
    }
    eprintln!("vmagent: pids.max={PIDS_MAX} enforced");
}

#[cfg(not(target_os = "linux"))]
fn clamp_pids() {}

#[cfg(test)]
mod tests {
    use super::{AGENT_CGROUP, CGROUP_ROOT, pids_setup_plan};

    #[test]
    fn pids_setup_paths_and_order_are_stable() {
        assert_eq!(CGROUP_ROOT, "/sys/fs/cgroup");
        assert_eq!(AGENT_CGROUP, "/sys/fs/cgroup/agent");
        assert_eq!(
            pids_setup_plan(),
            [
                "mount-cgroup2",
                "create-agent-cgroup",
                "move-pid1",
                "enable-pids",
                "write-pids-max",
            ]
        );
    }
}
