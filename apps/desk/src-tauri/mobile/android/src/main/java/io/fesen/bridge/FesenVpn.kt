package io.fesen.bridge

import android.Manifest
import android.app.Activity
import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.DnsResolver
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.os.ResultReceiver
import android.widget.Toast
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit

class FesenVpn : VpnService() {
    companion object {
        const val IPC = "io.fesen.bridge.IPC"
        internal const val START = "io.fesen.bridge.START"
        internal const val ARM = "io.fesen.bridge.ARM"
        internal const val EXTRA_DELEGATED = "delegated"
        private const val STOP = "io.fesen.bridge.STOP"
        private const val KEEP_ALIVE = "keep_alive"
        private const val WAKE_LOCK_TAG = "Fesen:FesenVpn"
        private const val START_LOCK_TIMEOUT_MS = 20_000L
        internal var current: FesenVpn? = null
            private set
        init { System.loadLibrary("fesen_lib") }
    }

    private external fun nativeStart(path: String): Long
    private external fun nativeRequest(engine: Long, request: String): String
    private external fun nativeRunning(engine: Long): Boolean
    private external fun nativeNetworkChanged(engine: Long)
    private external fun nativeSetDelegated(engine: Long, delegated: Boolean)
    private external fun nativeRefreshEcoLease(engine: Long)
    private external fun nativeHalt(engine: Long)
    private external fun nativeDrop(engine: Long)

    private val display = Handler(Looper.getMainLooper())
    private val power by lazy { getSystemService(PowerManager::class.java) }
    // Network handles may be reused after a reboot, even on another LAN.
    private val bootScope by lazy {
        runCatching {
            android.provider.Settings.Global.getInt(contentResolver, android.provider.Settings.Global.BOOT_COUNT)
        }.getOrNull()?.takeIf { it >= 0 }?.toString() ?: java.util.UUID.randomUUID().toString()
    }
    private lateinit var worker: HandlerThread
    private lateinit var ipc: Messenger
    private lateinit var background: Handler
    private val engineLock = Any()
    private val coreLifecycleLock = Any()
    private val ipcPool = java.util.concurrent.ThreadPoolExecutor(
        1, 4, 30L, TimeUnit.SECONDS,
        java.util.concurrent.LinkedBlockingQueue()
    ).apply { allowCoreThreadTimeOut(true) }
    @Volatile private var engine = 0L
    @Volatile private var stopping = false
    @Volatile private var revoked = false
    @Volatile private var delegated = false
    @Volatile private var handoverPending = false
    @Volatile private var ecoLeaseActive = false
    private var starting = false
    private var running = false
    @Volatile private var tunnel = false
    private val lockGuard = Any()
    private val activeStarts = java.util.concurrent.atomic.AtomicInteger(0)
    private var foreground = false
    private var foregroundDelegated: Boolean? = null
    private var wakeLock: PowerManager.WakeLock? = null
    internal val engaged: Boolean get() = !stopping && (tunnel || (delegated && ecoLeaseActive))
    internal val pending: Boolean get() = starting || running
    internal val shuttingDown: Boolean get() = stopping
    private val callbacks = java.util.concurrent.ConcurrentHashMap<IBinder, Messenger>()
    private val networks by lazy { getSystemService(ConnectivityManager::class.java) }
    private val ecoClient by lazy {
        EcoVpnHostClient(
            context = this,
            onStopping = { onHostStopping() },
            onRevoked = { onHostRevoked() },
            onActive = { onHostActive() },
        )
    }
    @Volatile private var physical: Network? = null
    @Volatile private var cachedUnderlying: List<Pair<Network, LinkProperties>>? = null
    private var declaredUnderlying: Network? = null
    private var lastPhysicalHandle: Long? = null
    private var lastLinkFingerprint: String? = null
    private var lastCapsFingerprint: String? = null

    private val networkChangedTask = Runnable {
        background.post { notifyNetworkChanged() }
    }

    private val handoverWatchdog = Runnable {
        if (handoverPending) onHandoverAbort()
    }

    private fun linkFingerprint(lp: LinkProperties): String {
        val addrs = lp.linkAddresses.map { it.toString() }.sorted().joinToString(",")
        val routes = lp.routes.map { "${it.destination}->${it.gateway?.hostAddress}" }.sorted().joinToString(",")
        val dns = lp.dnsServers.mapNotNull { it.hostAddress }.sorted().joinToString(",")
        return "${lp.interfaceName}|$addrs|$routes|$dns|${lp.isPrivateDnsActive}|${lp.privateDnsServerName}"
    }

