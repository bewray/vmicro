# vmcrate <-> vmicro CLI / exit-code contract

**Adopted 2026-12-12.** The vmicro CLI implements `spawn` dispatch plus
`exec`, `status`, `stop`, `copy-in`, and `export-diff`.

## Consuming pattern (vmcrate ADR-0001 pattern)

- vmcrate does **not** depend on vmicro as a Rust crate. It consumes a
  pinned external `vmicro` binary through a thin `backends/micro.rs`
  adapter, which invokes it for each operation.
- vmcrate pins the binary by checksum via a `MICRO_BIN` config key (the
  pattern of the removed `OPENVMM_BIN`). A missing/mismatched binary or an
  unexpected exit code fails closed.
- All session policy (run tokens, secret providers, wall-clock run budget,
  egress gating) stays host-side in vmcrate; vmicro never receives or
  proxies credentials.

## The six verbs

Command shape: `vmicro <verb> [args]`. Human-readable diagnostics go to
stderr; machine-readable results go to stdout. Startup config, state, and
runtime diagnostics are appended to `<resolved state_dir>/vmicro.log` instead.
Logging is best-effort: failure to create the state directory or write the log
does not fail or delay a verb. For `exec`, `copy-in`, and `export-diff`, stderr
contains only verb errors and, for `exec`, the guest's forwarded stderr bytes
exactly as received. `-h/--help` and `-V/--version` exist on the top level and
per verb.

| Verb | Signature (draft) | Effect | Stdout (draft) |
|---|---|---|---|
| `spawn` | `vmicro spawn` (JSON spec on stdin) | Boot a microVM from a spec (image, resources, per-VM control socket path, guest agent asset) | VM id + control socket path (one line) |
| `exec` | `vmicro exec --name <name> [--timeout-ms N] -- <argv...>` | Run one command in the guest over the serial control channel (protocol v1 EXEC) | guest stdout as raw bytes; guest stderr goes to vmicro's stderr |
| `copy-in` | `vmicro copy-in --name <name> --src DIR --dst /workspace` | Copy regular files into guest `/workspace` after host path policy checks; dotfiles are refused unconditionally by both peers in v1 | none |
| `export-diff` | `vmicro export-diff --name <name> --out FILE.tar` | Export a full `/workspace` snapshot as ustar (v1; true diff later) | none |
| `stop` | `vmicro stop --name <name>` | Terminate the instance process group, then remove its metadata and socket | nothing |
| `status` | `vmicro status --name <name>` | Report instance liveness | JSON `{name,state,pid,image}` |

All verbs are idempotent where the semantics allow it (`stop` on a stopped
VM succeeds; `status` on an unknown id fails).

## Instance registry and socket layout

### Spawn input and runtime dispatch

`vmicro spawn` reads one JSON object from stdin. Required fields are `name`
(1–128 safe ASCII letters, digits, `.`, `_`, or `-`, excluding `.` and
`..`), positive `cpu` and `memory_mb`, and `vsock_socket` (the AF_UNIX
bridge socket path). Specify exactly one of `image` or the pair `kernel` and
`rootfs`. `image` is a directory containing `vmlinux` and `rootfs.ext4`; both
files must exist. `initrd` and `overlay` are optional paths. `vsock_port_id`
is optional and defaults to 1024.

Example:

```json
{"name":"demo","image":"/images/micro","cpu":2,"memory_mb":1024,"vsock_socket":"/tmp/vmicro/demo/relay.sock"}
```

`owner_run_id` is optional and uses the instance-name identifier rules.
`forwards` is an optional array of at most eight
`{ "port": 2375, "guest_socket": "/run/service.sock" }` entries.
Forward ports must be 1025–65535, unique, and guest socket paths absolute;
port 1024 is reserved for the control channel. Invalid entries fail closed.
Both fields are retained in `instance.json`. Guest forwarding is performed
by vmagent after its control channel starts; it listens on each vsock port
and bridges to the in-guest Unix socket. Each listener supports up to eight
simultaneous connections; excess connections are closed. Local socket dial
failures close only that connection. The VZ Swift helper spec remains
unchanged. Firecracker and Hyper-V currently retain the metadata but do not
translate forwards into their boot command lines, so forwarding is
implemented in vmagent but is not yet activated by those providers.

On macOS, vmicro resolves image paths and exec-replaces itself with the
configured `vz-micro` runtime. Config discovery checks `VMICRO_CONFIG`, then
`$XDG_CONFIG_HOME/vmicro/config.toml`, then
`$HOME/.config/vmicro/config.toml`; if no file exists, configuration is
absent. An unreadable or malformed selected file fails closed. The optional
`platform_runtime` and `state_dir` string keys configure the runtime executable
and registry root. `VMICRO_VZ_HELPER` overrides `platform_runtime`; if neither
is set, spawn fails with an actionable diagnostic. Unknown keys produce a
warning. Every path resolution prints its selected config and state directory
to stderr; spawn also prints the resolved runtime and its source.

