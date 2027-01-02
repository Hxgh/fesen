package io.fesen.bridge

import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.os.Binder
import android.os.IBinder
import android.os.Parcel
import android.os.ParcelFileDescriptor
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

internal object EcoVpnProtocol {
    const val INTERFACE_HOST = "io.hxgh.eco.vpn.v1.IHost"
    const val INTERFACE_PARTICIPANT = "io.hxgh.eco.vpn.v1.IParticipant"
    const val INTERFACE_CALLBACK = "io.hxgh.eco.vpn.v1.IHostCallback"

    const val ACTION_HOST = "io.hxgh.eco.vpn.v1.HOST"
    const val ACTION_PARTICIPANT = "io.hxgh.eco.vpn.v1.PARTICIPANT"

    const val PKG_VOBO = "io.vobo.client"

    // Pinned release signing certificate SHA-256 of io.vobo.client.
    val VOBO_RELEASE_SHA256: ByteArray = hexToBytes(
        "beb657ca66f47134d7eda5814f76c5afd11ff38ae434551a220636a26eed1b83"
    )

    const val STATUS_INACTIVE = 0
    const val STATUS_STARTING = 1
    const val STATUS_ACTIVE = 2

    const val TX_QUERY_STATUS = IBinder.FIRST_CALL_TRANSACTION + 0
    const val TX_REGISTER_LEASE = IBinder.FIRST_CALL_TRANSACTION + 1
    const val TX_UNREGISTER_LEASE = IBinder.FIRST_CALL_TRANSACTION + 2
    const val TX_PROTECT_SOCKET = IBinder.FIRST_CALL_TRANSACTION + 3

    const val TX_PREPARE_HANDOVER = IBinder.FIRST_CALL_TRANSACTION + 0
    const val TX_HANDOVER_READY = IBinder.FIRST_CALL_TRANSACTION + 1
    const val TX_HANDOVER_ABORT = IBinder.FIRST_CALL_TRANSACTION + 2

    const val CB_HOST_STOPPING = IBinder.FIRST_CALL_TRANSACTION + 0
    const val CB_HOST_REVOKED = IBinder.FIRST_CALL_TRANSACTION + 1
    const val CB_HOST_ACTIVE = IBinder.FIRST_CALL_TRANSACTION + 2

    private fun hexToBytes(hex: String): ByteArray {
        val out = ByteArray(hex.length / 2)
        for (i in out.indices) {
            out[i] = hex.substring(i * 2, i * 2 + 2).toInt(16).toByte()
        }
        return out
    }

    private fun signingDigests(pm: PackageManager, pkg: String): Set<String> = runCatching {
        val flags = PackageManager.PackageInfoFlags.of(PackageManager.GET_SIGNING_CERTIFICATES.toLong())
        val info = pm.getPackageInfo(pkg, flags)
        val signers = info.signingInfo?.apkContentsSigners.orEmpty()
        val md = MessageDigest.getInstance("SHA-256")
        signers.map { sig ->
            md.reset()
            md.digest(sig.toByteArray()).joinToString("") { "%02x".format(it) }
        }.toSet()
    }.getOrDefault(emptySet())

