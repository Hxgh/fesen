package io.fesen.bridge

import android.Manifest
import android.app.Activity
import android.app.StatusBarManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.drawable.Icon
import android.net.Uri
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.PowerManager
import android.os.ResultReceiver
import android.provider.Settings
import android.view.View
import android.view.WindowManager
import android.webkit.WebView
import androidx.activity.result.ActivityResult
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import app.tauri.PermissionState
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File

private const val LAN = "localNetwork"

@TauriPlugin(permissions = [Permission(alias = LAN, strings = [Manifest.permission.ACCESS_LOCAL_NETWORK])])
class FesenPlugin(private val activity: Activity) : Plugin(activity) {
    private val main = Handler(Looper.getMainLooper())
    private var service: Messenger? = null
    private var preview: SiteView? = null
    private var bound = false
    private var boundAutoCreate = false
    private var themeOverride = "system"
    private var serial = 0
    private val queued = ArrayList<Invoke>()
    private val awaiting = HashMap<Int, Invoke>()
    private val responses = Messenger(Handler(Looper.getMainLooper()) { message ->
        if (message.what == 2) {
            release()
            return@Handler true
        }
        val invoke = awaiting.remove(message.arg1)
        val result = message.data.getString("reply")
        if (invoke != null) {
            if (result == null) invoke.reject("not_connected")
            else try { invoke.resolve(JSObject(result)) } catch (_: Exception) { invoke.reject("internal") }
        }
        true
    })

