import Foundation
import Testing

@testable import VZMicroKit

/// Serialized: several tests mutate the process-wide VMICRO_STATE_DIR.
@Suite(.serialized)
struct HelperTests {
    private func makeSpec(
        kernel: String = "/img/vmlinux",
        rootfs: String = "/img/rootfs.img",
        cpu: Int = 2,
        memoryMb: Int = 1024,
        name: String? = nil,
        overlay: String? = "/img/overlay.img",
        vsockSocket: String? = nil,
        vsockPort: UInt32? = nil
    ) throws -> SpawnSpec {
        var object: [String: Any] = [
            "kernel": kernel,
            "rootfs": rootfs,
            "cpu": cpu,
            "memory_mb": memoryMb,
        ]
        if let name { object["name"] = name }
        if let overlay { object["overlay"] = overlay }
        if let vsockSocket { object["vsock_socket"] = vsockSocket }
        if let vsockPort { object["vsock_port_id"] = vsockPort }
        let data = try JSONSerialization.data(withJSONObject: object)
        return try JSONDecoder().decode(SpawnSpec.self, from: data)
    }

    // MARK: spec validation

    @Test func validSpecPasses() throws {
        try makeSpec().validate()
        try makeSpec(overlay: nil).validate()
        try makeSpec(vsockPort: 4096).validate()
    }

    @Test func rejectsBadResources() throws {
        #expect(throws: Error.self) { try makeSpec(cpu: 0).validate() }
        #expect(throws: Error.self) { try makeSpec(cpu: -1).validate() }
        #expect(throws: Error.self) { try makeSpec(memoryMb: 127).validate() }
        #expect(throws: Error.self) { try makeSpec(vsockPort: 0).validate() }
    }

    @Test func rejectsRelativePaths() throws {
        #expect(throws: Error.self) { try makeSpec(kernel: "vmlinux").validate() }
        #expect(throws: Error.self) { try makeSpec(rootfs: "rootfs.img").validate() }
        #expect(throws: Error.self) { try makeSpec(overlay: "overlay.img").validate() }
        #expect(throws: Error.self) { try makeSpec(vsockSocket: "relay.sock").validate() }
    }

    @Test func rejectsOverlayEqualToRootfs() throws {
        #expect(throws: Error.self) { try makeSpec(overlay: "/img/rootfs.img").validate() }
    }

