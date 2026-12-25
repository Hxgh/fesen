import AppKit
import Darwin
import Foundation

// The CSS viewport begins at the content inset of the main web view, not at the window frame.
@_cdecl("ph_site_viewport_top")
func phSiteViewportTop(_ ptr: UnsafeMutableRawPointer) -> Int32 {
    let view = Unmanaged<NSView>.fromOpaque(ptr).takeUnretainedValue()
    guard let parent = view.superview, let window = view.window else { return 0 }
    let rect = view.convert(view.bounds, to: parent)
    let top = parent.isFlipped ? rect.minY - parent.bounds.minY : parent.bounds.maxY - rect.maxY
    let contentInset = view.enclosingScrollView?.contentInsets.top ?? 0
    let windowInset = window.styleMask.contains(.fullSizeContentView)
        ? 0
        : window.frame.height - window.contentLayoutRect.maxY
    return Int32((max(top + contentInset, windowInset, 0) * window.backingScaleFactor).rounded())
}

@_cdecl("ph_host_notify_status")
func hostNotifyStatus(_ state: Int32) {
    let path = Bundle.main.bundleURL.standardizedFileURL.path
    DistributedNotificationCenter.default().postNotificationName(
        MenuBarPreference.statusChanged,
        object: path,
        userInfo: ["state": Int(state)],
        deliverImmediately: true
    )
}

@MainActor
final class AppleHost {
    static let shared = AppleHost()

    private var tray: NSRunningApplication?
    private var launchingTray = false

    func openTray(force: Bool = false) {
        guard force || MenuBarPreference.local.enabled else { closeTray(); return }
        guard !launchingTray else { return }
        let executable = MenuBarPreference.menuAppURL(in: Bundle.main.bundleURL)
            .appendingPathComponent("Contents/MacOS/fesen-menu")
        for app in NSWorkspace.shared.runningApplications where !app.isTerminated &&
            MenuBarPreference.isMenu(app.executableURL, in: Bundle.main.bundleURL) {
            let owner = MenuSession.owner(executable, pid: app.processIdentifier)
            if app.isFinishedLaunching {
                // Legacy menus cancel normal quit while the menu preference is on.
                // Only retire the idle, same-bundle instance left by an upgrade.
                if (owner == .legacy || owner == .replaced), MenuSession.publisherIdle(),
                   (owner == .legacy ? app.forceTerminate() : app.terminate()) {
                    continue
                }
            }
            tray = app
            if force && owner == .current {
                DistributedNotificationCenter.default().postNotificationName(
                    MenuBarPreference.ensurePublisher, object: Bundle.main.bundleURL.standardizedFileURL.path,
                    userInfo: ["pid": app.processIdentifier], deliverImmediately: true
                )
            }
            return
        }
        tray = nil
        let process = AppLaunch.helper(executable, arguments: ["--spawn", "--local"])
        launchingTray = true
        process.terminationHandler = { [weak self] _ in
            DispatchQueue.main.async {
                guard let self else { return }
                self.launchingTray = false
                self.tray = NSWorkspace.shared.runningApplications.first {
                    !$0.isTerminated && MenuBarPreference.isMenu($0.executableURL, in: self.bundleURLIfAny())
                }
            }
        }
        if (try? process.run()) == nil {
            launchingTray = false
        }
    }

    private func bundleURLIfAny() -> URL { Bundle.main.bundleURL }

    func closeTray() {
        _ = tray?.terminate()
        tray = nil
        // Reopened GUIs don't own the old launch handle. Match only the menu executable, never the core.
        let bundle = Bundle.main.bundleURL
        DistributedNotificationCenter.default().postNotificationName(MenuBarPreference.changed,
            object: bundle.standardizedFileURL.path, userInfo: nil, deliverImmediately: true)
        let running = NSWorkspace.shared.runningApplications.filter { MenuBarPreference.isMenu($0.executableURL, in: bundle) }
        for app in running {
            _ = app.terminate()
        }
        if !running.isEmpty {
            let deadline = Date().addingTimeInterval(0.45)
            while Date() < deadline && running.contains(where: { !$0.isTerminated }) {
                usleep(20_000)
            }
        }
    }
}

