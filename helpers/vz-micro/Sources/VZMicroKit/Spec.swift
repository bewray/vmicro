import Foundation

/// Errors surfaced by the helper. Exit-code mapping lives in `ExitCode`:
/// usage and spec errors are the caller's input and exit `2`; every other
/// failure exits `1`.
public enum HelperError: Error, CustomStringConvertible {
    case usage(String)
    case invalidSpec(String)
    case runtime(String)

    public var description: String {
        switch self {
        case .usage(let message), .invalidSpec(let message), .runtime(let message):
            message
        }
    }
}

/// Reserved exit-code table mirroring `docs/contract.md`. The helper only
/// uses a subset directly (usage/generic/unknown instance); the 126-130
/// transport codes belong to `vmicro exec` over the bridge.
public enum ExitCode {
    public static let ok: Int32 = 0
    public static let generic: Int32 = 1
    public static let usage: Int32 = 2
    public static let protocolViolation: Int32 = 126
    public static let dial: Int32 = 127
    public static let deadline: Int32 = 128
    public static let unknownInstance: Int32 = 129
    public static let cancelled: Int32 = 130

    public static func code(for error: Error) -> Int32 {
        switch error {
        case HelperError.usage, HelperError.invalidSpec: usage
        default: generic
        }
    }
}

/// Spawn spec, read as one JSON object from stdin (never argv, per the
/// contract, so parameters stay out of process listings).
///
/// ```json
/// {
///   "kernel": "/absolute/path/vmlinux",
///   "initrd": "/absolute/path/initrd",
///   "rootfs": "/absolute/path/rootfs.img",
///   "cpu": 2,
///   "memory_mb": 1024,
///   "name": "demo",
///   "overlay": "/absolute/path/rootfs-overlay.img",
///   "vsock_socket": "/absolute/path/relay.sock",
///   "vsock_port_id": 1024
/// }
/// ```
public struct SpawnSpec: Decodable {
    /// Guest kernel image (required).
    public let kernel: String
    /// Optional initramfs mapped before boot.
    public let initrd: String?
    /// Base rootfs disk image (required). Never written to directly: the
    /// helper boots either a `clonefile(2)` overlay of it or attaches it
    /// read-only.
    public let rootfs: String
    /// vCPU count (required, >= 1).
    public let cpu: Int
    /// Guest memory in MiB (required, >= 128).
    public let memory_mb: Int
    /// Instance name for the `vmicro` registry (`$VMICRO_STATE_DIR/<name>`).
    /// Optional; generated when absent.
    public let name: String?
    /// Optional writable APFS clone of `rootfs` to boot instead of the base.
    /// When absent the base rootfs is attached read-only.
    public let overlay: String?
    /// Optional AF_UNIX path the helper creates and bridges to the guest
    /// vsock port. Defaults to `<state root>/<name>/relay.sock`.
    public let vsock_socket: String?
    /// Guest vsock port the helper listens on. Optional; fixed default 1024.
    public let vsock_port_id: UInt32?

    /// The vsock port bridged to the AF_UNIX socket unless the spec
    /// overrides it. Documented in docs/vz-helper.md.
    public static let defaultVsockPort: UInt32 = 1024
}

extension SpawnSpec {
    public func validate() throws {
        guard cpu > 0 else {
            throw HelperError.invalidSpec("cpu must be positive")
        }
        guard memory_mb >= 128 else {
            throw HelperError.invalidSpec("memory_mb must be at least 128")
        }
        if let port = vsock_port_id {
            guard port > 0 else {
                throw HelperError.invalidSpec("vsock_port_id must be positive")
            }
        }
        for path in [kernel, rootfs] + optionalPaths {
            guard path.hasPrefix("/") else {
                throw HelperError.invalidSpec("all image and socket paths must be absolute: \(path)")
            }
        }
        guard rootfs != overlay else {
            throw HelperError.invalidSpec("overlay must not replace the base rootfs")
        }
        if let name {
            try Self.validateInstanceName(name)
        }
    }

