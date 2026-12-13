import Darwin
import Foundation

/// AF_UNIX listener management for the vsock bridge endpoint.
///
/// Layout contract (docs/contract.md + docs/vz-helper.md): the helper binds
/// one AF_UNIX path per VM (by default `<state root>/<name>/relay.sock`),
/// accepts one client at a time, and pumps raw bytes bidirectionally between
/// the accepted connection and the guest vsock port. It speaks no framing of
/// its own — protocol peers are vmicro and the guest agent.
public enum UnixSocket {
    /// macOS `sockaddr_un.sun_path` limit including the NUL terminator.
    static let maxPathBytes = 103

    /// Creates, binds and listens on an AF_UNIX stream socket at `path`,
    /// removing the file at process exit time (see VMRuntime cleanup).
    ///
    /// A leftover socket file from a crashed helper is adopted only when the
    /// endpoint is dead (connect(2) refused): the helper is fail-closed about
    /// a live peer and refuses to steal an in-use socket.
    public static func listen(at path: String) throws -> Int32 {
        let bytes = Array(path.utf8)
        guard bytes.count <= maxPathBytes else {
            throw HelperError.invalidSpec(
                "socket path is longer than \(maxPathBytes) bytes (sun_path limit): \(path)"
            )
        }

        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw HelperError.runtime("socket(AF_UNIX): \(String(cString: strerror(errno)))")
        }

        var bound = false
        do {
            bound = try bindSocket(fd, path)
            guard Darwin.listen(fd, 8) == 0 else {
                throw HelperError.runtime(
                    "listen(\(path)): \(String(cString: strerror(errno)))"
                )
            }
            return fd
        } catch {
            close(fd)
            if bound { unlink(path) }
            throw error
        }
    }

    /// Bind with stale-socket adoption; returns whether the file is now ours.
    private static func bindSocket(_ fd: Int32, _ path: String) throws -> Bool {
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        let bytes = Array(path.utf8)
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            dst.baseAddress!.copyMemory(from: bytes, byteCount: bytes.count)
        }
        let result = withUnsafePointer(to: &addr) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                bind(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        if result == 0 { return true }

        guard errno == EADDRINUSE else {
            throw HelperError.runtime(
                "bind(\(path)): \(String(cString: strerror(errno)))"
            )
        }
        // EADDRINUSE: either a live helper or a stale file. Probe once.
        switch probeConnect(path: path) {
        case .refused, .missing:
            try? FileManager.default.removeItem(atPath: path)
            let retry = withUnsafePointer(to: &addr) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                    bind(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
                }
            }
            guard retry == 0 else {
                throw HelperError.runtime(
                    "bind(\(path)) after stale-socket cleanup: \(String(cString: strerror(errno)))"
                )
            }
            return true
        case .connected:
            throw HelperError.runtime(
                "socket \(path) is already served by a live process; refusing to rebind"
            )
        }
    }

    enum ProbeResult { case connected, refused, missing }

    private static func probeConnect(path: String) -> ProbeResult {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return .refused }
        defer { close(fd) }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        let bytes = Array(path.utf8)
        if bytes.count > maxPathBytes { return .refused }
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            dst.baseAddress!.copyMemory(from: bytes, byteCount: bytes.count)
        }
        let result = withUnsafePointer(to: &addr) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                connect(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        if result == 0 { return .connected }
        switch errno {
        case ECONNREFUSED, ENOENT:
            // Refusal covers both a dead listener behind a leftover file and
            // the (macOS) case where connect to an orphaned socket node fails.
            return .refused
        case EACCES:
            // A file we cannot even probe: treat as live to stay fail-closed.
            return .connected
        default:
            return .refused
        }
    }
}

/// APFS clonefile(2) overlay preparation. Copy-on-write only: if the clone
/// is refused, spawn fails explicitly instead of falling back to a full
/// copy, which would silently change disk-usage semantics.
public enum DiskOverlay {
    public static func prepare(base: String, overlay: String) throws {
        if FileManager.default.fileExists(atPath: overlay),
           let attributes = try? FileManager.default.attributesOfItem(atPath: overlay),
           let size = attributes[.size] as? NSNumber,
           size.int64Value > 0
        {
            fputs("vz-micro: reusing existing overlay \(overlay)\n", stderr)
            return
        }

        let result = base.withCString { source in
            overlay.withCString { destination in
                clonefile(source, destination, 0)
            }
        }
        guard result == 0 else {
            let reason = String(cString: strerror(errno))
            throw HelperError.runtime(
                "clonefile(\(base) -> \(overlay)) failed: \(reason); fallback copy is disabled"
            )
        }
    }
}