`VMICRO_STATE_DIR` overrides config `state_dir`; otherwise the default is
`/tmp/vmicro`. vmicro exports the resolved directory as `VMICRO_STATE_DIR` to
the platform runtime. The helper receives the resolved `kernel`, `rootfs`, and
other helper `SpawnSpec` fields as JSON on stdin. Because dispatch uses exec,
the helper keeps vmicro's PID and inherited stdin/stdout/stderr; the helper
writes `$VMICRO_STATE_DIR/<name>/instance.json` to register the instance.
Hosts without a platform runtime fail closed. `vmicro.log` is opened in append
mode for each invocation; the resolved config, state directory, and (for
spawn) runtime and source are recorded there. The log is optional and never
changes command success or output behavior.

### Linux Firecracker provider (FC-1)

On Linux, `spawn` selects Firecracker when `fc_bin` is configured in
`config.toml` or `VMICRO_FC_BIN` is set. `fc_jailer` / `VMICRO_FC_JAILER`
select the jailer; absent values use `firecracker` and `jailer` from PATH.
`ip` and `mkfs.ext4` must also be available on PATH. `fc_uid` and `fc_gid`
select the jailer identity (default 1000). The jailer default seccomp filter
remains enabled. The provider creates/reuses `vmicro-<name>` as a separate
network namespace, a 2 GiB ext4 writable workspace disk, and boots the
configured `vmlinux` with a read-only rootfs and writable workspace virtio
drives plus virtio-vsock. The guest PID-1 mounts `/dev/vdb` at `/workspace`
when present; failure is logged and boot continues.

The registry socket path is the Firecracker host-side vsock UDS
`<state_dir>/fc-vsock-<name>`. Per the **firecracker vsock protocol
(published)**, each packet has an 8-byte little-endian `{op:u32,len:u32}`
header followed by `len` payload bytes. Ops are REQUEST=1 (host connect),
RESPONSE=2 (guest accepts), RST=3, RW=4 (stream data), and CREDIT_UPDATE=6.
REQUEST and RESPONSE carry a 24-byte little-endian
`{src_cid:u64,dst_cid:u64,src_port:u32,dst_port:u32}` payload; after RESPONSE,
RW payloads form the byte stream and may be split across packets. This framing
has unit coverage against an equivalent fake peer, but is **implemented**
only; it is not live-verified on a Firecracker host. Stop terminates the
jailer process and removes the network namespace.

### Windows Hyper-V provider

On Windows, `spawn` uses PowerShell cmdlets from the Hyper-V module. The
optional `hyperv_powershell` config key selects the executable (default
`powershell`). Calls pass each PowerShell argument separately and have a
60-second timeout. The image directory must contain `rootfs.vhdx` and
`boot-esp.vhdx`; raw `rootfs.ext4` image directories are unsupported. The
provider creates a differencing root disk, a Generation 2 VM, disconnects its
network adapter (NIC-less by contract), assigns a named-pipe serial console,
and starts it. Before `Start-VM`, vmicro launches a detached host bridge that
listens on AF_HYPERV and forwards accepted connections to
`\\.\pipe\vmicro-<name>`. The service GUID is a stable UUID-shaped hash of
the instance name and is recorded in `instance.json` with the listener
wildcard VMID. Hyper-V exposes hvsocket services to the parent partition by
default; the guest dials the parent partition VMID and this service GUID.
The guest boot configuration supplies `--hypervsock-vmid` as 32 hex digits
and `--hypervsock-service` as the service UUID because the parent partition
VMID is host configuration. `socket_path` remains the named pipe. HCS is not
used as a fallback.

The Windows provider, AF_HYPERV bridge, and named-pipe runtime are **host-probed only**: CI does
not have a live Windows Hyper-V host, so shim argv tests do not prove that VM
creation, console wiring, or named-pipe RPC works on Windows.

