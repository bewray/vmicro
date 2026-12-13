# macOS Virtualization.framework helper

`helpers/vz-micro` is a separate SwiftPM executable, not a Cargo workspace
member. Build it on macOS 14 or later with Xcode command line tools:

```sh
cd helpers/vz-micro
swift build -c release
swift test                     # Swift Testing suite (no XCTest needed)
```

Toolchain quirk on this machine (CLT 6.4.2): running `swift test`
immediately after `swift build -c release` can lose the Swift Testing
macro plugin registration ("plugin for module 'TestingMacros' not
found"); `swift package purge-cache` fixes it. Building and testing in
that order only affects the test build, never the release binary.

The package has three targets: `VZMicro` (the executable), `VZMicroKit`
(testable core: spec validation, instance registry, AF_UNIX listener,
overlay clone, VZ boot + vsock bridge), and `VZMicroKitTests` (Swift
Testing; the tests run on CLT-only machines, which ship no XCTest runtime).

## Spec and configuration

`vz-micro spawn` reads one JSON object from stdin (never argv). Its schema
is:

```json
{
  "kernel": "/absolute/path/vmlinux",
  "initrd": "/absolute/path/initrd",
  "rootfs": "/absolute/path/rootfs.img",
  "cpu": 2,
  "memory_mb": 1024,
  "name": "demo",
  "overlay": "/absolute/path/rootfs-overlay.img",
  "vsock_socket": "/absolute/path/relay.sock",
  "vsock_port_id": 1024
}
```

- `kernel`, `rootfs`, `cpu`, `memory_mb` are required; `kernel`, `rootfs`
  (and `initrd` when given) must exist and be readable — a missing artifact
  fails closed with exit `2` before the helper touches anything else.
- `name` is the registry instance name (see below); when absent the helper
  generates a free `vz-<12 hex>` name.
- `overlay` is optional. When set, the helper reuses an existing non-empty
  overlay, or clones the base rootfs to it with APFS `clonefile(2)` (copy-on-write)
  when no non-empty overlay exists, then boots it read-write; the base image is
  never written. Reuse checks only existence and non-zero size; it does not
  validate that an existing overlay is intact or belongs to this instance.
  Clone failure is explicit — there is no full-copy fallback. When absent,
  the base rootfs itself is attached
  **read-only**, so a no-overlay spawn cannot mutate the base image either.
- `vsock_socket` is the AF_UNIX path the helper creates and bridges to the
  guest; it defaults to `<state root>/<name>/relay.sock`. A leftover socket
  file from a crashed helper is adopted only when connect(2) is refused
  (dead endpoint); a live peer makes spawn fail closed.
- `vsock_port_id` is optional and defaults to the fixed control port
  **1024** documented below.

The VZ configuration uses `VZLinuxBootLoader` with the command line

    console=hvc0 quiet init=/vmagent root=/dev/vda rw

To have the guest agent serve the protocol over the bridge (instead of
only its console), boot it in vsock mode by appending the agent argument:
`init=/vmagent --vsock` (the kernel passes the remaining command line to
init as argv). hvc0 console and virtio-socket are independent devices, so
no other part of the command line changes.

VZ's `VZVirtioConsoleDeviceSerialPortConfiguration` enumerates in the Linux
guest as `/dev/hvc0` (virtio console) — not `ttyS0` (16550A, used by the
QEMU/image manifests) and not a `hls0` device; `init=/vmagent` therefore
puts the guest agent's stdio on `hvc0`. One writable virtio block device
carries the boot disk, one virtio-socket device carries the control path,
and no NIC is created.

## Control channel: vsock port 1024 -> AF_UNIX bridge

The control channel is the **virtio-socket bridge**; the console is
diagnostics only. The design:

1. The helper binds AF_UNIX at the instance's bridge socket path and
   listens.
2. After `VZVirtualMachine.start` succeeds, the helper registers a
   `VZVirtioSocketListener` on the guest vsock port **1024** of the
   runtime `VZVirtioSocketDevice`. The host is the listener: a guest agent
   connects to CID 2 (host) port 1024. A guest that connects before the
   listener is armed gets a refused connection and must retry.
3. The bridge pairs **one accepted AF_UNIX client at a time** with one
   guest connection and pumps raw bytes in both directions (fd-to-fd,
   64 KiB chunks; `VZVirtioSocketConnection` exposes its socket fd
   directly). While a pair is active, extra host clients are closed
   immediately and guest connections are refused (the agent retries).
4. Guest console output goes to the helper's **stderr** (early-boot
   diagnostics; `quiet` keeps it short). Console input is never delivered,
   so the console cannot become a shadow control channel.

On spawn success the helper prints the contract line to stdout:
`<instance name> <bridge socket path>`, then parks until the VM stops or
it receives SIGTERM/SIGINT.

## Instance registry (shared with the vmicro binary)

The helper writes the **same** registry the Rust `vmicro` binary uses, so
`vmicro status/exec/stop` operate on helper-spawned VMs unchanged:

- Location: `$VMICRO_STATE_DIR/<name>/instance.json`, default
  `/tmp/vmicro/<name>/instance.json`.