    @Test func instanceNameRulesMatchVmicroRegistry() throws {        try SpawnSpec.validateInstanceName("demo-1_2.3")
        try SpawnSpec.validateInstanceName(String(repeating: "a", count: 128))
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName("") }
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName(".") }
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName("..") }
        #expect(throws: Error.self) {
            try SpawnSpec.validateInstanceName(String(repeating: "a", count: 129))
        }
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName("a/b") }
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName("a b") }
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName("Ümlaut") }
        #expect(throws: Error.self) { try SpawnSpec.validateInstanceName("ok:NAME_1.x-y") }
    }

    // MARK: resolver defaults

    @Test func bootArtifactsFailClosedOnMissingFiles() throws {
        let missing = try makeSpec(kernel: "/img/definitely-not-here-vmlinux")
        #expect(throws: Error.self) { try missing.checkBootArtifacts() }

        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("vzmicro-artifacts-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let kernel = dir.appendingPathComponent("vmlinux").path
        let rootfs = dir.appendingPathComponent("rootfs.img").path
        try Data("kernel".utf8).write(to: URL(fileURLWithPath: kernel))
        try Data("rootfs".utf8).write(to: URL(fileURLWithPath: rootfs))

        try makeSpec(kernel: kernel, rootfs: rootfs).checkBootArtifacts()
        try makeSpec(kernel: kernel, rootfs: rootfs, overlay: nil).checkBootArtifacts()
        // initrd, when given, is also a required artifact.
        #expect(throws: Error.self) {
            let data = try JSONSerialization.data(withJSONObject: [
                "kernel": kernel, "rootfs": rootfs, "cpu": 2, "memory_mb": 1024,
                "initrd": dir.appendingPathComponent("missing-initrd").path,
            ])
            let spec = try JSONDecoder().decode(SpawnSpec.self, from: data)
            try spec.checkBootArtifacts()
        }
    }

    @Test func resolveAppliesDocumentedDefaults() throws {
        let resolved = try SpawnResolver.resolve(spec: makeSpec())
        #expect(resolved.vsockPort == SpawnSpec.defaultVsockPort)
        #expect(SpawnSpec.defaultVsockPort == 1024)
        #expect(resolved.bootDisk == "/img/overlay.img")
        #expect(!resolved.bootDiskReadOnly) // overlay boots read-write
        #expect(resolved.socketPath == resolved.instanceDir + "/relay.sock")
    }

    @Test func resolveWithoutOverlayBootsBaseReadOnly() throws {
        let resolved = try SpawnResolver.resolve(spec: makeSpec(overlay: nil))
        #expect(resolved.bootDisk == "/img/rootfs.img")
        #expect(resolved.bootDiskReadOnly)
    }

    @Test func resolveHonorsExplicitSocketPathAndPort() throws {
        let resolved = try SpawnResolver.resolve(
            spec: makeSpec(vsockSocket: "/run/demo.sock", vsockPort: 4096)
        )
        #expect(resolved.socketPath == "/run/demo.sock")
        #expect(resolved.vsockPort == 4096)
    }

    @Test func resolveRejectsExistingInstanceAndGeneratesFreeNames() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("vzmicro-tests-\(UUID().uuidString)")
        setenv("VMICRO_STATE_DIR", dir.path, 1)
        defer { unsetenv("VMICRO_STATE_DIR") }

        try FileManager.default.createDirectory(
            at: dir.appendingPathComponent("taken"),
            withIntermediateDirectories: true
        )
        try Data("{}".utf8).write(
            to: dir.appendingPathComponent("taken").appendingPathComponent("instance.json")
        )
        #expect(throws: Error.self) { try SpawnResolver.resolve(spec: makeSpec(name: "taken")) }
        let generated = try SpawnResolver.resolve(spec: makeSpec())
        #expect(generated.name != "taken")
        try? FileManager.default.removeItem(at: dir)
    }

    // MARK: instance registry round-trip

    @Test func instanceRecordRoundTripMatchesVmicroSchema() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("vzmicro-tests-\(UUID().uuidString)")
        setenv("VMICRO_STATE_DIR", dir.path, 1)
        defer { unsetenv("VMICRO_STATE_DIR") }

        let record = InstanceRecord(
            pid: 4242,
            socket_path: dir.appendingPathComponent("demo")
                .appendingPathComponent("relay.sock").path,
            image: "/img/overlay.img",
            created_unix: 1_700_000_000
        )
        try StateStore.writeInstance(record, dir: dir.appendingPathComponent("demo"))

        // The file must decode exactly as the Rust vmicro registry expects:
        // keys pid, socket_path, image, created_unix — nothing more.
        let raw = try Data(
            contentsOf: dir.appendingPathComponent("demo").appendingPathComponent("instance.json")
        )
        let object = try #require(
            try JSONSerialization.jsonObject(with: raw) as? [String: Any]
        )
        #expect(Set(object.keys) == ["pid", "socket_path", "image", "created_unix"])
        #expect(object["pid"] as? Int == 4242)
        #expect(object["created_unix"] as? Int == 1_700_000_000)

        let read = try StateStore.readInstance(name: "demo").record
        #expect(read == record)
        #expect(StateStore.processAlive(UInt32(ProcessInfo.processInfo.processIdentifier)))
        #expect(!StateStore.processAlive(UInt32.max))

        StateStore.cleanupInstance(
            dir: dir.appendingPathComponent("demo"),
            socketPath: record.socket_path
        )
        #expect(!StateStore.instanceExists("demo"))
        try? FileManager.default.removeItem(at: dir)
    }

    // MARK: AF_UNIX listener

    @Test func unixListenerBindsAndRefusesLivePeer() throws {
        let path = FileManager.default.temporaryDirectory
            .appendingPathComponent("vzmicro-\(UUID().uuidString).sock").path

        let first = try UnixSocket.listen(at: path)
        defer {
            close(first)
            unlink(path)
        }
        // A second listener on the same live endpoint must fail closed.
        #expect(throws: Error.self) { try UnixSocket.listen(at: path) }
    }

    @Test func unixListenerRejectsOverlongPath() throws {
        let long = "/" + String(repeating: "a", count: 200)
        #expect(throws: Error.self) { try UnixSocket.listen(at: long) }
    }

    // MARK: version

    @Test func versionLineShape() {
        let line = Version.line(executablePath: "/nonexistent/vz-micro")
        let fields = line.split(separator: " ")
        #expect(fields.count == 3)
        #expect(fields[0] == "vz-micro")
        #expect(fields[1] == vzMicroSemVer)
        #expect(fields[2].hasPrefix("sha256-"))
        let hex = String(fields[2].dropFirst("sha256-".count))
        #expect(hex.count == 64)
        #expect(hex.allSatisfy { $0.isHexDigit && !$0.isUppercase })
    }
}