    /// Paths that are validated only when present.
    public var optionalPaths: [String] {
        [initrd, overlay, vsock_socket].compactMap { $0 }
    }

    /// Fail-closed filesystem check for the boot artifacts: kernel, rootfs
    /// (and initrd when given) must exist and be readable before the helper
    /// touches the registry, the socket, or the overlay clone. `overlay` is
    /// intentionally not checked — it is created here by clonefile(2).
    public func checkBootArtifacts() throws {
        for path in [kernel, rootfs] + (initrd.map { [$0] } ?? []) {
            guard FileManager.default.isReadableFile(atPath: path) else {
                throw HelperError.invalidSpec(
                    "spawn artifact missing or unreadable: \(path)"
                )
            }
        }
    }

    /// Instance names must match the vmicro registry rules exactly
    /// (crates/vmicro/src/main.rs): 1-128 ASCII letters/digits/`-`/`_`/`.`,
    /// excluding `.` and `..`.
    public static func validateInstanceName(_ name: String) throws {        if name.isEmpty || name.utf8.count > 128 || name == "." || name == ".." {
            throw HelperError.invalidSpec("invalid instance name: \(name)")
        }
        let ascii = name.utf8.allSatisfy { b in
            (b >= 0x61 && b <= 0x7A) || (b >= 0x41 && b <= 0x5A) || (b >= 0x30 && b <= 0x39)
                || b == 0x2D || b == 0x5F || b == 0x2E
        }
        guard ascii else {
            throw HelperError.invalidSpec(
                "instance name must be 1-128 ASCII letters, digits, '-', '_', or '.'"
            )
        }
    }
}

/// A validated spawn spec with every optional field resolved to concrete
/// values. Produced by `SpawnResolver.resolve`.
public struct ResolvedSpawn {
    public let spec: SpawnSpec
    /// Registry instance name (provided or generated).
    public let name: String
    /// Absolute AF_UNIX path the helper binds and bridges to the vsock port.
    public let socketPath: String
    /// Guest vsock port the host listens on (default 1024).
    public let vsockPort: UInt32
    /// Disk actually attached to the VM (overlay clone when requested).
    public let bootDisk: String
    /// True when the boot disk is the base rootfs attached read-only
    /// (no overlay requested).
    public let bootDiskReadOnly: Bool
    /// State directory for this instance (`<root>/<name>`).
    public let instanceDir: String
}

/// Resolves validated specs against the environment (state root, defaults).
public enum SpawnResolver {
    public static func resolve(spec: SpawnSpec) throws -> ResolvedSpawn {
        try spec.validate()

        let root = StateStore.stateRoot()
        let name: String
        if let provided = spec.name {
            name = provided
            if StateStore.instanceExists(name) {
                throw HelperError.runtime("instance already exists: \(name)")
            }
        } else {
            name = try generateName { candidate in !StateStore.instanceExists(candidate) }
        }
        let socketPath = spec.vsock_socket ?? StateStore.instanceDir(root: root, name: name)
            .appendingPathComponent("relay.sock").path
        let bootDisk = spec.overlay ?? spec.rootfs
        return ResolvedSpawn(
            spec: spec,
            name: name,
            socketPath: socketPath,
            vsockPort: spec.vsock_port_id ?? SpawnSpec.defaultVsockPort,
            bootDisk: bootDisk,
            bootDiskReadOnly: spec.overlay == nil,
            instanceDir: StateStore.instanceDir(root: root, name: name).path
        )
    }

    /// `vz-` + 12 random hex digits, retried on registry collisions.
    static func generateName(isFree: (String) -> Bool) throws -> String {
        for _ in 0..<8 {
            let candidate = "vz-\(String(format: "%06llx%06llx", UInt64.random(in: 0...0xFFFFFF), UInt64.random(in: 0...0xFFFFFF)))"
            if isFree(candidate) { return candidate }
        }
        throw HelperError.runtime("could not generate a free instance name")
    }
}
