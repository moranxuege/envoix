package dev.envoix.app

import android.app.Application
import dev.envoix.app.ffi.initLogging
import dev.envoix.app.ui.BrowserShareCache
import dev.envoix.app.ui.NativeRoomControlGateway
import dev.envoix.app.ui.RememberedRoomConnectionManager
import dev.envoix.app.ui.RememberedRoomTransferCoordinator
import dev.envoix.app.ui.RoomControlGatewayProvider

/** Initializes logging + the native Android context once, before any transfer. */
class EnvoixApp : Application() {
    override fun onCreate() {
        super.onCreate()
        SettingsStore.init(this)
        LogStore.init(filesDir)
        BrowserShareCache.cleanAtLaunch(cacheDir)
        ManifestSourceCache.cleanAtLaunch(filesDir) {
            val queued = RoomOutboxStore.get(this).entries().mapTo(mutableSetOf(), RoomOutboxEntry::jobId)
            queued + TransferService.restorableJobIds(this) + TransferRepository.transfers.value.mapNotNull(Transfer::jobId)
        }
        OpLog.init(filesDir)
        TransferLogs.init(filesDir)
        Diagnostics.init(filesDir)
        TransferRepository.seedNextId(TransferService.nextSessionIdFloor(this))
        LogStore.append("envoix-android v${BuildConfig.VERSION_NAME} (${BuildConfig.GIT_COMMIT})")
        initLogging(LogSink) // before initContext, so init logs are captured
        SettingsStore.applyLogLevel() // restore the saved (dev) verbosity
        Native.initContext(this)
        RememberedPeerStore.get(this) // acquire the single persistent Engine owner
        RoomControlGatewayProvider.gateway = NativeRoomControlGateway(this)
        RememberedRoomConnectionManager.get(this)
        RememberedRoomTransferCoordinator.get(this)

        // Capture uncaught exceptions into the log (foundation for crash reporting).
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, error ->
            OpLog.add("CRASH ${error.javaClass.simpleName}: ${error.message}")
            LogStore.append("FATAL ${error.javaClass.simpleName}: ${error.message}")
            LogStore.writeCrash(error)
            previous?.uncaughtException(thread, error)
        }
    }
}
