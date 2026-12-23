import AppKit
import Darwin
import Foundation
import NetworkExtension
import Security
import SystemExtensions

private let providerID = "io.fesen.client.tunnel"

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

enum HostFailure: String, Error {
    case offline = "not_connected"
    case extensionSetup = "extension_setup"
    case extensionPermission = "extension_permission"
    case extensionUnsigned = "extension_unsigned"
    case extensionFailed = "extension_failed"
    case extensionLocation = "extension_location"
    case extensionRestart = "extension_restart"
}

private func signingInfo(_ url: URL) -> [String: Any]? {
    var code: SecStaticCode?
    var info: CFDictionary?
    guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
          SecCodeCopySigningInformation(code, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess
    else { return nil }
    return info as? [String: Any]
}

private func packageFailure() -> HostFailure? {
    let app = Bundle.main.bundleURL
    let tunnel = app.appendingPathComponent("Contents/Library/SystemExtensions/\(providerID).systemextension")
    let executableEntitlements = kSecCodeInfoEntitlementsDict as String
    let team = kSecCodeInfoTeamIdentifier as String
    let network = "com.apple.developer.networking.networkextension"
    let capability = "packet-tunnel-provider-systemextension"
    let profile = "Contents/embedded.provisionprofile"
    guard FileManager.default.fileExists(atPath: app.appendingPathComponent(profile).path),
          FileManager.default.fileExists(atPath: tunnel.appendingPathComponent(profile).path),
          let appInfo = signingInfo(app), let tunnelInfo = signingInfo(tunnel),
          let appTeam = appInfo[team] as? String, !appTeam.isEmpty, appTeam == tunnelInfo[team] as? String,
          let host = appInfo[executableEntitlements] as? [String: Any],
          let provider = tunnelInfo[executableEntitlements] as? [String: Any],
          host["com.apple.developer.system-extension.install"] as? Bool == true,
          (host[network] as? [String])?.contains(capability) == true,
          (provider[network] as? [String])?.contains(capability) == true
    else { return .extensionUnsigned }
    return nil
}

private let invalidPackage = packageFailure()

@_cdecl("ph_host_can_route")
func hostCanRoute() -> Int32 { invalidPackage == nil ? 1 : 0 }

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

    private var manager: NETunnelProviderManager?
    private let activation = Activation()
    private var installation: Task<NETunnelProviderManager, Error>?
    private var tray: NSRunningApplication?
    private var launchingTray = false

    func find(refresh: Bool = false) async throws -> NETunnelProviderManager? {
        if refresh || manager == nil {
            manager = try await NETunnelProviderManager.loadAllFromPreferences().first {
                ($0.protocolConfiguration as? NETunnelProviderProtocol)?.providerBundleIdentifier == providerID
            }
        }
        return manager
    }

    func extensionStatus() async -> [String: Any] {
        func status(_ state: String, installed: Bool = false, enable: Bool = false, pane: String? = nil) -> [String: Any] {
            ["state": state, "signed": state != "unsigned", "extension_installed": installed,
             "can_enable": enable, "can_open_settings": pane != nil, "settings_pane": pane as Any? ?? NSNull()]
        }
        guard invalidPackage == nil else { return status("unsigned") }
        let probe = await PropertiesProbe.read()
        let existing = try? await find(refresh: true)
        if activation.blocker == .extensionRestart { return status("needs_restart") }
        if activation.lastFailure == .extensionLocation || probe.failure == .extensionLocation {
            return status("bad_location")
        }
        if activation.lastFailure == .extensionUnsigned || probe.failure == .extensionUnsigned {
            return status("unsigned")
        }
        let enabled = probe.properties?.contains { $0.isEnabled && !$0.isUninstalling } == true
        if enabled {
            activation.markEnabled()
        } else if probe.properties?.contains(where: { $0.isAwaitingUserApproval }) == true ||
                    activation.blocker == .extensionPermission {
            return status("needs_approval", pane: "extensions")
        } else if probe.properties != nil {
            activation.markMissing()
        }
        if enabled || probe.properties == nil, let existing {
            if !existing.isEnabled { return status("profile_disabled", installed: true, enable: true, pane: "vpn") }
            return status(existing.connection.status == .connected ? "active" : "ready", installed: true)
        }
        if activation.lastFailure == .extensionFailed {
            return status("failed", enable: true, pane: "extensions")
        }
        return status("needs_setup", installed: enabled, enable: true)
    }

    private func install(_ existing: NETunnelProviderManager?) async throws -> NETunnelProviderManager {
        if let installation { return try await installation.value }
        let task = Task {
            try await activation.activate()
            let manager = existing ?? NETunnelProviderManager()
            let proto = (manager.protocolConfiguration as? NETunnelProviderProtocol) ?? NETunnelProviderProtocol()
            proto.providerBundleIdentifier = providerID
            proto.serverAddress = "fesen"
            if proto.providerConfiguration?["profile"] == nil {
                let profile = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
                proto.providerConfiguration = ["profile": profile]
            }
            manager.protocolConfiguration = proto
            manager.localizedDescription = "Fesen"
            manager.isEnabled = true
            do {
                try await manager.saveToPreferences()
                try await manager.loadFromPreferences()
                guard manager.isEnabled else { throw HostFailure.extensionFailed }
            } catch {
                self.manager = nil
                throw HostFailure.extensionFailed
            }
            self.manager = manager
            return manager
        }
        installation = task
        defer { installation = nil }
        return try await task.value
    }

    func call(_ request: Data, launch: Bool, attaching: Bool = false) async throws -> Data {
        if launch || attaching, let invalidPackage { throw invalidPackage }
        let stored: NETunnelProviderManager?
        let refresh = launch && attaching && (self.manager?.isEnabled != true ||
            [.invalid, .disconnected].contains(self.manager?.connection.status ?? .invalid))
        do { stored = try await find(refresh: refresh) }
        catch { throw launch || attaching ? HostFailure.extensionFailed : HostFailure.offline }
        let manager: NETunnelProviderManager
        // A saved VPN profile can outlive the extension it references.
        if let stored, stored.isEnabled, !(launch && attaching && activation.needsActivation) {
            manager = stored
        } else if launch && attaching {
            manager = try await install(stored)
        } else if attaching {
            throw activation.blocker ?? HostFailure.extensionSetup
        } else {
            throw HostFailure.offline
        }
        guard let session = manager.connection as? NETunnelProviderSession else {
            self.manager = nil
            throw HostFailure.offline
        }
        if launch && [.invalid, .disconnected].contains(session.status) {
            do {
                try session.startVPNTunnel()
            } catch {
                self.manager = nil
                throw error
            }
        }
        if launch {
            for _ in 0..<100 where [.connecting, .reasserting, .disconnecting, .disconnected].contains(session.status) {
                if session.status == .connected { break }
                try await Task.sleep(nanoseconds: 100_000_000)
            }
        }
        guard session.status == .connected else {
            if session.status == .invalid { self.manager = nil }
            throw HostFailure.offline
        }
        do {
            return try await sendProviderMessageWithTimeout(session, request: request)
        } catch {
            if session.status == .invalid || !manager.isEnabled {
                self.manager = nil
            }
            throw error
        }
    }

    fileprivate final class OnceGate: @unchecked Sendable {
        private let lock = NSLock()
        private var done = false
        func claim() -> Bool {
            lock.lock()
            defer { lock.unlock() }
            if done { return false }
            done = true
            return true
        }
    }

    private func sendProviderMessageWithTimeout(
        _ session: NETunnelProviderSession,
        request: Data,
        timeoutSeconds: TimeInterval = 25
    ) async throws -> Data {
        try await withCheckedThrowingContinuation { continuation in
            let gate = OnceGate()
            let finish: @Sendable (Result<Data, Error>) -> Void = { result in
                guard gate.claim() else { return }
                continuation.resume(with: result)
            }
            let timer = DispatchSource.makeTimerSource(queue: DispatchQueue.global(qos: .utility))
            timer.schedule(deadline: .now() + timeoutSeconds)
            timer.setEventHandler {
                timer.cancel()
                finish(.failure(HostFailure.offline))
            }
            timer.resume()
            do {
                try session.sendProviderMessage(request) { reply in
                    timer.cancel()
                    if let reply { finish(.success(reply)) }
                    else { finish(.failure(HostFailure.offline)) }
                }
            } catch {
                timer.cancel()
                finish(.failure(error))
            }
        }
    }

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
        let mode = invalidPackage == nil ? "--extension" : "--local"
        let process = AppLaunch.helper(executable, arguments: ["--spawn", mode])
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

@_cdecl("ph_host_configure_window")
@MainActor func hostConfigureWindow(_ ptr: UnsafeMutableRawPointer) {
    hostConfigureWindowMode(ptr, 0)
}

@MainActor
private final class Activation: NSObject, @preconcurrency OSSystemExtensionRequestDelegate {
    private var request: OSSystemExtensionRequest?
    private var continuation: CheckedContinuation<Void, Error>?
    private var activated: Bool?
    var needsActivation: Bool { activated == false }
    private(set) var blocker: HostFailure?
    private(set) var lastFailure: HostFailure?

    func markMissing() {
        if request == nil { activated = false }
    }

    func markEnabled() {
        activated = true
        blocker = nil
        lastFailure = nil
        request = nil
        complete(nil)
    }

    func activate() async throws {
        if activated == true { return }
        if blocker == .extensionRestart { throw HostFailure.extensionRestart }
        if blocker == .extensionPermission && request != nil { throw HostFailure.extensionPermission }
        lastFailure = nil
        try await withCheckedThrowingContinuation { continuation in
            let request = OSSystemExtensionRequest.activationRequest(forExtensionWithIdentifier: providerID, queue: .main)
            self.request = request
            self.continuation = continuation
            request.delegate = self
            OSSystemExtensionManager.shared.submitRequest(request)
        }
    }

    private func complete(_ failure: HostFailure?) {
        let continuation = self.continuation
        self.continuation = nil
        if let failure { continuation?.resume(throwing: failure) }
        else { continuation?.resume() }
    }

    func request(_ request: OSSystemExtensionRequest, actionForReplacingExtension existing: OSSystemExtensionProperties,
                 withExtension replacement: OSSystemExtensionProperties) -> OSSystemExtensionRequest.ReplacementAction { .replace }
    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        guard self.request === request else { return }
        // The OS request remains live while the window can show the approval instructions.
        blocker = .extensionPermission
        complete(blocker)
    }
    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {
        guard self.request === request else { return }
        self.request = nil
        activated = result == .completed
        blocker = result == .completed ? nil : .extensionRestart
        complete(blocker)
    }
    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) {
        guard self.request === request else { return }
        self.request = nil
        blocker = nil
        let failure: HostFailure
        switch (error as? OSSystemExtensionError)?.code {
        case .missingEntitlement, .codeSignatureInvalid, .validationFailed:
            failure = .extensionUnsigned
        case .unsupportedParentBundleLocation:
            failure = .extensionLocation
        case .authorizationRequired:
            failure = .extensionPermission
        default:
            failure = .extensionFailed
        }
        lastFailure = failure
        complete(failure)
    }
}