    private fun capsFingerprint(caps: NetworkCapabilities): String {
        val transports = intArrayOf(
            NetworkCapabilities.TRANSPORT_WIFI,
            NetworkCapabilities.TRANSPORT_CELLULAR,
            NetworkCapabilities.TRANSPORT_ETHERNET,
            NetworkCapabilities.TRANSPORT_BLUETOOTH,
        ).filter { caps.hasTransport(it) }.joinToString(",")
        val inet = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
        val valid = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
        return "$transports|$inet|$valid"
    }

    private fun scheduleNetworkChanged() {
        display.removeCallbacks(networkChangedTask)
        display.postDelayed(networkChangedTask, 300L)
    }

    private val physicalChanges = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(net: Network) {
            physical = net
            if (lastPhysicalHandle != net.networkHandle) {
                lastPhysicalHandle = net.networkHandle
                lastLinkFingerprint = null
                lastCapsFingerprint = null
                cachedUnderlying = null
                scheduleNetworkChanged()
            }
        }
        override fun onLost(net: Network) {
            if (physical == net) {
                physical = null
                lastPhysicalHandle = null
                lastLinkFingerprint = null
                lastCapsFingerprint = null
                cachedUnderlying = null
                scheduleNetworkChanged()
            }
        }
        override fun onLinkPropertiesChanged(net: Network, linkProperties: LinkProperties) {
            if (physical != null && physical != net) return
            val fp = linkFingerprint(linkProperties)
            if (fp != lastLinkFingerprint) {
                lastLinkFingerprint = fp
                cachedUnderlying = null
                scheduleNetworkChanged()
            }
        }
        override fun onCapabilitiesChanged(net: Network, capabilities: NetworkCapabilities) {
            if (physical != null && physical != net) return
            // Ignore RSSI / link-speed / meter jitter that otherwise wakes the CPU on 5G.
            val fp = capsFingerprint(capabilities)
            if (fp != lastCapsFingerprint) {
                lastCapsFingerprint = fp
                cachedUnderlying = null
                scheduleNetworkChanged()
            }
        }
    }

    private fun notifyNetworkChanged() {
        val currentEngine = engine
        // Core owns the Direct/session lifecycle. The callback only reports
        // the device's physical underlay change and does not inspect group traffic.
        if (!stopping && currentEngine != 0L) nativeNetworkChanged(currentEngine)
    }

    override fun onCreate() {
        super.onCreate()
        current = this
        EcoVpnParticipantBridge.activeVpn = this
        worker = HandlerThread("fesen-ipc").also { it.start() }
        background = Handler(worker.looper)
        networks.registerBestMatchingNetworkCallback(
            NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).build(), physicalChanges, display)
        ipc = Messenger(Handler(worker.looper) { request ->
            val body = request.data.getString("request")
            if (body == null) return@Handler true
            val replyTo = request.replyTo
            val reqId = request.arg1
            replyTo?.let { callbacks[it.binder] = it }
            runCatching {
                ipcPool.execute {
                    val reply = execute(body)
                    runCatching {
                        replyTo?.send(Message.obtain(null, 1, reqId, 0).apply {
                            data = Bundle().apply { putString("reply", reply) }
                        })
                    }
                }
            }
            true
        })
    }

    private fun execute(body: String): String {
        val op = runCatching { JSONObject(body).optString("op") }.getOrNull()
        val isStart = op == "login" || op == "start"
        if (isStart) {
            activeStarts.incrementAndGet()
            markKeepAlive()
            display.post { if (!stopping && activeStarts.get() > 0) acquireStartLock() }
        }
        val reply = try {
            val currentEngine = synchronized(coreLifecycleLock) {
                synchronized(engineLock) {
                    if (!stopping && engine == 0L) {
                        engine = nativeStart(filesDir.resolve("core").absolutePath)
                        if (engine != 0L && delegated) nativeSetDelegated(engine, true)
                        if (stopping && engine != 0L) nativeHalt(engine)
                    }
                    engine
                }
            }
            if (stopping || currentEngine == 0L) """{"error":"not_connected"}""" else nativeRequest(currentEngine, body)
        } finally {
            if (isStart) activeStarts.decrementAndGet()
        }
        updateRunning(isStart)
        return reply
    }

    private fun updateRunning(startFinished: Boolean = false) {
        val currentEngine = engine
        val active = !stopping && currentEngine != 0L && nativeRunning(currentEngine)
        display.post {
            if (stopping) return@post
            if (startFinished && activeStarts.get() == 0) releaseWakeLock()
            if (!startFinished && running == active && (!foreground || starting || active)) return@post
            if (startFinished) starting = false
            running = active
            if (foreground && !starting && !active) standDown()
            FesenTile.refresh()
        }
    }

    private fun keepAlive(enabled: Boolean) {
        synchronized(coreLifecycleLock) {
            getSharedPreferences("core_diagnostics", MODE_PRIVATE).edit()
                .putBoolean(KEEP_ALIVE, enabled)
                .commit()
        }
    }

    private fun markKeepAlive() {
        synchronized(coreLifecycleLock) {
            if (stopping) return
            getSharedPreferences("core_diagnostics", MODE_PRIVATE).edit()
                .putBoolean(KEEP_ALIVE, true)
                .commit()
        }
    }

    private fun shouldKeepAlive() = getSharedPreferences("core_diagnostics", MODE_PRIVATE)
        .getBoolean(KEEP_ALIVE, false)

    private fun acquireStartLock() {
        synchronized(lockGuard) {
            if (stopping) return
            val lock = wakeLock ?: power?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, WAKE_LOCK_TAG)?.apply {
                setReferenceCounted(false)
            } ?: return
            runCatching { lock.acquire(START_LOCK_TIMEOUT_MS) }
                .onSuccess { wakeLock = lock }
                .onFailure { if (!lock.isHeld) wakeLock = null }
        }
    }

    private fun releaseWakeLock() {
        synchronized(lockGuard) {
            val wake = wakeLock
            wakeLock = null
            if (wake != null) runCatching { if (wake.isHeld) wake.release() }
        }
    }

    private fun isWakeLockHeld(): Boolean = synchronized(lockGuard) { wakeLock?.isHeld == true }

    private fun enterForeground() {
        val isDelegated = delegated
        if (foreground && foregroundDelegated == isDelegated) return
        val note = notification()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val type = if (isDelegated) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
            } else {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED
            }
            startForeground(27, note, type)
        } else {
            startForeground(27, note)
        }
        foreground = true
        foregroundDelegated = isDelegated
    }

    internal fun refreshAccess() { background.post { updateRunning() } }

    override fun onBind(intent: Intent): IBinder? = if (intent.action == IPC) ipc.binder else super.onBind(intent)

    @Suppress("DEPRECATION")
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP) { halt(); return START_NOT_STICKY }
        val ready = intent?.getParcelableExtra<ResultReceiver>("ready")
        val resume = intent == null && shouldKeepAlive()
        val wantDelegated = intent?.getBooleanExtra(EXTRA_DELEGATED, false) == true
        val hasVpnPermission = prepare(this) == null
        if (!resume && intent?.action !in listOf(ARM, START)) {
            keepAlive(false)
            ready?.send(Activity.RESULT_CANCELED, null); stopSelf(startId); return START_NOT_STICKY
        }
        if (!wantDelegated && !hasVpnPermission && !resume) {
            keepAlive(false)
            ready?.send(Activity.RESULT_CANCELED, null); stopSelf(startId); return START_NOT_STICKY
        }
        revoked = false
        if (stopping) {
            stopping = false
            tunnel = false
            ecoLeaseActive = false
            running = false
        }
        val wasBusy = starting || running
        starting = true
        if (wantDelegated) {
            delegated = true
        } else if (resume && !hasVpnPermission) {
            delegated = true
        } else if (!wasBusy) {
            delegated = false
        }
        if (intent?.action == START) markKeepAlive()
        enterForeground()
        acquireStartLock()
        if (resume) {
            // START_STICKY restarts the service with a null Intent after an OEM
            // process kill. Recreate the native engine and resume the saved
            // session without requiring the Activity or Quick Settings tile.
            FesenTile.refresh()
            background.post {
                val hostActive = EcoVpnHostClient.queryHostStatus(this) != EcoVpnProtocol.STATUS_INACTIVE
                if (hostActive) {
                    delegated = true
                    display.post { if (!stopping) enterForeground() }
                } else if (!hasVpnPermission) {
                    display.post { starting = false; halt() }
                    return@post
                } else if (delegated) {
                    delegated = false
                    display.post { if (!stopping) enterForeground() }
                }
                execute("""{"op":"start"}""")
                display.post {
                    starting = false
                    if (!stopping && !running) halt()
                    FesenTile.refresh()
                }
            }
        } else if (intent?.action == ARM) {
            if (delegated) {
                val e = engine
                if (e != 0L) nativeSetDelegated(e, true)
            }
            ready?.send(Activity.RESULT_OK, null)
            // If the requesting Activity disappears before sending its IPC, don't strand a notification.
            display.postDelayed({ if (starting && !running && !stopping) { starting = false; standDown() } }, 30_000)
        } else if (!wasBusy) {
            FesenTile.refresh()
            background.post {
                if (delegated && EcoVpnHostClient.queryHostStatus(this) == EcoVpnProtocol.STATUS_INACTIVE) {
                    if (prepare(this) == null) {
                        delegated = false
                        display.post { if (!stopping) enterForeground() }
                    } else {
                        display.post { starting = false; halt() }
                        return@post
                    }
                }
                execute("""{"op":"start"}""")
                display.post {
                    starting = false
                    if (!stopping && !running) {
                        Toast.makeText(this, R.string.fesen_connect_failed, Toast.LENGTH_SHORT).show()
                        halt()
                    }
                    FesenTile.refresh()
                }
            }
        } else {
            starting = false
            if (activeStarts.get() == 0) releaseWakeLock()
        }
        return START_STICKY
    }

    private fun standDown() {
        foreground = false
        foregroundDelegated = null
        keepAlive(false)
        releaseWakeLock()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun notification(): Notification {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel("fesen", "VPN", NotificationManager.IMPORTANCE_LOW).apply {
            setSound(null, null)
            enableVibration(false)
            setShowBadge(false)
        })
        val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        val stop = PendingIntent.getService(this, 1, Intent(this, FesenVpn::class.java).setAction(STOP), flags)
        val open = packageManager.getLaunchIntentForPackage(packageName)?.let { PendingIntent.getActivity(this, 0, it, flags) }
        return Notification.Builder(this, "fesen").setSmallIcon(R.drawable.fesen_tile)
            .setContentTitle("${getString(R.string.fesen_tile_label)} VPN").setContentIntent(open).setOnlyAlertOnce(true).setOngoing(true)
            .setShowWhen(false).setCategory(Notification.CATEGORY_SERVICE)
            .setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
            .addAction(Notification.Action.Builder(null, getString(R.string.fesen_disconnect), stop).build()).build()
    }

    override fun onRevoke() {
        if (handoverPending || delegated) return
        tunnel = false
        revoked = true
        background.postDelayed({
            if (stopping || delegated || !revoked) return@postDelayed
            if (EcoVpnHostClient.queryHostStatus(this) != EcoVpnProtocol.STATUS_INACTIVE) {
                // Trusted sibling VPN host took the slot (e.g. first-time consent dialog);
                // seamlessly transition into delegated mode without dropping the session.
                revoked = false
                delegated = true
                handoverPending = false
                display.post { if (!stopping) enterForeground() }
                val e = engine
                if (e != 0L) {
                    nativeSetDelegated(e, true)
                    ecoClient.ensureConnected()
                    nativeRefreshEcoLease(e)
                }
                display.post { FesenTile.refresh() }
            } else {
                display.post { if (revoked) halt() }
            }
        }, 400L)
    }

    internal fun prepareHandover(): Boolean {
        if (stopping || (!engaged && !pending)) return false
        handoverPending = true
        delegated = true
        tunnel = false
        ecoLeaseActive = false
        display.removeCallbacks(handoverWatchdog)
        display.postDelayed(handoverWatchdog, 15_000L)
        display.post { if (!stopping) enterForeground() }
        val e = engine
        if (e != 0L) nativeSetDelegated(e, true)
        return true
    }

    internal fun onHandoverReady() {
        display.removeCallbacks(handoverWatchdog)
        handoverPending = false
        if (stopping || !delegated) return
        background.post {
            if (stopping || !delegated) return@post
            ecoClient.ensureConnected()
            val e = engine
            if (e != 0L) nativeRefreshEcoLease(e)
        }
    }

    internal fun onHandoverAbort() {
        display.removeCallbacks(handoverWatchdog)
        if (!handoverPending) return
        handoverPending = false
        background.post { promoteToStandalone() }
    }

    private fun onHostStopping() {
        if (stopping || !delegated) return
        ecoLeaseActive = false
        ecoClient.disconnect()
        display.post { FesenTile.refresh() }
        background.postDelayed({
            if (stopping || !delegated) return@postDelayed
            if (EcoVpnHostClient.queryHostStatus(this) != EcoVpnProtocol.STATUS_INACTIVE) {
                ecoClient.ensureConnected()
                val e = engine
                if (e != 0L) nativeRefreshEcoLease(e)
            } else {
                promoteToStandalone()
            }
        }, 300L)
    }

    private fun onHostRevoked() {
        if (stopping || !delegated) return
        ecoLeaseActive = false
        ecoClient.disconnect()
        display.post { halt() }
    }

    private fun onHostActive() {
        if (stopping || !delegated || handoverPending) return
        background.post {
            if (stopping || !delegated || handoverPending) return@post
            val e = engine
            if (e != 0L) nativeRefreshEcoLease(e)
        }
    }

    private fun promoteToStandalone() {
        if (stopping) return
        if (prepare(this) == null) {
            delegated = false
            handoverPending = false
            ecoLeaseActive = false
            ecoClient.disconnect()
            display.post { if (!stopping) enterForeground() }
            val e = engine
            if (e != 0L) nativeSetDelegated(e, false)
            display.post { FesenTile.refresh() }
        } else {
            display.post { halt() }
        }
    }

    private fun stopEngine(clearKeepAlive: Boolean) {
        if (stopping) {
            if (clearKeepAlive) keepAlive(false)
            return
        }
        stopping = true
        starting = false
        running = false
        tunnel = false
        ecoLeaseActive = false
        handoverPending = false
        display.removeCallbacks(handoverWatchdog)
        display.removeCallbacks(networkChangedTask)
        if (clearKeepAlive) keepAlive(false)
        releaseWakeLock()
        FesenTile.refresh()
        if (delegated) {
            delegated = false
            background.post {
                ecoClient.unregisterLease()
                ecoClient.disconnect()
            }
        }
        val toDrop = synchronized(engineLock) {
            val e = engine
            engine = 0L
            e
        }
        if (toDrop != 0L) {
            nativeHalt(toDrop)
            background.post { synchronized(coreLifecycleLock) { nativeDrop(toDrop) } }
        }
        callbacks.values.forEach { runCatching { it.send(Message.obtain(null, 2)) } }
        callbacks.clear()
    }

    internal fun halt() {
        stopEngine(clearKeepAlive = true)
        standDown()
    }

    override fun onDestroy() {
        // OS-initiated teardown must preserve keep_alive so START_STICKY can
        // recreate and resume the VPN without requiring user intervention.
        stopEngine(clearKeepAlive = false)
        releaseWakeLock()
        networks.unregisterNetworkCallback(physicalChanges)
        cachedUnderlying = null
        if (EcoVpnParticipantBridge.activeVpn === this) EcoVpnParticipantBridge.activeVpn = null
        if (current === this) current = null
        FesenTile.refresh(this)
        ipcPool.shutdown()
        background.post {
            runCatching { ipcPool.awaitTermination(2, java.util.concurrent.TimeUnit.SECONDS) }
            worker.quitSafely()
        }
        super.onDestroy()
    }

    @Suppress("unused")
    fun coreExpired() { display.post { halt() } }

    // Called once per engine startup, off the IPC thread. Never return an OEM's free-form description.
    @Suppress("unused")
    fun previousCoreExit(): String = runCatching {
        val exits = getSystemService(ActivityManager::class.java)
            ?.getHistoricalProcessExitReasons(packageName, 0, 16) ?: return ""
        val now = System.currentTimeMillis()
        for (exit in exits) {
            val age = now - exit.timestamp
            if (exit.processName != "$packageName:core" || age !in 0L..TimeUnit.DAYS.toMillis(7)) continue
            val reason = listOf("LockScreenClean", "SwipeUpClean", "umms_pressure", "umms_selfcheck")
                .firstOrNull { exit.description.orEmpty().contains(it, ignoreCase = true) }
                ?: when (exit.reason) {
                    ApplicationExitInfo.REASON_CRASH -> "crash"
                    ApplicationExitInfo.REASON_CRASH_NATIVE -> "native_crash"
                    ApplicationExitInfo.REASON_ANR -> "anr"
                    ApplicationExitInfo.REASON_LOW_MEMORY -> "low_memory"
                    ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE -> "excessive_resource_usage"
                    ApplicationExitInfo.REASON_FREEZER -> "freezer"
                    ApplicationExitInfo.REASON_INITIALIZATION_FAILURE -> "initialization_failure"
                    else -> continue
                }
            val prefs = getSharedPreferences("core_diagnostics", MODE_PRIVATE)
            if (exit.timestamp <= prefs.getLong("last_exit", 0L)) return ""
            prefs.edit().putLong("last_exit", exit.timestamp).apply()
            return "previous_exit reason=$reason age=${age / 1000}s"
        }
        ""
    }.getOrDefault("")

    @Suppress("DEPRECATION")
    private fun underlying(): List<Pair<Network, LinkProperties>> {
        val active = networks.activeNetwork
        val best = physical
        val internet = mutableSetOf<Network>()
        val validated = mutableSetOf<Network>()
        val ipv4 = mutableSetOf<Network>()
        val candidates = networks.allNetworks.mapNotNull { net ->
            val capabilities = networks.getNetworkCapabilities(net) ?: return@mapNotNull null
            if (!capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)) return@mapNotNull null
            val online = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            if (!online && !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
                !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) return@mapNotNull null
            val props = networks.getLinkProperties(net) ?: return@mapNotNull null
            if (props.linkAddresses.isEmpty()) return@mapNotNull null
            if (props.linkAddresses.any { it.address is Inet4Address }) ipv4 += net
            if (online) {
                internet += net
                if (capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) validated += net
            }
            net to props
        }
        // Core requires an IPv4 underlay for control and Network::known().
        // Prefer validated IPv4 networks so an unvalidated or IPv6-only Wi-Fi
        // never preempts a healthy cellular path or stalls reconnects.
        val primary = best?.takeIf { it in validated && it in ipv4 }
            ?: active?.takeIf { it in validated && it in ipv4 }
            ?: validated.filter { it in ipv4 }.minByOrNull { it.networkHandle }
            ?: best?.takeIf { it in internet && it in ipv4 }
            ?: active?.takeIf { it in internet && it in ipv4 }
            ?: internet.filter { it in ipv4 }.minByOrNull { it.networkHandle }
            ?: return emptyList()
        return candidates.filter { (net, _) ->
            net == primary || net in ipv4
        }.sortedWith(compareBy<Pair<Network, LinkProperties>> { it.first != primary }.thenBy { it.first.networkHandle })
    }

    @Synchronized
    private fun updateUnderlying(network: Network?) {
        if (!tunnel || stopping || revoked || network == declaredUnderlying) return
        // null follows Android's default. An empty array declares the VPN offline.
        if (runCatching { setUnderlyingNetworks(network?.let { arrayOf(it) }) }.getOrDefault(false)) {
            declaredUnderlying = network
        } else if (network != null && runCatching { setUnderlyingNetworks(null) }.getOrDefault(false)) {
            declaredUnderlying = null
        }
    }

    private fun currentNetwork() = (cachedUnderlying ?: underlying()).firstOrNull()?.first

    @Suppress("unused")
    fun networkSummary(): String = runCatching {
        val capabilities = currentNetwork()?.let { networks.getNetworkCapabilities(it) }
        val path = when {
            capabilities == null -> "none"
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cell"
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
            else -> "other"
        }
        val unrestricted = power?.isIgnoringBatteryOptimizations(packageName) == true
        val bg = if (unrestricted) "ok" else "restricted"
        val wl = if (isWakeLockHeld()) "on" else "off"
        if (Build.VERSION.SDK_INT < 37 || applicationInfo.targetSdkVersion < 37) {
            return "path=$path bg=$bg wl=$wl"
        }
        val granted = checkSelfPermission(Manifest.permission.ACCESS_LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED
        "path=$path bg=$bg wl=$wl lan=${if (granted) "granted" else "denied"}"
    }.getOrDefault("")

    @Suppress("unused")
    fun resolveIpv4(host: String): String = runCatching {
        val network = currentNetwork() ?: return "err:no_network"
        val result = CompletableFuture<Pair<List<InetAddress>, Int>>()
        val cancel = CancellationSignal()
        val answer = try {
            DnsResolver.getInstance().query(network, host, DnsResolver.TYPE_A, DnsResolver.FLAG_EMPTY, { it.run() }, cancel,
                object : DnsResolver.Callback<List<InetAddress>> {
                    override fun onAnswer(answer: List<InetAddress>, rcode: Int) { result.complete(answer to rcode) }
                    override fun onError(error: DnsResolver.DnsException) { result.completeExceptionally(error) }
                })
            val (records, rcode) = result.get(3, TimeUnit.SECONDS)
            if (rcode != 0) "err:rcode:$rcode"
            else records.filterIsInstance<Inet4Address>().mapNotNull { it.hostAddress }.joinToString(",")
        } catch (_: java.util.concurrent.TimeoutException) {
            "err:timeout"
        } catch (e: java.util.concurrent.ExecutionException) {
            val cause = e.cause
            if (cause is DnsResolver.DnsException) "err:resolver_error:${cause.code}" else "err:resolver_error"
        } catch (_: Exception) {
            "err:resolver_error"
        } finally {
            if (!result.isDone) cancel.cancel()
        }
        if (currentNetwork() != network) "err:network_changed" else answer
    }.getOrDefault("err:resolver_error")

    @Suppress("unused")
    fun resolveDns(query: ByteArray): ByteArray = runCatching {
        val network = currentNetwork() ?: return byteArrayOf()
        val result = CompletableFuture<ByteArray>()
        val cancel = CancellationSignal()
        try {
            DnsResolver.getInstance().rawQuery(network, query, DnsResolver.FLAG_EMPTY, { it.run() }, cancel,
                object : DnsResolver.Callback<ByteArray> {
                    override fun onAnswer(answer: ByteArray, rcode: Int) { result.complete(answer) }
                    override fun onError(error: DnsResolver.DnsException) { result.completeExceptionally(error) }
                })
            val answer = result.get(3, TimeUnit.SECONDS)
            if (currentNetwork() == network) answer else byteArrayOf()
        } finally {
            if (!result.isDone) cancel.cancel()
        }
    }.getOrElse { byteArrayOf() }

    private fun addresses(props: LinkProperties?) = props?.linkAddresses.orEmpty()
        .map { it.address }.filterIsInstance<Inet4Address>().map { it.hostAddress }.sortedBy { it }

    private fun globalIpv6(props: LinkProperties?) = props?.linkAddresses.orEmpty()
        .map { it.address }.filterIsInstance<Inet6Address>()
        .filter { (it.address[0].toInt() and 0xe0) == 0x20 }
        .mapNotNull { it.hostAddress?.substringBefore('%') }.sorted()

    @Suppress("unused")
    fun deviceJson(): String = runCatching {
        val androidId = android.provider.Settings.Secure.getString(
            contentResolver,
            android.provider.Settings.Secure.ANDROID_ID
        ).orEmpty()
        val custom = runCatching {
            android.provider.Settings.Global.getString(
                contentResolver,
                android.provider.Settings.Global.DEVICE_NAME
            )
        }.getOrNull()?.trim().orEmpty()
        val model = android.os.Build.MODEL.orEmpty().trim()
        val brand = android.os.Build.MANUFACTURER.orEmpty().trim()
        val fallback = when {
            model.isEmpty() -> "Android"
            brand.isEmpty() || model.startsWith(brand, ignoreCase = true) -> model
            else -> "$brand $model"
        }
        val name = custom.ifEmpty { fallback }.take(64)
        JSONObject()
            .put("machine_id", androidId)
            .put("name", name)
            .toString()
    }.getOrElse { """{"machine_id":"","name":"Android"}""" }

    @Suppress("unused")
    fun networkJson(): String = runCatching {
        val list = underlying()
        cachedUnderlying = list
        val active = list.firstOrNull()
        updateUnderlying(active?.first)
        val alternate = list.getOrNull(1)
        val routes = JSONArray()
        list.forEachIndexed { i, (_, props) ->
            props.routes.filter { it.destination.address is Inet4Address }.sortedBy { it.destination.toString() }.forEach { route ->
                if (route.destination.prefixLength != 0 || i == 0) routes.put(JSONObject()
                    .put("cidr", route.destination.toString()).put("index", i + 1))
            }
        }
        JSONObject()
            .put("marker", active?.let { (net, props) ->
                val gateways = props.routes.filter { it.isDefaultRoute }.mapNotNull { it.gateway?.hostAddress }.sorted()
                "android:$bootScope:${net.networkHandle}/${props.interfaceName}/$gateways"
            }.orEmpty())
            .put("handle", active?.first?.networkHandle?.toString() ?: "")
            .put("addresses", JSONArray(addresses(active?.second)))
            .put("ipv6", JSONArray(globalIpv6(active?.second)))
            .put("routes", routes)
            .put("dns", JSONArray(active?.second?.dnsServers.orEmpty().filterIsInstance<Inet4Address>().map { it.hostAddress }))
            .put("resolver", active?.second?.takeIf { it.dnsServers.isNotEmpty() || it.isPrivateDnsActive }?.let {
                "${it.dnsServers}/${it.isPrivateDnsActive}/${it.privateDnsServerName}"
            }.orEmpty())
            .put("alternate", alternate?.let { (net, props) -> JSONObject()
                .put("handle", net.networkHandle.toString()).put("addresses", JSONArray(addresses(props))) })
            .toString()
    }.getOrElse {
        // An incomplete framework sample is not evidence of disconnection.
        // Rust rejects it and samples again. A real loss returns a valid empty snapshot.
        cachedUnderlying = null
        ""
    }

    @Suppress("unused")
    fun protectSocket(fd: Int, expected: String, target: String, alternate: String): Boolean = runCatching {
        val cached = cachedUnderlying
        val list = if (cached != null && cached.firstOrNull()?.first?.networkHandle?.toString() == expected) {
            cached
        } else {
            underlying().also { cachedUnderlying = it }
        }
        val primary = list.firstOrNull()?.first ?: return false
        if (primary.networkHandle.toString() != expected) return false
        val network = when {
            alternate.isNotEmpty() -> list.getOrNull(1)?.first?.takeIf { it.networkHandle.toString() == alternate } ?: return false
            target.isNotEmpty() -> {
                val ip = InetAddress.getByName(target)
                list.maxByOrNull { (_, props) -> props.routes.filter { it.matches(ip) }
                    .maxOfOrNull { it.destination.prefixLength } ?: -1 }?.first ?: primary
            }
            else -> primary
        }
        val isProtected = if (delegated) {
            ecoClient.protectSocket(fd) || (handoverPending && protect(fd))
        } else {
            protect(fd)
        }
        if (!isProtected) return false
        ParcelFileDescriptor.fromFd(fd).use { network.bindSocket(it.fileDescriptor) }
        true
    }.getOrDefault(false)

    @Suppress("unused")
    fun syncEcoLease(json: String): Boolean {
        if (stopping || !delegated || handoverPending) return false
        val ok = ecoClient.registerLease(json)
        ecoLeaseActive = ok
        display.post { FesenTile.refresh() }
        return ok
    }

    @Suppress("unused")
    fun clearEcoLease() {
        ecoLeaseActive = false
        ecoClient.unregisterLease()
        display.post { FesenTile.refresh() }
    }

    @Suppress("unused")
    @Synchronized
    fun configureTun(json: String): Int = runCatching {
        val config = JSONObject(json)
        if (config.isNull("address") || stopping || revoked) {
            tunnel = false; refreshAccess(); display.post { FesenTile.refresh() }; return -1
        }
        // Only a user-initiated start may prepare the VPN. If the OS revoked it,
        // establish() returns null instead of reclaiming another app's VPN slot.
        val builder = Builder().setSession("Fesen").setMtu(1500).setBlocking(false)
            .addAddress(config.getString("address"), 32)
        packageManager.getLaunchIntentForPackage(packageName)?.let {
            builder.setConfigureIntent(PendingIntent.getActivity(this, 0, it, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT))
        }
        val routes = config.getJSONArray("routes")
        for (index in 0 until routes.length()) {
            val cidr = routes.getString(index).split("/")
            val prefix = cidr[1].toInt()
            if (prefix !in 1..32) return -1
            builder.addRoute(cidr[0], prefix)
        }
        if (!config.isNull("dns")) {
            builder.addDnsServer(config.getString("dns")).addSearchDomain("fesen")
        }
        builder.allowFamily(android.system.OsConstants.AF_INET6)
        val network = currentNetwork()
        builder.setUnderlyingNetworks(network?.let { arrayOf(it) })
        val fd = checkNotNull(builder.establish()).detachFd()
        declaredUnderlying = network
        tunnel = true
        display.post { FesenTile.refresh() }
        fd
    }.getOrElse {
        tunnel = false
        display.post { Toast.makeText(this, R.string.fesen_connect_failed, Toast.LENGTH_SHORT).show(); halt() }
        -1
    }
}
