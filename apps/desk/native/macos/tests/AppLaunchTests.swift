import AppKit

@main private enum AppLaunchTests {
    static func main() throws {
        let exe = URL(fileURLWithPath: CommandLine.arguments[0]).standardizedFileURL
        let app = exe.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let markers = ["T3CODE_THREAD_ID", "UNRELATED_TASK_ID", "PRIVATE_BUILD_TOKEN"]
        let mode = CommandLine.arguments.dropFirst().first
        if mode == nil {
            for key in markers { precondition(setenv(key, "test", 0) == 0) }
        }
        let env = ProcessInfo.processInfo.environment
        if mode != nil {
            guard markers.allSatisfy({ env[$0] == nil }),
                  env["HOME"] == FileManager.default.homeDirectoryForCurrentUser.path,
                  env["PATH"] == "/usr/bin:/bin:/usr/sbin:/sbin",
                  FileManager.default.currentDirectoryPath == "/" else { exit(1) }
        }
        switch mode {
        case "--spawn":
            AppLaunch.openMenu(app, mode: "--menu")
        case "--menu":
            guard getppid() == 1 else { exit(2) }
            try checkChild(exe, "--publisher")
            try Data("ok".utf8).write(to: app.deletingLastPathComponent().appendingPathComponent("result"))
        case "--publisher":
            guard getpgrp() == getpid() else { exit(3) }
        case nil:
            guard markers.allSatisfy({ env[$0] != nil }) else { fatalError("Missing test environment") }
            let config = AppLaunch.configuration()
            precondition(config.createsNewApplicationInstance && markers.allSatisfy { config.environment[$0] == nil })
            try checkChild(exe, "--publisher")
            try checkSessionHandoff()
            if env["CHECK_LAUNCH_SERVICES"] == "1" { try checkLaunchServices(exe) }
        default:
            exit(4)
        }
    }

    private static func checkSessionHandoff() throws {
        let files = FileManager.default
        let dir = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let core = dir.appendingPathComponent("Library/Application Support/io.fesen.client/publisher/core.lock")
        let lock = dir.appendingPathComponent("menu.lock")
        let exe = dir.appendingPathComponent("menu")
        try files.createDirectory(at: core.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? files.removeItem(at: dir) }
        let fd = open(lock.path, O_CREAT | O_RDWR | O_EXLOCK, 0o600)
        precondition(fd >= 0)
        defer { close(fd) }
        try Data().write(to: exe)
        let pid = getpid()
        precondition(MenuSession.owner(exe, pid: pid, lockURL: lock) == .legacy)
        MenuSession.record(fd, identity: MenuSession.identity(exe, pid: pid)!)
        precondition(MenuSession.owner(exe, pid: pid, lockURL: lock) == .current)
        precondition(MenuSession.owner(exe, pid: pid + 1, lockURL: lock) == .unknown)
        try Data("new".utf8).write(to: exe, options: .atomic)
        precondition(MenuSession.owner(exe, pid: pid, lockURL: lock) == .replaced)
        precondition(flock(fd, LOCK_UN) == 0)
        precondition(MenuSession.owner(exe, pid: pid, lockURL: lock) == .unknown)
        let publisher = open(core.path, O_CREAT | O_RDWR | O_EXLOCK, 0o600)
        precondition(publisher >= 0 && !MenuSession.publisherIdle(in: dir))
        close(publisher)
        precondition(MenuSession.publisherIdle(in: dir))
    }

    private static func checkChild(_ executable: URL, _ mode: String) throws {
        let child = AppLaunch.helper(executable, arguments: [mode])
        precondition(child.standardInput as? FileHandle == FileHandle.nullDevice)
        precondition(child.standardOutput as? FileHandle == FileHandle.nullDevice)
        precondition(child.standardError as? FileHandle == FileHandle.nullDevice)
        try child.run()
        child.waitUntilExit()
        precondition(child.terminationStatus == 0)
    }

    // Needs an Aqua session. A throwaway app exercises the real two-hop launch
    // without acquiring the user's menu/core locks or opening a network socket.
    private static func checkLaunchServices(_ exe: URL) throws {
        let files = FileManager.default
        let dir = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let contents = dir.appendingPathComponent("Probe.app/Contents")
        let binary = contents.appendingPathComponent("MacOS/probe")
        defer { try? files.removeItem(at: dir) }
        try files.createDirectory(at: binary.deletingLastPathComponent(), withIntermediateDirectories: true)
        try files.copyItem(at: exe, to: binary)
        let info: [String: Any] = [
            "CFBundleIdentifier": "com.example.probe.\(UUID().uuidString)",
            "CFBundleExecutable": "probe", "CFBundlePackageType": "APPL", "LSUIElement": true,
        ]
        let plist = try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
        try plist.write(to: contents.appendingPathComponent("Info.plist"))
        try checkChild(binary, "--spawn")
        let result = dir.appendingPathComponent("result")
        for _ in 0..<100 {
            if files.fileExists(atPath: result.path) { return }
            usleep(50_000)
        }
        fatalError("LaunchServices did not finish the menu and publisher checks")
    }
}