- Fields (exact names/types, snake_case): `pid` (helper process id),
  `socket_path` (bridge socket), `image` (boot disk: overlay clone or
  read-only base), `created_unix` (seconds since epoch). Written
  atomically (temp + rename).
- The helper puts itself in its own process group (`setpgid(0, 0)`), so
  `pid` doubles as the pgid `vmicro stop` signals with
  `kill(-pid, SIGTERM)`.
- SIGTERM/SIGINT handling: the helper stops the VM gracefully
  (`VZVirtualMachine.stop`), removes the bridge socket file and its
  `instance.json`, and exits `0` — well inside the 10 s budget before
  `vmicro stop` escalates to SIGKILL. An unexpected guest stop cleans up
  the same state and exits `1`.
- The helper also has its own `vz-micro status <name>` /
  `vz-micro stop <name>` verbs reading the same registry; `vmicro` remains
  the authoritative CLI (`vmicro status` probes the bridge socket with a
  protocol PING, the helper's status only checks helper liveness).

Guest-side dial contract (crates/guest-agent `--vsock`): the agent dials
CID 2 port 1024 and serves the same framed protocol as its console mode
(`vmicro status`'s PING probe and `vmicro exec` therefore work unchanged
over the bridge once the guest is booted with `--vsock`). Refused dials —
expected while the listener is not yet armed or a bridge pair is active —
are retried every 250ms for up to 30s; on exhaustion the agent logs to
stderr and falls back to console stdio serving, never exiting (it is PID
1). While the vsock channel is served, the agent does not read the console
in parallel; console output stays diagnostics-out via stderr (item 4
above). Each clean frame-boundary EOF is followed by a fresh dial, since
host clients dial one request per connection.

## Exit behavior

The helper uses `2` for usage errors (unknown verb, malformed spec JSON,
missing artifacts) and `1` for runtime failures (clonefile, socket bind,
VM start, unexpected guest stop). `status` on an unknown instance exits
`129` and `stop` on an unknown instance succeeds idempotently. The
contract's reserved `126`–`130` codes belong to `exec` transport/tool
errors (protocol violation, dial failure, deadline, unknown instance,
cancelled); the Rust vmicro process remains responsible for mapping
backend errors to that table over the bridge.

## Signing and entitlements

Virtualization requires the `com.apple.security.virtualization`
entitlement for `VZVirtualMachine.start`. For local development the
repository ships `helpers/vz-micro/vz-micro.entitlements`; if the live
boot fails with "Operation not permitted", re-sign the built binary ad
hoc:

```sh
codesign --force --sign - \
  --entitlements helpers/vz-micro/vz-micro.entitlements \
  helpers/vz-micro/.build/release/vz-micro
```

`com.apple.vm.networking` is not needed because this helper creates no
NIC, and no network client/server entitlements are required: the
host/guest channel is virtio-socket plus a local Unix socket bound by the
helper itself. Developer ID signing and Apple notarization are required
only for Gatekeeper-friendly distribution; local builds can use the
active Xcode toolchain. The final entitlement profile must be tested
against the shipped launch model.

## Live boot status

**Live-verified on macOS arm64 with Virtualization.framework (2026-12-13).**
The boot used the guest-image workflow artifact from GitHub Actions run
49075888991; its kernel SHA-256 was verified against the pinned digest before
boot. Kernel SHA-256:
`53a3e6a71ed2d5f8d8b76b0d293524ee3c22828d9afdbe0651fabb9e221b0b8f`;
rootfs SHA-256:
`1eeda8ce136597d2bff7e35f0c96517bfeaeb9ffb9060de8c0a392434f161e0e`.
The guest booted to `vmagent` as PID 1 with `--vsock` and a clonefile overlay;
`vmicro status`'s PING answered and reported `running`.

Live checks: copy-in of a directory snapshot landed in `/workspace`; any
other `--dst` was refused with exit 2. Exec of the copied-in static workload
exited 0 with captured stdout. Exec of a missing path returned the guest-side
`cannot exec argv[0]` diagnostic and host exit 127. A dotfile source was
refused with exit 126. A workload exiting 129 surfaced as 125, within the
documented guest exit range. Export-diff produced a tar containing the
copied-in files. `vmicro stop` completed in 109 ms with exit 0; subsequent
status was 129 (unknown instance), and the helper process was gone.

PID-1 pids limit is **live-verified**: the console reported
`vmagent: pids.max=256 enforced`. A static fork-probe workload made 400 fork
attempts with children sleeping; it reported `fork ok=251 fail=149`, with
failed forks returning EAGAIN when the cgroup limit was reached.

Older coarse single-run measurements on the lead's Mac, not benchmarks:
spawn to first answered PING was about 0.2 s (50 ms poll interval, including
helper start, clonefile, boot, and vsock dial); exec round-trip was 4 ms.
These timings came from the earlier run that measured them. Helper process
RSS was 15 MiB, not VM memory. No repeated runs or variance measurement were
made. The current run's only new timing measured here is stop at 109 ms.

The x86_64 image was CI-built in run 49075888991 but was not booted live; no
x86_64 VZ host was available. Windows, Linux/Firecracker, STREAM opcode,
cancel latency, guest memory, and restart/snapshot are also not verified live.