    fun isTrustedPeer(context: Context, pkg: String, expectedReleaseSha256: ByteArray): Boolean {
        val pm = context.packageManager
        val releaseMatch = runCatching {
            pm.hasSigningCertificate(pkg, expectedReleaseSha256, PackageManager.CERT_INPUT_SHA256)
        }.getOrDefault(false)
        if (releaseMatch) return true

        // Local debug builds only: allow mutual binding when BOTH apps are debuggable
        // and share the same developer debug keystore certificate.
        val selfDebug = (context.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0
        if (!selfDebug) return false
        val peerDebug = runCatching {
            val info = pm.getApplicationInfo(pkg, PackageManager.ApplicationInfoFlags.of(0))
            (info.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0
        }.getOrDefault(false)
        if (!peerDebug) return false
        val selfDigests = signingDigests(pm, context.packageName)
        if (selfDigests.isEmpty()) return false
        val peerDigests = signingDigests(pm, pkg)
        return peerDigests.any { it in selfDigests }
    }

    fun isTrustedVoboCaller(context: Context, callingUid: Int): Boolean {
        val token = Binder.clearCallingIdentity()
        return try {
            val pkgs = context.packageManager.getPackagesForUid(callingUid) ?: return false
            PKG_VOBO in pkgs && isTrustedPeer(context, PKG_VOBO, VOBO_RELEASE_SHA256)
        } finally {
            Binder.restoreCallingIdentity(token)
        }
    }
}

internal object EcoVpnParticipantBridge {
    // Held separately from FesenVpn.Companion so probing EcoVpnParticipantService when
    // Fesen is stopped never triggers System.loadLibrary("fesen_lib").
    @Volatile
    var activeVpn: FesenVpn? = null
}

internal class EcoVpnHostClient(
    private val context: Context,
    private val onStopping: () -> Unit,
    private val onRevoked: () -> Unit,
    private val onActive: () -> Unit,
) {
    companion object {
        fun queryHostStatus(context: Context, timeoutMs: Long = 600L): Int {
            val appCtx = context.applicationContext
            if (!EcoVpnProtocol.isTrustedPeer(appCtx, EcoVpnProtocol.PKG_VOBO, EcoVpnProtocol.VOBO_RELEASE_SHA256)) {
                return EcoVpnProtocol.STATUS_INACTIVE
            }
            val latch = CountDownLatch(1)
            val binder = java.util.concurrent.atomic.AtomicReference<IBinder?>(null)
            val conn = object : ServiceConnection {
                override fun onServiceConnected(name: ComponentName, service: IBinder) {
                    binder.set(service)
                    latch.countDown()
                }
                override fun onServiceDisconnected(name: ComponentName) {}
                override fun onBindingDied(name: ComponentName) { latch.countDown() }
                override fun onNullBinding(name: ComponentName) { latch.countDown() }
            }
            val intent = Intent(EcoVpnProtocol.ACTION_HOST).setPackage(EcoVpnProtocol.PKG_VOBO)
            val bound = runCatching {
                appCtx.bindService(intent, conn, Context.BIND_AUTO_CREATE)
            }.getOrDefault(false)
            if (!bound) return EcoVpnProtocol.STATUS_INACTIVE
            return try {
                if (!latch.await(timeoutMs, TimeUnit.MILLISECONDS)) return EcoVpnProtocol.STATUS_INACTIVE
                val remote = binder.get() ?: return EcoVpnProtocol.STATUS_INACTIVE
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(EcoVpnProtocol.INTERFACE_HOST)
                    if (!remote.transact(EcoVpnProtocol.TX_QUERY_STATUS, data, reply, 0)) {
                        EcoVpnProtocol.STATUS_INACTIVE
                    } else {
                        reply.readException()
                        reply.readInt()
                    }
                } finally {
                    data.recycle()
                    reply.recycle()
                }
            } catch (_: Exception) {
                EcoVpnProtocol.STATUS_INACTIVE
            } finally {
                runCatching { appCtx.unbindService(conn) }
            }
        }
    }

    private val lock = Any()
    @Volatile private var remote: IBinder? = null
    @Volatile private var bound = false
    private var deathRecipient: IBinder.DeathRecipient? = null
    private var connectLatch: CountDownLatch? = null

    private val hostCallback = object : Binder() {
        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            if (code == INTERFACE_TRANSACTION) {
                reply?.writeString(EcoVpnProtocol.INTERFACE_CALLBACK)
                return true
            }
            if (!EcoVpnProtocol.isTrustedVoboCaller(context.applicationContext, getCallingUid())) {
                return false
            }
            val token = clearCallingIdentity()
            return try {
                when (code) {
                    EcoVpnProtocol.CB_HOST_STOPPING -> {
                        data.enforceInterface(EcoVpnProtocol.INTERFACE_CALLBACK)
                        onStopping()
                        true
                    }
                    EcoVpnProtocol.CB_HOST_REVOKED -> {
                        data.enforceInterface(EcoVpnProtocol.INTERFACE_CALLBACK)
                        onRevoked()
                        true
                    }
                    EcoVpnProtocol.CB_HOST_ACTIVE -> {
                        data.enforceInterface(EcoVpnProtocol.INTERFACE_CALLBACK)
                        onActive()
                        true
                    }
                    else -> super.onTransact(code, data, reply, flags)
                }
            } finally {
                restoreCallingIdentity(token)
            }
        }
    }

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, service: IBinder) {
            synchronized(lock) {
                val death = IBinder.DeathRecipient {
                    handleDisconnect(notifyStopping = true)
                }
                deathRecipient = death
                runCatching { service.linkToDeath(death, 0) }
                remote = service
                connectLatch?.countDown()
            }
        }
        override fun onServiceDisconnected(name: ComponentName) {
            handleDisconnect(notifyStopping = true)
        }
        override fun onBindingDied(name: ComponentName) {
            handleDisconnect(notifyStopping = true)
        }
        override fun onNullBinding(name: ComponentName) {
            synchronized(lock) { connectLatch?.countDown() }
        }
    }

    private fun handleDisconnect(notifyStopping: Boolean) {
        val hadRemote: Boolean
        synchronized(lock) {
            hadRemote = remote != null
            val prev = remote
            val death = deathRecipient
            remote = null
            deathRecipient = null
            if (prev != null && death != null) {
                runCatching { prev.unlinkToDeath(death, 0) }
            }
            connectLatch?.countDown()
        }
        if (notifyStopping && hadRemote) {
            onStopping()
        }
    }

    fun ensureConnected(timeoutMs: Long = 1_500L): IBinder? {
        remote?.takeIf { it.isBinderAlive }?.let { return it }
        val appCtx = context.applicationContext
        if (!EcoVpnProtocol.isTrustedPeer(appCtx, EcoVpnProtocol.PKG_VOBO, EcoVpnProtocol.VOBO_RELEASE_SHA256)) {
            return null
        }
        val latch: CountDownLatch
        synchronized(lock) {
            remote?.takeIf { it.isBinderAlive }?.let { return it }
            if (bound) {
                runCatching { appCtx.unbindService(connection) }
                bound = false
            }
            latch = CountDownLatch(1)
            connectLatch = latch
            val intent = Intent(EcoVpnProtocol.ACTION_HOST).setPackage(EcoVpnProtocol.PKG_VOBO)
            bound = runCatching {
                appCtx.bindService(intent, connection, Context.BIND_AUTO_CREATE)
            }.getOrDefault(false)
            if (!bound) {
                connectLatch = null
                return null
            }
        }
        runCatching { latch.await(timeoutMs, TimeUnit.MILLISECONDS) }
        return remote?.takeIf { it.isBinderAlive }
    }

    fun registerLease(leaseJson: String): Boolean {
        val target = ensureConnected() ?: return false
        val data = Parcel.obtain()
        val reply = Parcel.obtain()
        return try {
            data.writeInterfaceToken(EcoVpnProtocol.INTERFACE_HOST)
            data.writeString(leaseJson)
            data.writeStrongBinder(hostCallback)
            if (!target.transact(EcoVpnProtocol.TX_REGISTER_LEASE, data, reply, 0)) return false
            reply.readException()
            reply.readInt() == 1
        } catch (_: Exception) {
            false
        } finally {
            data.recycle()
            reply.recycle()
        }
    }

    fun unregisterLease() {
        val target = remote?.takeIf { it.isBinderAlive } ?: return
        val data = Parcel.obtain()
        val reply = Parcel.obtain()
        try {
            data.writeInterfaceToken(EcoVpnProtocol.INTERFACE_HOST)
            target.transact(EcoVpnProtocol.TX_UNREGISTER_LEASE, data, reply, 0)
            reply.readException()
        } catch (_: Exception) {
        } finally {
            data.recycle()
            reply.recycle()
        }
    }

    fun protectSocket(fd: Int): Boolean {
        val target = ensureConnected(800L) ?: return false
        // fromFd() duplicates fd, so closing dup in use{} never closes the caller's socket.
        return runCatching {
            ParcelFileDescriptor.fromFd(fd).use { dup ->
                val data = Parcel.obtain()
                val reply = Parcel.obtain()
                try {
                    data.writeInterfaceToken(EcoVpnProtocol.INTERFACE_HOST)
                    data.writeInt(1)
                    dup.writeToParcel(data, 0)
                    if (!target.transact(EcoVpnProtocol.TX_PROTECT_SOCKET, data, reply, 0)) return@use false
                    reply.readException()
                    reply.readInt() == 1
                } finally {
                    data.recycle()
                    reply.recycle()
                }
            }
        }.getOrDefault(false)
    }

    fun disconnect() {
        val appCtx = context.applicationContext
        synchronized(lock) {
            val prev = remote
            val death = deathRecipient
            remote = null
            deathRecipient = null
            if (prev != null && death != null) {
                runCatching { prev.unlinkToDeath(death, 0) }
            }
            if (bound) {
                bound = false
                runCatching { appCtx.unbindService(connection) }
            }
            connectLatch?.countDown()
            connectLatch = null
        }
    }
}

