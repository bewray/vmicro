# vmcrate serial control protocol — v1

**Status: implemented (shim-tested). No live serial boot has exercised the
relay yet — live verification pending** (evidence labels follow vmcrate's
`docs/support-matrix.md` conventions).

This spec is copied verbatim from the vmcrate (tartctl repo) framing docs:
`src/guest_transport.rs` `mod serial_rpc` module documentation and the
`guest/agent-linux-x86_64/serial_relay.py` docstring. The Rust port in
`crates/micro-rpc` reproduces these bytes exactly. The guest-side peers are
the Rust agent `crates/guest-agent` (`vmagent`) — the binary installed in
the micro guest image as PID 1 (`init=/vmagent`) — and the python relay
`guest/agent-linux-x86_64/serial_relay.py`, which stays unchanged in the
repository as the reference peer for the host-side test suites (retired
from the image).

## Framing

All integers are big-endian. One request per connection: the host dials the
per-VM endpoint once, sends exactly one framed request, reads exactly one
framed reply, and the server closes the connection after exactly one reply.

    frame = u32 length + payload, length <= MAX_FRAME_BYTES (8388608 = 8 MiB)

## Opcodes

### PING — `0x50` (`P`)

No body. The reply payload is the single byte `0x50`. Health/ready probe.

### EXEC — `0x45` (`E`)

Request payload:

    u32 argc
    argc * (u32 len + bytes)   argv entries
    u32 stdin_len
    stdin bytes

Reply payload:

    0x45
    u32 exit code              the guest process exit code, 0..=255
    u32 stdout_len
    stdout bytes
    u32 stderr_len
    stderr bytes

A child killed by signal N is reported by the relay as `128 + N` (shell
convention).

### ERROR — `0x21` (`!`)

    u32 len
    UTF-8 message

Sent by the relay when it refuses a request (unknown opcode, empty payload,
PING with a body, malformed EXEC, empty argv, child output above the relay
capture cap, ...). The frame boundary is still known, so the relay keeps
serving after a refused request.

## Fail-closed rules

- Unknown opcodes, truncated replies, announced frames above the cap, and
  exit codes outside 0..=255 fail closed on the host side.
- A frame announcing more than `MAX_FRAME_BYTES`, or a frame truncated by
  EOF, destroys frame alignment; the relay answers with one ERROR frame
  (when it can) and exits non-zero so init/supervision restarts it on a
  clean console.
- v1 carries no deadline field. There is no relay-side timeout; the host
  bounds every exchange against a wall-clock budget and fails closed on
  silence. (A per-exec deadline field is a planned v2 addition.)
- v1 has no bulk design: single frames are capped at 8 MiB, and bulk
  transfers do not belong on the control channel (v2 adds COPY_IN /
  EXPORT_DIFF).
- VM lifecycle (spawn/stop/teardown) stays with the backend/supervisor
  layer, never in the protocol channel.

## Channel discipline

The relay serves frames sequentially (read one frame, write one reply) over
its console stdio. The "one request per connection" rule is host-side dial
discipline; on a raw console there are no connections, only back-to-back
frames.

## v2 additions

Framing remains `u32 BE length + payload`, capped at 8 MiB. Existing v1
`PING`, `EXEC`, and `ERROR` payloads and meanings are unchanged. A peer
advertises v2 support in the PING reply: v1 replies remain the single byte
`0x50`; v2 replies are `0x50` followed by one `u8 features` bitmask. A host
must only send an advertised feature and must treat malformed replies as
protocol errors. Unknown feature bits are reserved and ignored.

| Opcode | Value | Request payload after opcode | Meaning |
|---|---:|---|---|
| `STREAM` | `0x53` (`S`) | `u32 stream_id`, `u32 purpose_tag`, remaining bytes optional initial data | Opens a persistent duplex stream; subsequent stream traffic uses that stream id. Broker bridge carrier. |
| `CANCEL` | `0x58` (`X`) | `u32 id` | Kills the process group identified by its process-group id. |
| `EXEC2` | `0x65` (`e`) | v1 EXEC fields followed by `u64 deadline_ms` | EXEC with an absolute Unix epoch deadline in milliseconds. Reply uses the EXEC reply body with opcode `0x65`. |

Feature bits: `0x01` v2 framing/features, `0x02` STREAM, `0x04` CANCEL,
`0x08` EXEC2. The v2 feature byte itself is present only when the peer
supports v2; bit `0x01` must be set in that case. STREAM is the one exception
to the v1 one-request-per-connection exchange discipline: after the framed
STREAM open, its connection remains open for duplex stream frames until
cancelled or closed. All frames still use the same cap and length prefix.

Malformed or truncated v2 payloads fail closed; parsers reject trailing
bytes where the opcode has a fixed shape. `EXEC` remains available and
byte-identical for peers that do not advertise `EXEC2`.

For relay v2.0, `PING` request `0x50 0x02` asks for the v2 feature byte
(`0x0D`: base v2, CANCEL, EXEC2; STREAM is not advertised);
plain one-byte v1 PING keeps its one-byte reply. `CANCEL` replies with a
five-byte payload: `0x58`, echoed `u32 id`, then `u8 status` (`1` means the
process group was killed, `0` means no active group was found). The relay's
sequential console loop cannot receive CANCEL while an EXEC is still being
drained; a CANCEL arriving as a later frame therefore only addresses a
currently registered process group. Relay v2.0 fails closed for STREAM with
ERROR `stream op not supported
by relay v2.0`; no partial stream behavior is implemented.

For vmagent (crates/guest-agent), the v2.0 semantics above are replicated
byte-for-byte: the feature mask is advertised by both peers identically
(`0x50 0x02` -> `0x50 0x0D`), EXEC2 deadlines kill the child process group
and refuse with ERROR `EXEC2 deadline exceeded; child process group
killed`, and CANCEL acknowledgement bytes are identical. vmagent's AF_UNIX
`--listen` mode serves one thread per connection, so a CANCEL can reach a
group whose EXEC is still draining on another connection (the sequential
console mode keeps the relay's limitation). vmagent fails closed for STREAM
with ERROR `stream op not supported by agent v2.0`; no partial stream
behavior is implemented. One policy delta: because the COPY_IN request
carries no allow-hidden flag byte; both peers refuse hidden path components unconditionally in v1
(leading-dot entries) outright, in addition to the shared refusals
(absolute paths, `..`, empty/`.` components, `.git/hooks`, symlink
components); its EXPORT_DIFF snapshot reply is capped at
`MAX_FRAME_BYTES - 13` exactly like the relay's.

## v2 bulk transfer opcodes

`COPY_IN` (`0x49`, `I`) request payload is `I` + `u32 file_count` + entries.
`EXPORT_DIFF` (`0x44`, `D`) request payload is the single byte `D`; its
reply is `D` + `u32 entry_count` + entries. Each entry is `u32 path_len` +
UTF-8 relative path + `u8 kind` (0 = regular file) + `u32 mode` + `u64
data_len` + data. Other kinds are protocol errors. Each blob is at most
6 MiB and complete frames remain subject to the 8 MiB limit. v1 export is a
full-tree `/workspace` snapshot; true change-based diffing is deferred. An
oversized snapshot is refused with `diff too large; narrow the workspace`.