@MainActor
private final class PropertiesProbe: NSObject, @preconcurrency OSSystemExtensionRequestDelegate {
    // nil means unknown; an empty array confirms no installed extension.
    typealias Result = (properties: [OSSystemExtensionProperties]?, failure: HostFailure?)
    private let gate = AppleHost.OnceGate()
    private var continuation: CheckedContinuation<Result, Never>?

    static func read() async -> Result {
        await withCheckedContinuation { continuation in
            let probe = PropertiesProbe()
            probe.continuation = continuation
            let request = OSSystemExtensionRequest.propertiesRequest(forExtensionWithIdentifier: providerID, queue: .main)
            request.delegate = probe
            // The delegate is weak. Keep it alive through the bounded timeout.
            DispatchQueue.main.asyncAfter(deadline: .now() + 3) { probe.finish(nil) }
            OSSystemExtensionManager.shared.submitRequest(request)
        }
    }

    private func finish(_ properties: [OSSystemExtensionProperties]?, _ failure: HostFailure? = nil) {
        guard gate.claim() else { return }
        continuation?.resume(returning: (properties, failure))
        continuation = nil
    }

    func request(_ request: OSSystemExtensionRequest, foundProperties properties: [OSSystemExtensionProperties]) {
        finish(properties)
    }
    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) {
        switch (error as? OSSystemExtensionError)?.code {
        case .unsupportedParentBundleLocation: finish(nil, .extensionLocation)
        case .missingEntitlement, .codeSignatureInvalid, .validationFailed: finish(nil, .extensionUnsigned)
        case .extensionNotFound: finish([])
        default: finish(nil)
        }
    }
    func request(_ request: OSSystemExtensionRequest, actionForReplacingExtension existing: OSSystemExtensionProperties,
                 withExtension replacement: OSSystemExtensionProperties) -> OSSystemExtensionRequest.ReplacementAction { .cancel }
    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {}
    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {}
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