    override fun load(webView: WebView) {
        activity.runOnUiThread {
            webView.overScrollMode = View.OVER_SCROLL_NEVER
            preview = SiteView(activity, webView)
            val root = activity.findViewById<View>(android.R.id.content)
            activity.window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
            ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
                val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
                val keyboard = insets.getInsets(WindowInsetsCompat.Type.ime()).bottom
                view.setPadding(safe.left, safe.top, safe.right, maxOf(safe.bottom, keyboard))
                WindowInsetsCompat.CONSUMED
            }
            onConfigurationChanged(activity.resources.configuration)
            ViewCompat.requestApplyInsets(root)
        }
    }

    private fun applySystemBars(config: Configuration = activity.resources.configuration) {
        val dark = when (themeOverride) {
            "dark" -> true
            "light" -> false
            else -> config.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES
        }
        val root = activity.findViewById<View>(android.R.id.content)
        root.setBackgroundColor(if (dark) 0xff000000.toInt() else 0xfffcfcfc.toInt())
        WindowCompat.getInsetsController(activity.window, activity.window.decorView).apply {
            isAppearanceLightStatusBars = !dark
            isAppearanceLightNavigationBars = !dark
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        applySystemBars(newConfig)
    }

    @Command
    fun setTheme(invoke: Invoke) {
        main.post {
            val mode = invoke.getArgs().optString("mode", "system")
            themeOverride = if (mode == "dark" || mode == "light") mode else "system"
            applySystemBars()
            invoke.resolve(JSObject())
        }
    }

    @Command
    fun moveToBack(invoke: Invoke) {
        main.post {
            activity.moveTaskToBack(true)
            invoke.resolve(JSObject())
        }
    }

    @Command
    fun siteView(invoke: Invoke) { main.post { preview?.command(invoke) ?: invoke.reject("browser_failed") } }

    private fun isTrustedUpdate(file: File): Boolean {
        val pm = activity.packageManager
        val flags = PackageManager.PackageInfoFlags.of(PackageManager.GET_SIGNING_CERTIFICATES.toLong())
        val installed = pm.getPackageInfo(activity.packageName, flags)
        val candidate = pm.getPackageArchiveInfo(file.path, flags) ?: return false
        if (candidate.packageName != installed.packageName ||
            candidate.longVersionCode <= installed.longVersionCode) return false
        val trusted = installed.signingInfo?.apkContentsSigners?.toSet().orEmpty()
        return trusted.isNotEmpty() && candidate.signingInfo?.apkContentsSigners?.toSet() == trusted
    }

    @Command
    fun installApk(invoke: Invoke) {
        main.post {
            val rawPath = invoke.getArgs().optString("path")
            if (rawPath.isBlank()) {
                invoke.reject("invalid")
                return@post
            }
            val file = runCatching { File(rawPath).canonicalFile }.getOrNull()
            val updatesRoot = runCatching { File(activity.cacheDir, "updates").canonicalFile }.getOrNull()
            if (file == null || updatesRoot == null || !file.path.startsWith(updatesRoot.path + File.separator) || !file.isFile) {
                invoke.reject("invalid")
                return@post
            }
            if (!runCatching { isTrustedUpdate(file) }.getOrDefault(false)) {
                invoke.reject("update_verify_failed")
                return@post
            }
            if (!activity.packageManager.canRequestPackageInstalls()) {
                val settingsIntent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:${activity.packageName}")
                ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                runCatching { activity.startActivity(settingsIntent) }
                invoke.reject("install_permission")
                return@post
            }
            runCatching {
                val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", file)
                val installIntent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }
                activity.startActivity(installIntent)
                invoke.resolve(JSObject().put("status", "launched"))
            }.onFailure {
                invoke.reject("update_failed")
            }
        }
    }

    private fun batteryStatus(): String {
        val power = activity.getSystemService(PowerManager::class.java) ?: return "unknown"
        return if (power.isIgnoringBatteryOptimizations(activity.packageName)) "unrestricted" else "restricted"
    }

    @Command
    fun batteryOptimization(invoke: Invoke) {
        main.post {
            runCatching {
                val status = batteryStatus()
                if (!invoke.getArgs().optBoolean("request") || status == "unrestricted") {
                    invoke.resolve(JSObject().put("status", status))
                    return@post
                }
                val prefs = activity.getSharedPreferences("ui_preferences", Activity.MODE_PRIVATE)
                val openedDirect = if (!prefs.getBoolean("battery_opt_manual_prompted", false)) {
                    runCatching {
                        activity.startActivity(Intent(
                            Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                            Uri.parse("package:${activity.packageName}")
                        ))
                    }.onSuccess {
                        prefs.edit().putBoolean("battery_opt_manual_prompted", true).apply()
                    }.isSuccess
                } else {
                    false
                }
                if (!openedDirect) {
                    val openedDetails = runCatching {
                        activity.startActivity(Intent(
                            Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                            Uri.parse("package:${activity.packageName}")
                        ))
                    }.isSuccess
                    if (!openedDetails) {
                        activity.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
                    }
                }
                invoke.resolve(JSObject().put("status", batteryStatus()))
            }.onFailure { invoke.reject("internal") }
        }
    }

    @Command
    fun localNetwork(invoke: Invoke) {
        main.post {
            if (Build.VERSION.SDK_INT < 37 || activity.applicationInfo.targetSdkVersion < 37) {
                invoke.resolve(JSObject().put("status", "unneeded"))
                return@post
            }
            // Only an explicit action in the foreground may open system UI.
            runCatching {
                val status = getPermissionState(LAN)
                if (!invoke.getArgs().optBoolean("request") || status == PermissionState.GRANTED) {
                    localNetworkResult(invoke)
                } else if (status == PermissionState.DENIED) {
                    activity.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:${activity.packageName}")))
                    localNetworkResult(invoke)
                } else {
                    requestPermissionForAlias(LAN, invoke, "localNetworkResult")
                }
            }.onFailure { invoke.reject("internal") }
        }
    }

    @PermissionCallback
    private fun localNetworkResult(invoke: Invoke) {
        val status = getPermissionState(LAN) ?: return invoke.reject("internal")
        invoke.resolve(JSObject().put("status", status.toString()))
    }

    @Command
    fun addTile(invoke: Invoke) {
        main.post {
            val sbm = activity.getSystemService(StatusBarManager::class.java)
            if (sbm == null) {
                invoke.reject("internal")
                return@post
            }
            val component = ComponentName(activity, FesenTile::class.java)
            val label = activity.getString(R.string.fesen_tile_label)
            val icon = Icon.createWithResource(activity, R.drawable.fesen_tile)
            runCatching {
                sbm.requestAddTileService(component, label, icon, activity.mainExecutor) { result ->
                    val status = when (result) {
                        StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ADDED -> "added"
                        StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ALREADY_ADDED -> "already_added"
                        else -> "dismissed"
                    }
                    invoke.resolve(JSObject().put("status", status))
                }
            }.onFailure { invoke.reject("internal") }
        }
    }

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = Messenger(binder)
            queued.toList().also { queued.clear() }.forEach(::send)
        }
        override fun onServiceDisconnected(name: ComponentName) = release()
        override fun onBindingDied(name: ComponentName) = release()
        override fun onNullBinding(name: ComponentName) = release()
    }

    private fun release() {
        service = null
        if (bound) {
            bound = false
            boundAutoCreate = false
            runCatching { activity.unbindService(connection) }
        }
        queued.forEach { it.reject("not_connected") }
        queued.clear()
        awaiting.values.forEach { it.reject("not_connected") }
        awaiting.clear()
    }

    private fun send(invoke: Invoke) {
        val target = service ?: return invoke.reject("not_connected")
        val id = ++serial
        val request = Message.obtain(null, 1, id, 0)
        request.replyTo = responses
        request.data = Bundle().apply { putString("request", invoke.getArgs().getJSONObject("request").toString()) }
        awaiting[id] = invoke
        try { target.send(request) } catch (_: Exception) { release(); return }
        main.postDelayed({ awaiting.remove(id)?.reject("not_connected") }, 28_000)
    }

    private fun arm(invoke: Invoke, delegated: Boolean = false) {
        // Dispatch login/start only once the explicitly requested foreground service is ready.
        val ready = object : ResultReceiver(main) {
            override fun onReceiveResult(resultCode: Int, resultData: Bundle?) {
                if (resultCode == Activity.RESULT_OK) connect(invoke, true) else invoke.reject("vpn_permission")
            }
        }
        val started = runCatching {
            activity.startForegroundService(Intent(activity, FesenVpn::class.java)
                .setAction(FesenVpn.ARM)
                .putExtra(FesenVpn.EXTRA_DELEGATED, delegated)
                .putExtra("ready", ready))
        }
        if (started.isFailure) {
            invoke.reject("vpn_permission")
            return
        }
        requestBatteryExemptionOnce()
    }

    private fun requestBatteryExemptionOnce() {
        runCatching {
            val power = activity.getSystemService(PowerManager::class.java) ?: return@runCatching
            if (power.isIgnoringBatteryOptimizations(activity.packageName)) return@runCatching
            // Keep UI prefs separate from :core's core_diagnostics to avoid cross-process overwrites.
            val prefs = activity.getSharedPreferences("ui_preferences", Activity.MODE_PRIVATE)
            if (prefs.getBoolean("battery_opt_prompted", false)) return@runCatching
            runCatching {
                activity.startActivity(Intent(
                    Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                    Uri.parse("package:${activity.packageName}")
                ))
            }.onSuccess {
                prefs.edit().putBoolean("battery_opt_prompted", true).apply()
            }
        }
    }

    private fun connect(invoke: Invoke, create: Boolean) {
        if (service != null) return send(invoke)
        queued.add(invoke)
        val intent = Intent(activity, FesenVpn::class.java).setAction(FesenVpn.IPC)
        try {
            if (!bound || (create && !boundAutoCreate)) {
                if (bound) runCatching { activity.unbindService(connection) }
                boundAutoCreate = create
                bound = activity.bindService(intent, connection, if (create) Context.BIND_AUTO_CREATE else 0)
                if (!bound) boundAutoCreate = false
            }
            if (!bound) release()
        } catch (_: Exception) { release() }
        main.postDelayed({
            if (service == null && queued.remove(invoke)) {
                invoke.reject("not_connected")
                if (queued.isEmpty()) release()
            }
        }, if (create) 8_000 else 1_200)
    }

    @Command
    fun request(invoke: Invoke) {
        main.post {
            val args = invoke.getArgs()
            val op = args.optJSONObject("request")?.optString("op")
            if (op != "start" && op != "login") {
                connect(invoke, args.optBoolean("launch"))
                return@post
            }
            // Probe sibling Eco-VPN host off the main thread; if active, delegate
            // directly without invoking VpnService.prepare() or revoking the host VPN.
            Thread {
                val hostActive = EcoVpnHostClient.queryHostStatus(activity) != EcoVpnProtocol.STATUS_INACTIVE
                main.post {
                    if (hostActive) {
                        arm(invoke, delegated = true)
                    } else {
                        val permission = VpnService.prepare(activity)
                        if (permission == null) arm(invoke, delegated = false)
                        else startActivityForResult(invoke, permission, "vpnResult")
                    }
                }
            }.start()
        }
    }

    @ActivityCallback
    private fun vpnResult(invoke: Invoke, result: ActivityResult) {
        if (result.resultCode == Activity.RESULT_OK) arm(invoke, delegated = false) else invoke.reject("vpn_permission")
    }

    @Suppress("DEPRECATION", "OVERRIDE_DEPRECATION")
    override fun onDestroy() { preview?.close(); preview = null; release() }
}
