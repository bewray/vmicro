import Foundation
import VZMicroKit

/// vz-micro — macOS Virtualization.framework helper for vmicro.
///
/// Verbs (docs/contract.md): `spawn` (JSON spec on stdin), `status <name>`,
/// `stop <name>`, plus `--version`. Human-readable diagnostics on stderr,
/// machine-readable results on stdout. Exit codes: 0 success, 2 usage/spec
/// error, 1 runtime failure, 129 unknown instance (status), matching the
/// contract's reserved table where applicable.
enum Helper {
    static func run(arguments: [String]) throws -> Int32 {
        guard let verb = arguments.first else {
            throw HelperError.usage("usage: vz-micro spawn|status <name>|stop <name>|--version")
        }
        switch verb {
        case "spawn":
            try spawn()
        case "status":
            guard arguments.count == 2 else {
                throw HelperError.usage("usage: vz-micro status <name>")
            }
            return status(name: arguments[1])
        case "stop":
            guard arguments.count == 2 else {
                throw HelperError.usage("usage: vz-micro stop <name>")
            }
            return stop(name: arguments[1])
        default:
            throw HelperError.usage("unknown verb: \(verb)")
        }
    }

    // MARK: spawn

    /// Boots the VM on the main queue and keeps the main run loop alive for
    /// Virtualization callbacks. Never returns on success.
    static func spawn() throws -> Never {
        let data = FileHandle.standardInput.readDataToEndOfFile()
        guard !data.isEmpty else {
            throw HelperError.usage("spawn expects a JSON spec on stdin")
        }
        let spec: SpawnSpec
        do {
            spec = try JSONDecoder().decode(SpawnSpec.self, from: data)
        } catch {
            throw HelperError.invalidSpec("invalid spawn spec JSON: \(error.localizedDescription)")
        }
        let resolved = try SpawnResolver.resolve(spec: spec)
        // Fail closed on missing boot artifacts before any side effect.
        try spec.checkBootArtifacts()

        // Overlay first: fail before any durable state exists. The base
        // rootfs is never written; the clone becomes the writable boot disk.
        if let overlay = resolved.spec.overlay {
            try DiskOverlay.prepare(base: resolved.spec.rootfs, overlay: overlay)
        }

        let listenerFd = try UnixSocket.listen(at: resolved.socketPath)
        let instanceDir = URL(fileURLWithPath: resolved.instanceDir, isDirectory: true)
        do {
            try StateStore.writeInstance(
                InstanceRecord(
                    pid: UInt32(ProcessInfo.processInfo.processIdentifier),
                    socket_path: resolved.socketPath,
                    image: resolved.bootDisk,
                    created_unix: UInt64(Date().timeIntervalSince1970)
                ),
                dir: instanceDir
            )
        } catch {
            close(listenerFd)
            unlink(resolved.socketPath)
            throw error
        }

        // Own process group: `vmicro stop` signals kill(-pid, SIGTERM).
        if setpgid(0, 0) != 0 {
            FileHandle.standardError.write(Data(
                "vz-micro: setpgid failed (\(String(cString: strerror(errno)))); vmicro stop may not reach this process\n".utf8
            ))
        }

        let runtime = VMRuntime(resolved: resolved, listenerFd: listenerFd) {
            // The contract's spawn success line: instance id + bridge socket.
            let out = FileHandle.standardOutput
            out.write(Data("\(resolved.name) \(resolved.socketPath)\n".utf8))
            out.closeFile()
        }
        DispatchQueue.main.async {
            do {
                // VZ configuration and VM objects are created on main, as are
                // VM start and all framework callbacks.
                let configuration = try VMConfiguration.make(resolved: resolved)
                runtime.boot(configuration: configuration)
            } catch {
                // Fail closed: no half-registered instances.
                runtime.finish(ExitCode.generic, message: "vm configuration rejected: \(error)")
            }
        }
        RunLoop.main.run()
        dispatchMain() // RunLoop.main.run() is expected to be permanent.
    }

    // MARK: status

    static func status(name: String) -> Int32 {
        let record: InstanceRecord
        do {
            record = try StateStore.readInstance(name: name).record
        } catch {
            FileHandle.standardError.write(Data("vz-micro: \(error)\n".utf8))
            return ExitCode.unknownInstance
        }
        // The helper can only vouch for its own process; authoritative RPC
        // liveness probing stays with `vmicro status` (PING over the bridge).
        let state = StateStore.processAlive(record.pid) ? "running" : "stopped"
        let payload: [String: Any] = [
            "name": name,
            "state": state,
            "pid": Int(record.pid),
            "image": record.image,
        ]
        do {
            let data = try JSONSerialization.data(
                withJSONObject: payload,
                options: [.sortedKeys, .withoutEscapingSlashes]
            )
            print(String(decoding: data, as: UTF8.self))
        } catch {
            FileHandle.standardError.write(Data("vz-micro: \(error)\n".utf8))
            return ExitCode.generic
        }
        return ExitCode.ok
    }

    // MARK: stop

    static func stop(name: String) -> Int32 {
        let dir: URL
        let record: InstanceRecord
        do {
            let instance = try StateStore.readInstance(name: name)
            dir = instance.dir
            record = instance.record
        } catch {
            // Unknown instance: stop is idempotent.
            return ExitCode.ok
        }
        terminate(pid: record.pid)
        StateStore.cleanupInstance(dir: dir, socketPath: record.socket_path)
        return ExitCode.ok
    }

    /// SIGTERM to the instance's process group (helper-spawned VMs are
    /// their own pgid), 10s grace like `vmicro stop`, then SIGKILL.
    static func terminate(pid: UInt32) {
        guard StateStore.processAlive(pid) else { return }
        let target = pid_t(pid)
        let sentToGroup = kill(-target, SIGTERM) == 0
        if !sentToGroup {
            kill(target, SIGTERM)
        }
        for _ in 0..<100 {
            if !StateStore.processAlive(pid) { return }
            usleep(100_000)
        }
        if kill(-target, SIGKILL) != 0 {
            kill(target, SIGKILL)
        }
        for _ in 0..<20 {
            if !StateStore.processAlive(pid) { return }
            usleep(100_000)
        }
    }
}

do {
    let arguments = Array(CommandLine.arguments.dropFirst())
    if arguments.contains("--version") || arguments.contains("-V") {
        print(Version.line())
        exit(ExitCode.ok)
    }
    let code = try Helper.run(arguments: arguments)
    exit(code)
} catch {
    FileHandle.standardError.write(Data("vz-micro: \(error)\n".utf8))
    exit(ExitCode.code(for: error))
}