typealias Callback = @convention(c) (UInt, UnsafePointer<UInt8>?, Int) -> Void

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

@_cdecl("ph_host_call")
func hostCall(_ bytes: UnsafePointer<UInt8>?, _ count: Int, _ mode: Int32, _ context: UInt, _ callback: Callback) {
    let request = bytes.map { Data(bytes: $0, count: count) } ?? Data()
    Task { @MainActor in
        let reply: Data
        do {
            reply = try await AppleHost.shared.call(request, launch: mode == 1 || mode == 3, attaching: mode >= 2)
        } catch {
            let code = (error as? HostFailure)?.rawValue ?? HostFailure.offline.rawValue
            reply = Data("{\"error\":\"\(code)\"}".utf8)
        }
        reply.withUnsafeBytes { callback(context, $0.baseAddress?.assumingMemoryBound(to: UInt8.self), $0.count) }
    }
}

@_cdecl("ph_host_extension_status")
func hostExtensionStatus(_ context: UInt, _ callback: Callback) {
    Task { @MainActor in
        let status = await AppleHost.shared.extensionStatus()
        let reply = (try? JSONSerialization.data(withJSONObject: status)) ?? Data()
        reply.withUnsafeBytes { callback(context, $0.baseAddress?.assumingMemoryBound(to: UInt8.self), $0.count) }
    }
}

