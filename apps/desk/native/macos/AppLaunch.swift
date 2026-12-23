import AppKit

// Installed helpers belong to the login session, not the shell or IDE that opened the GUI.
// Set this before exec: changing the environment in a running helper is too late.
enum AppLaunch {
    private static var environment: [String: String] {
        let parent = ProcessInfo.processInfo.environment
        var env = [
            "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
            "HOME": FileManager.default.homeDirectoryForCurrentUser.path,
            "TMPDIR": FileManager.default.temporaryDirectory.path,
            "USER": NSUserName(),
            "LOGNAME": NSUserName(),
        ]
        for key in ["LANG", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LC_TIME", "LC_NUMERIC", "LC_MONETARY", "LC_COLLATE"] {
            env[key] = parent[key]
        }
        return env
    }

    static func helper(_ executable: URL, arguments: [String]) -> Process {
        let process = Process()
        process.executableURL = executable
        process.arguments = arguments
        process.environment = environment
        process.currentDirectoryURL = URL(fileURLWithPath: "/", isDirectory: true)
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        return process
    }

    static func configuration() -> NSWorkspace.OpenConfiguration {
        let config = NSWorkspace.OpenConfiguration()
        config.createsNewApplicationInstance = true
        config.environment = environment
        return config
    }

    // Only called by the short-lived, non-AppKit launcher. LaunchServices must
    // own the menu's application session even after the GUI has exited.
    static func openMenu(_ app: URL, mode: String) {
        let config = configuration()
        config.activates = false
        config.arguments = [mode]
        let done = DispatchSemaphore(value: 0)
        NSWorkspace.shared.openApplication(at: app, configuration: config) { _, _ in
            done.signal()
        }
        _ = done.wait(timeout: .now() + 5)
    }
}