class EcoVpnParticipantService : Service() {
    private val binder = object : Binder() {
        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            if (code == INTERFACE_TRANSACTION) {
                reply?.writeString(EcoVpnProtocol.INTERFACE_PARTICIPANT)
                return true
            }
            if (!EcoVpnProtocol.isTrustedVoboCaller(this@EcoVpnParticipantService, getCallingUid())) {
                return false
            }
            val token = clearCallingIdentity()
            return try {
                when (code) {
                    EcoVpnProtocol.TX_PREPARE_HANDOVER -> {
                        data.enforceInterface(EcoVpnProtocol.INTERFACE_PARTICIPANT)
                        val accepted = EcoVpnParticipantBridge.activeVpn?.prepareHandover() == true
                        reply?.writeNoException()
                        reply?.writeInt(if (accepted) 1 else 0)
                        true
                    }
                    EcoVpnProtocol.TX_HANDOVER_READY -> {
                        data.enforceInterface(EcoVpnProtocol.INTERFACE_PARTICIPANT)
                        EcoVpnParticipantBridge.activeVpn?.onHandoverReady()
                        reply?.writeNoException()
                        reply?.writeInt(1)
                        true
                    }
                    EcoVpnProtocol.TX_HANDOVER_ABORT -> {
                        data.enforceInterface(EcoVpnProtocol.INTERFACE_PARTICIPANT)
                        EcoVpnParticipantBridge.activeVpn?.onHandoverAbort()
                        reply?.writeNoException()
                        reply?.writeInt(1)
                        true
                    }
                    else -> super.onTransact(code, data, reply, flags)
                }
            } finally {
                restoreCallingIdentity(token)
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? {
        if (intent?.action != EcoVpnProtocol.ACTION_PARTICIPANT) return null
        return binder
    }
}
