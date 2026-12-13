import Foundation

/// Instance registry bookkeeping, byte-compatible with the `vmicro` Rust
/// binary (crates/vmicro/src/main.rs): `$VMICRO_STATE_DIR/<name>/instance.json`
/// (or `/tmp/vmicro/<name>/instance.json`) holding `pid`, `socket_path`,
/// `image`, `created_unix`. Field names and types must stay identical so
/// `vmicro status/exec/stop` operate on helper-spawned VMs unchanged.
public struct InstanceRecord: Codable, Equatable {
    /// Helper process id. The helper puts itself in its own process group
    /// (setpgid(0, 0)), so this pid doubles as the pgid `vmicro stop`
    /// signals with kill(-pid, SIGTERM).
    public let pid: UInt32
    /// AF_UNIX socket bridged to the guest vsock control port.
    public let socket_path: String
    /// Disk image the VM actually boots (overlay clone or read-only base).
    public let image: String
    public let created_unix: UInt64

    public init(pid: UInt32, socket_path: String, image: String, created_unix: UInt64) {
        self.pid = pid
        self.socket_path = socket_path
        self.image = image
        self.created_unix = created_unix
    }
}

public enum StateStore {
    /// `$VMICRO_STATE_DIR` when set, otherwise `/tmp/vmicro` — the exact
    /// default the Rust vmicro uses.
    public static func stateRoot() -> URL {
        if let custom = ProcessInfo.processInfo.environment["VMICRO_STATE_DIR"], !custom.isEmpty {
            return URL(fileURLWithPath: custom, isDirectory: true)
        }
        return URL(fileURLWithPath: "/tmp/vmicro", isDirectory: true)
    }

    public static func instanceDir(root: URL, name: String) -> URL {
        root.appendingPathComponent(name, isDirectory: true)
    }

    public static func instanceExists(_ name: String) -> Bool {
        FileManager.default.fileExists(
            atPath: instanceDir(root: stateRoot(), name: name)
                .appendingPathComponent("instance.json").path
        )
    }

    /// Reads and decodes `<root>/<name>/instance.json`.
    public static func readInstance(name: String) throws -> (dir: URL, record: InstanceRecord) {
        try SpawnSpec.validateInstanceName(name)
        let dir = instanceDir(root: stateRoot(), name: name)
        let path = dir.appendingPathComponent("instance.json")
        guard let data = FileManager.default.contents(atPath: path.path) else {
            throw HelperError.runtime("unknown instance: \(name)")
        }
        do {
            return (dir, try JSONDecoder().decode(InstanceRecord.self, from: data))
        } catch {
            throw HelperError.runtime("invalid instance metadata: \(error.localizedDescription)")
        }
    }

    /// Writes `<root>/<name>/instance.json` atomically (temp + rename) so
    /// concurrent `vmicro status` never observes a partial file.
    public static func writeInstance(_ record: InstanceRecord, dir: URL) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        let final = dir.appendingPathComponent("instance.json")
        let temp = dir.appendingPathComponent(".instance.json.tmp.\(getpid())")
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let data = try encoder.encode(record)
        try data.write(to: temp)
        // rename(2) is atomic within one directory; replace any leftover
        // marker from a crashed previous run of the same instance name.
        do {
            try fm.moveItem(at: temp, to: final)
        } catch {
            try? fm.removeItem(at: final)
            try fm.moveItem(at: temp, to: final)
        }
    }

    /// Removes the instance marker and the bridge socket. Best-effort: a
    /// missing file is not an error (stop must be idempotent).
    public static func cleanupInstance(dir: URL, socketPath: String?) {
        if let socketPath {
            try? FileManager.default.removeItem(atPath: socketPath)
        }
        try? FileManager.default.removeItem(at: dir.appendingPathComponent("instance.json"))
    }

    /// kill(pid, 0)-style liveness, matching the Rust `process_alive`
    /// (EPERM counts as alive: a process we cannot signal still exists).
    public static func processAlive(_ pid: UInt32) -> Bool {
        guard pid > 0, pid <= UInt32(Int32.max) else { return false }
        return kill(pid_t(pid), 0) == 0 || errno == EPERM
    }
}
