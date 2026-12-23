import Foundation

struct MenuBarPreference {
    static let local = MenuBarPreference(domain: "io.fesen.client")
    static let changed = Notification.Name("io.fesen.client.menuBarOnCloseChanged")
    static let statusChanged = Notification.Name("io.fesen.client.statusChanged")
    static let ensurePublisher = Notification.Name("io.fesen.client.ensurePublisher")
    private let domain: CFString
    private let key = "menuBarOnClose" as CFString

    init(domain: String) { self.domain = domain as CFString }

    var enabled: Bool { (CFPreferencesCopyAppValue(key, domain) as? Bool) ?? true }

    func set(_ enabled: Bool) -> Bool {
        CFPreferencesSetAppValue(key, enabled ? kCFBooleanTrue : kCFBooleanFalse, domain)
        return CFPreferencesAppSynchronize(domain)
    }

    func refresh() -> Bool {
        _ = CFPreferencesAppSynchronize(domain)
        return enabled
    }

    static func menuAppURL(in bundle: URL) -> URL {
        bundle.standardizedFileURL.appendingPathComponent("Contents/Helpers/FesenMenu.app")
    }

    static func isMenu(_ executable: URL?, in bundle: URL) -> Bool {
        executable?.standardizedFileURL == menuAppURL(in: bundle).appendingPathComponent("Contents/MacOS/fesen-menu")
    }
}

// A bundle swap reuses the pathname, not the executable. Record the actual
// instance under the existing singleton lock rather than rereading Info.plist.
enum MenuSession {
    static let lock = FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent("Library/Caches/io.fesen.client/menu.lock")

    static func identity(_ executable: URL, pid: pid_t) -> String? {
        var info = stat()
        guard stat(executable.path, &info) == 0 else { return nil }
        return "\(pid):\(info.st_dev):\(info.st_ino)"
    }

    static func record(_ fd: Int32, identity: String) {
        let bytes = Array(identity.utf8)
        if pwrite(fd, bytes, bytes.count, 0) == bytes.count {
            _ = ftruncate(fd, off_t(bytes.count))
        }
    }

    enum Owner { case current, replaced, legacy, unknown }

    static func owner(_ executable: URL, pid: pid_t, lockURL: URL = lock) -> Owner {
        guard let current = identity(executable, pid: pid) else { return .unknown }
        let fd = open(lockURL.path, O_RDONLY | O_NOFOLLOW)
        guard fd >= 0 else { return .unknown }
        defer { close(fd) }
        guard flock(fd, LOCK_EX | LOCK_NB) != 0, errno == EWOULDBLOCK else { return .unknown }
        var bytes = [UInt8](repeating: 0, count: 80)
        let count = read(fd, &bytes, bytes.count)
        guard count >= 0, count < bytes.count else { return .unknown }
        // Menus predating session tracking held an empty lock file.
        if count == 0 { return .legacy }
        let recorded = String(decoding: bytes.prefix(count), as: UTF8.self)
        guard recorded.hasPrefix("\(pid):") else { return .unknown }
        return recorded == current ? .current : .replaced
    }

    static func publisherIdle(in home: URL = FileManager.default.homeDirectoryForCurrentUser) -> Bool {
        let path = home.appendingPathComponent("Library/Application Support/io.fesen.client/publisher/core.lock")
        let fd = open(path.path, O_RDWR | O_NOFOLLOW)
        guard fd >= 0 else { return errno == ENOENT }
        defer { close(fd) }
        return flock(fd, LOCK_EX | LOCK_NB) == 0
    }
}