@_cdecl("ph_host_open_settings")
func hostOpenSettings(_ pane: Int32) -> Int32 {
    let open: () -> Int32 = {
        let panes = pane == 1
            ? ["com.apple.NetworkExtensionSettingsUI.NESettingsUIExtension", "com.apple.Network-Settings.extension"]
            : ["com.apple.LoginItems-Settings.extension"]
        let workspace = NSWorkspace.shared
        for id in panes {
            if let url = URL(string: "x-apple.systempreferences:\(id)"), workspace.open(url) { return 1 }
        }
        return workspace.open(URL(fileURLWithPath: "/System/Applications/System Settings.app")) ? 1 : 0
    }
    return Thread.isMainThread ? open() : DispatchQueue.main.sync(execute: open)
}

@_cdecl("ph_host_menu_bar_setting")
@MainActor func hostMenuBarSetting(_ value: Int32) -> Int32 {
    let preference = MenuBarPreference.local
    if value != -1 {
        guard (value == 0 || value == 1), preference.set(value == 1) else { return -1 }
        if value == 0 {
            if invalidPackage == nil {
                AppleHost.shared.closeTray()
            } else {
                DistributedNotificationCenter.default().postNotificationName(
                    MenuBarPreference.changed,
                    object: Bundle.main.bundleURL.standardizedFileURL.path,
                    userInfo: nil,
                    deliverImmediately: true
                )
            }
        } else {
            AppleHost.shared.openTray()
            DistributedNotificationCenter.default().postNotificationName(
                MenuBarPreference.changed,
                object: Bundle.main.bundleURL.standardizedFileURL.path,
                userInfo: nil,
                deliverImmediately: true
            )
        }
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