@_cdecl("ph_host_configure_window_mode")
@MainActor func hostConfigureWindowMode(_ ptr: UnsafeMutableRawPointer, _ compact: Int32) {
    let window = Unmanaged<NSWindow>.fromOpaque(ptr).takeUnretainedValue()
    window.titleVisibility = .hidden
    window.titlebarAppearsTransparent = true
    window.titlebarSeparatorStyle = .none
    if window.toolbar == nil {
        window.toolbar = NSToolbar(identifier: "io.fesen.client.titlebar")
    }
    window.toolbarStyle = compact != 0 ? .unifiedCompact : .unified
    if let close = window.standardWindowButton(.closeButton),
       let titlebarView = close.superview {
        for sub in titlebarView.subviews where !(sub is NSControl) {
            sub.isHidden = true
        }
        if let container = titlebarView.superview {
            for sub in container.subviews where sub !== titlebarView {
                sub.isHidden = true
            }
        }
    }
}

@_cdecl("ph_host_publisher_main")
func hostPublisherMain() {
    guard Bundle.main.bundleIdentifier == "io.fesen.client" else { return }
    // Keep the background publisher off AppKit: a windowless .prohibited NSApplication
    // is terminated by macOS loginwindow (~30s) via kAEQuitApplication + SIGTERM.
    let queue = DispatchQueue(label: "io.fesen.client.publisher", qos: .utility)
    let physical = PhysicalNetwork()
    physical.start(on: queue) { ph_publisher_changed() }
    signal(SIGTERM, SIG_IGN)
    signal(SIGINT, SIG_IGN)
    let term = DispatchSource.makeSignalSource(signal: SIGTERM, queue: queue)
    term.setEventHandler { ph_publisher_stop(SIGTERM) }
    term.resume()
    let intr = DispatchSource.makeSignalSource(signal: SIGINT, queue: queue)
    intr.setEventHandler { ph_publisher_stop(SIGINT) }
    intr.resume()
    defer {
        term.cancel()
        intr.cancel()
        physical.stop()
    }
    ph_publisher_run()
}

@_cdecl("ph_host_launch_publisher")
func hostLaunchPublisher(_ context: UInt, _ done: @escaping @convention(c) (UInt, Int32) -> Void) {
    DispatchQueue.main.async {
        let bundle = Bundle.main
        guard bundle.bundleIdentifier == "io.fesen.client",
              bundle.bundleURL.pathExtension == "app"
        else {
            done(context, 0); return
        }
        AppleHost.shared.openTray(force: true)
        done(context, 1)
    }
}

@_cdecl("ph_host_menu_bar_setting")
@MainActor func hostMenuBarSetting(_ value: Int32) -> Int32 {
    let preference = MenuBarPreference.local
    if value != -1 {
        guard (value == 0 || value == 1), preference.set(value == 1) else { return -1 }
        if value == 1 { AppleHost.shared.openTray() }
        DistributedNotificationCenter.default().postNotificationName(
            MenuBarPreference.changed,
            object: Bundle.main.bundleURL.standardizedFileURL.path,
            userInfo: nil,
            deliverImmediately: true
        )
    }
    return preference.enabled ? 1 : 0
}

@_cdecl("ph_host_tray")
func hostTray() {
    if Thread.isMainThread {
        MainActor.assumeIsolated { AppleHost.shared.openTray() }
    } else {
        DispatchQueue.main.sync { AppleHost.shared.openTray() }
    }
}

@_cdecl("ph_host_close_tray")
func hostCloseTray() {
    if Thread.isMainThread {
        MainActor.assumeIsolated { AppleHost.shared.closeTray() }
    } else {
        DispatchQueue.main.sync { AppleHost.shared.closeTray() }
    }
}
