<p align="center"><img src="docs/assets/kraken.png" alt="vmicro mascot — the kraken" width="160"></p>

# vmicro

Local microVM runner: boots and controls small, short-lived VMs for safe AI
agent work. The providers are at different stages:

- **macOS** — Virtualization.framework (VZ) via a small Swift helper; live-verified.
- **Windows** — Hyper-V provider implemented and host-probed; live checks need a real Hyper-V host.
- **Linux** — Firecracker provider implemented and host-probed; live checks need a real KVM host.

The guest control path is the **vmcrate serial control protocol**: a
length-prefixed protocol over the VM's serial console (PING/EXEC in v1).
`crates/micro-rpc` implements the host side. The Rust agent in
`crates/guest-agent` (`vmagent`) implements the guest side and runs as PID 1
in the micro guest image. `guest/agent-linux-x86_64/serial_relay.py` remains
the Python reference peer for the test suites. Spec:
[`docs/protocol.md`](docs/protocol.md).

## Relationship to vmcrate

vmcrate consumes vmicro as a **pinned external binary**, following the
house external-pinned-binary pattern (vmcrate ADR-0001). `backends/micro.rs`
invokes the pinned `vmicro` binary through the documented CLI and exit-code
contract, using the `MICRO_BIN` configuration key for its checksum. The two
repositories have no Rust dependency between them. A checksum mismatch fails
closed. That contract is drafted in
[`docs/contract.md`](docs/contract.md) (**DRAFT, pending architect
review**). The repo split decision lives in vmcrate's
`docs/plan/micro-runner-backlog.md` ("Repo split", 2026-12-12).

## Status

Skeleton. Concretely:

- `crates/vmicro` — CLI stub; every verb (`spawn`, `exec`, `copy-in`,
  `export-diff`, `stop`, `status`) prints "not implemented" and exits 2.
- `crates/micro-rpc` — protocol v1/v2 framing ported verbatim from vmcrate
  (`mod serial_rpc`), transport-neutral behind a `ByteStreamDialer` trait
  (first impl: std `UnixStream`), shim-tested against a fake relay and
  framing unit tests.
- `crates/guest-agent` — `vmagent`, the Rust guest agent: the protocol v2
  peer (PING/EXEC/EXEC2/CANCEL/COPY_IN/EXPORT_DIFF, STREAM fail-closed)
  running as PID 1 in the micro guest image (`init=/vmagent`; no init
  script, no shell, no python in the image).
- `guest/` — the micro image recipe plus the python relay kept as the
  reference peer for the test suites (retired from the image).
- Backend work is at different stages: macOS VZ is live-verified; Windows Hyper-V and Linux Firecracker are implemented and host-probed, with live checks pending real Hyper-V and KVM hosts.

## Layout

    Cargo.toml            workspace (edition 2024, toolchain pinned 1.100.1)
    crates/vmicro/        CLI binary
    crates/micro-rpc/     serial control protocol v1/v2 framing + dialers
    crates/guest-agent/   vmagent — in-VM guest agent, PID 1 of the micro image
    guest/                micro image recipe + python reference relay
    docs/contract.md      vmcrate<->vmicro CLI/exit-code contract (DRAFT)
    docs/protocol.md      protocol v1 spec + v2 additions
    .github/workflows/    CI (fmt, clippy, tests on ubuntu + macOS)

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

All three gates must pass before any change is committed.