The guest image contains a **single static `vmagent` binary as PID 1**
(kernel cmdline `init=/vmagent`; no init script, no shell, no python in the
image). vmagent speaks the vmcrate serial control protocol v2 with v1
compatibility (see `docs/protocol.md`); `crates/micro-rpc` is the reference
host client and the python relay remains a reference peer for tests. Its
transports: console stdio is the default (`init=/vmagent`), `--vsock
[port]` (default port 1024) serves the same protocol over AF_VSOCK dialed
to the host CID 2 for the VZ runtime — booted as `init=/vmagent --vsock`
(hvc0 console and virtio-socket are independent devices) — and `--listen
<path>` serves per AF_UNIX connection for host-side tests. A Linux Hyper-V
guest can use `--hypervsock --hypervsock-vmid <32-hex>
--hypervsock-service <uuid>` to dial AF_HYPERV family 43 with configured
16-byte VM and service IDs; it uses the same bounded retry and console
fallback as vsock mode. In vsock mode
the agent dials with bounded retries (250ms interval, ~30s; the helper
arms its listener after VM start, so early refusals are retried) and, on
exhaustion, falls back to console stdio serving instead of exiting — as
PID 1 it never dies on a dial failure.

The registry root is `$VMICRO_STATE_DIR` when set, otherwise `/tmp/vmicro`.
Each instance has `<root>/<name>/instance.json` containing `pid`,
`socket_path`, `image`, and `created_unix`; its running agent socket is
`<root>/<name>/relay.sock`. Names are limited to 1–128 ASCII letters, digits,
dot, underscore, and hyphen, excluding `.` and `..`.

    $MICRO_STATE/micro/<vm-id>/rpc.sock

The socket speaks the vmcrate serial control protocol (see
`docs/protocol.md`); `crates/micro-rpc` is the reference client. One
request per connection; the host bounds every exchange.

## Exit codes

`exec` uses v1 EXEC even when a peer could advertise EXEC2. Its default host
exchange deadline is 300 seconds and `--timeout-ms` overrides it; v1 has no
guest-side deadline. For `exec`, vmicro returns the guest command's exit code when it is in
`0..=125`. Codes `126..=130` are reserved for transport/tool errors:

| Code | Meaning |
|---|---|
| `126` | Frame/protocol violation |
| `127` | Dial/connect failure |
| `128` | Deadline timeout |
| `129` | Unknown instance |
| `130` | Cancelled |
| `1` | Stop could not confirm process termination; instance metadata is retained |

Other verbs use `0` for success and fail-closed nonzero errors. Until
implemented, verbs exit `2`; clap usage errors also exit `2`.

## Data and versioning decisions

- Spawn specs are JSON on stdin, never argv, so secrets and parameters do
  not appear in process listings.
- Machine-readable payloads are raw bytes with explicit length framing;
  vmicro does not require UTF-8.
- `copy-in` and `export-diff` use bounded v2 frames; each file blob is at
  most 6 MiB and each complete frame remains at most 8 MiB.
- `vmicro --version` prints `vmicro <semver> sha256-<hex>`, where the digest
  is SHA-256 of the running vmicro binary. Consumers pin both values.

## Non-goals

- No daemon/supervisor in v1 of this contract: one `vmicro` invocation per
  operation; `spawn`+`stop` bracket the VM lifetime. A long-lived daemon is
  a possible v2 change and would be a contract break requiring a new
  review.
- No credential plumbing, no guest networking guarantees (the v1 microVM
  path is NIC-less; the serial channel is the only guest path).

## Live evidence (2026-12-13)

The guest-image workflow built both architectures in GitHub Actions run
49075888991. The arm64 artifact was booted on macOS arm64 through the VZ
helper after verifying its kernel SHA-256
`53a3e6a71ed2d5f8d8b76b0d293524ee3c22828d9afdbe0651fabb9e221b0b8f` and
rootfs SHA-256
`1eeda8ce136597d2bff7e35f0c96517bfeaeb9ffb9060de8c0a392434f161e0e`;
`vmicro status` PING answered and reported `running`.

Contract checks on that CI image: directory snapshot copy-in landed in
`/workspace`, and any other `--dst` was refused with exit 2. Exec of the
copied-in static workload exited 0 and returned captured stdout. A missing
path produced the guest-side `cannot exec argv[0]` and host exit 127; a
dotfile source was refused with exit 126. Guest exit 129 was clamped to 125,
matching the documented 0–125 guest range. Export-diff produced a tar with
the copied-in files. Stop completed in 109 ms with exit 0; subsequent status
was 129 (unknown instance), and the helper process was gone.

PID-1 `pids.max=256` is **live-verified**: console reported
`vmagent: pids.max=256 enforced`; a static probe made 400 fork attempts with
sleeping children and reported `fork ok=251 fail=149`. Forks failed with
EAGAIN at the cgroup limit.

The x86_64 artifact is CI-built but **not live-verified** because no x86_64
VZ host was available. The earlier spawn-to-PING (~0.2 s) and exec round-trip
(4 ms) observations belong to an earlier measured run; today's only new
timing measurement is stop at 109 ms.

