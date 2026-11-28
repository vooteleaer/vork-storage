package org.vork.desktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/**
 * Keeps vorkd running (a program from the app's native libraries),
 * restarted if it stops;
 * vorkd starts once the vØrk app's node answers (through NodeBridge), and
 * reconnects to it by itself. Its notification is Android's tray: the same
 * state as the desktop icon, with Open and Stop.
 */
class VorkService : Service() {
    private var vorkd: Process? = null
    @Volatile private var running = false
    /** Wakes the supervisor before its next round (Restart). */
    private val wake = java.util.concurrent.Semaphore(0)
    private var supervisor: Thread? = null
    private var watcher: Thread? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_RESTART -> {
                restarting = true
                lastExit = null
                // Started again at once, not at the supervisor's next round.
                val old = vorkd
                Thread {
                    old?.destroy()
                    old?.waitFor()
                    wake.release()
                }.start()
                return START_STICKY
            }
        }
        if (running) return START_STICKY
        Core.ready(this)
        NodeBridge.start(this)
        channel()
        val notification = notification("vØrk storage is starting", "")
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(NOTIFICATION, notification)
        }
        running = true
        supervisor = Thread(::supervise, "vork-supervisor").apply { start() }
        watcher = Thread(::watchLibraries, "vork-library-watch").apply { start() }
        // The address books in the system's Contacts, after a boot or an
        // update too (once the user has allowed it).
        if (contactsAllowed() || calendarAllowed()) Accounts.ensure(this)
        if (contactsAllowed()) Accounts.syncContacts(this)
        if (calendarAllowed()) Accounts.syncCalendars()
        return START_STICKY
    }

    private fun contactsAllowed() = checkSelfPermission(android.Manifest.permission.WRITE_CONTACTS) == android.content.pm.PackageManager.PERMISSION_GRANTED
    private fun calendarAllowed() = checkSelfPermission(android.Manifest.permission.WRITE_CALENDAR) == android.content.pm.PackageManager.PERMISSION_GRANTED

    override fun onDestroy() {
        running = false
        daemonAlive = false
        supervisor?.interrupt()
        watcher?.interrupt()
        vorkd?.destroy()
        super.onDestroy()
    }

    private fun start(program: File, name: String, vararg args: String): Process {
        val p = Core.Paths(this)
        return ProcessBuilder(listOf(program.absolutePath) + args)
            .apply {
                environment()["HOME"] = p.home.absolutePath
                environment()["VORK_STORE"] = p.store.absolutePath
                environment()["VORK_API"] = NodeBridge.api(this@VorkService)
                environment()["VORK_CONTROL"] = NodeBridge.control(this@VorkService)
                redirectErrorStream(true)
                redirectOutput(ProcessBuilder.Redirect.appendTo(File(p.logs, "$name.log")))
            }
            .start()
    }



    /** Starts what's missing, every few seconds, and says how it is. */
    private fun supervise() {
        val p = Core.Paths(this)
        var firstStart = true
        var booksAt = System.currentTimeMillis()
        while (running) {
            try {
                // A library that came (or went) with contacts: its address book, hourly.
                if (System.currentTimeMillis() - booksAt > 3_600_000 && contactsAllowed()) {
                    booksAt = System.currentTimeMillis()
                    Accounts.syncContacts(this)
                }
                // vorkd once the vØrk app's node answers (it reconnects by itself later).
                val up = Core.nodeUp()
                // Stopped by itself (not by Restart): why, for the app to show.
                vorkd?.let { old ->
                    if (!old.isAlive && !restarting) lastExit = "exit code ${old.exitValue()}" + logTail(File(p.logs, "vorkd.log")).let { if (it.isEmpty()) "" else ":\n$it" }
                }
                if (vorkd?.isAlive != true && up) {
                    restarting = false
                    vorkd = start(p.vorkd, "vorkd")
                    if (firstStart) phoneDefaults()
                    firstStart = false
                }
                daemonAlive = vorkd?.isAlive == true
                waitingForNode = !up
                when {
                    up -> update()
                    !NodeBridge.netInstalled(this) -> update("install the vØrk app: storage runs on its node")
                    else -> update("waiting for the vØrk node")
                }
                wake.tryAcquire(if (vorkd?.isAlive == true) 15_000L else 3_000L, java.util.concurrent.TimeUnit.MILLISECONDS)
                wake.drainPermits()
            } catch (e: InterruptedException) {
                return
            } catch (e: Exception) {
                update("${e.message}")
                Thread.sleep(15_000)
            }
        }
    }

    /**
     * Syncs an address book, or the calendars, when its library changes:
     * vorkd says so the moment one does (`Core.waitChange`), so others'
     * changes are in the system's Contacts and Calendar at once rather than
     * at the next hourly sync.
     */
    private fun watchLibraries() {
        var known = JSONObject()
        while (running) {
            try {
                // The libraries now (one may have come or gone); a new one
                // watched from its count now.
                val books = if (contactsAllowed()) names(Core.contactLibraries()) else emptySet()
                val calendars = if (calendarAllowed()) names(Core.calendarLibraries()) else emptySet()
                val watch = JSONObject()
                for (ns in books + calendars) watch.put(ns, known.opt(ns) ?: JSONObject.NULL)
                // None (or vorkd away): asking which there are is a search, not every few seconds.
                if (watch.length() == 0) {
                    Thread.sleep(60_000)
                    continue
                }
                val answer = JSONObject(Core.waitChange(watch.toString(), 60_000))
                known = answer.optJSONObject("known") ?: JSONObject()
                if (!answer.optBoolean("changed")) continue
                val changed = known.keys().asSequence().filter { !watch.isNull(it) && known.optLong(it) != watch.optLong(it) }.toList()
                for (ns in changed) if (ns in books) Accounts.syncBook(this, ns)
                if (changed.any { it in calendars }) Accounts.syncCalendars()
            } catch (e: InterruptedException) {
                return
            } catch (e: Exception) {
                // vorkd away, or an answer not understood: not at once again.
                try { Thread.sleep(15_000) } catch (stop: InterruptedException) { return }
            }
        }
    }

    /** The `ns` of each library in a `[{"ns", …}]` answer; none for an error. */
    private fun names(answer: String): Set<String> {
        val list = org.json.JSONTokener(answer).nextValue() as? JSONArray ?: return emptySet()
        return (0 until list.length()).map { list.getJSONObject(it).getString("ns") }.toSet()
    }

    /**
     * A phone is a small node (vork ADR-0031): it holds nothing for others
     * unless the user says so, and keeps 1 GB free rather than the desktop's
     * 5 GB (a phone often has less than that free at all). Named after the
     * model. Set once, in its settings, which the user can change.
     */
    private fun phoneDefaults() {
        val prefs = getSharedPreferences("vork", MODE_PRIVATE)
        if (prefs.getInt("phone-defaults-version", 0) >= PHONE_DEFAULTS) return
        Thread.sleep(3_000) // vorkd writes its settings file at first start
        val defaults = JSONObject()
            .put("placement.hold_for_others", "0")
            .put("store.min_free", "1G")
        val current = try { JSONArray(Core.settings()) } catch (e: Exception) { JSONArray() }
        for (i in 0 until current.length()) {
            val s = current.getJSONObject(i)
            if (s.optString("key") == "device" && s.isNull("value")) {
                defaults.put("node.device", Build.MODEL.lowercase().replace(Regex("[^a-z0-9]+"), "-").trim('-'))
            }
        }
        if (Core.saveSettings(defaults.toString()).isEmpty()) {
            prefs.edit().putInt("phone-defaults-version", PHONE_DEFAULTS).apply()
            restarting = true
            vorkd?.destroy() // restarted by the loop, with the setting
        }
    }

    /** The last lines of a log, for saying why vorkd stopped. */
    private fun logTail(f: File, lines: Int = 4): String =
        runCatching { f.readLines().takeLast(lines).joinToString("\n") }.getOrDefault("")

    /** The notification last shown, so an unchanged one isn't posted again. */
    private var shown: Triple<String, String, String?>? = null

    /**
     * Says what storage is doing: whether files are still coming in (how
     * many of how many), how many libraries, when other devices were last
     * seen, how much this phone holds; one line per library when expanded.
     */
    private fun update(note: String? = null) {
        val (title, text, lines) = if (note != null) {
            Triple("vØrk storage", note, null)
        } else try {
            summary(JSONObject(Core.status()))
        } catch (e: Exception) {
            Triple("vØrk storage", "${e.message}", null)
        }
        if (shown == Triple(title, text, lines)) return
        shown = Triple(title, text, lines)
        getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification(title, text, lines))
    }

    private fun summary(s: JSONObject): Triple<String, String, String?> {
        if (!s.optBoolean("up")) {
            val step = s.optJSONObject("starting")?.optString("text")?.takeIf { it.isNotEmpty() }
            return Triple("vØrk storage is starting", step ?: "", null)
        }
        val all = s.optJSONArray("libraries") ?: JSONArray()
        val libs = (0 until all.length()).map { all.getJSONObject(it) }.filter { it.optString("name") != "me" }
        val now = System.currentTimeMillis()
        var kept = 0
        var here = 0
        var firstSync = 0
        var lastSeen = 0L
        val lines = libs.map { l ->
            val name = l.optString("name")
            val k = l.optInt("kept")
            val h = if (l.has("kept_here") && !l.isNull("kept_here")) l.optInt("kept_here") else k
            if (!l.isNull("last_seen_ms")) lastSeen = maxOf(lastSeen, l.optLong("last_seen_ms"))
            val state = when {
                l.optBoolean("syncing") -> { firstSync++; "first sync" }
                h < k -> { kept += k; here += h; "$h of $k files here" }
                l.optBoolean("lazy") -> "fetched as opened"
                else -> "up to date"
            }
            "$name: $state, ${l.optString("seen")}"
        }
        val title = when {
            libs.isEmpty() -> "vØrk storage: no libraries yet"
            kept > 0 -> "Bringing files here: $here of $kept"
            firstSync > 0 -> "First sync of ${plural(firstSync, "library", "libraries")}"
            else -> "Up to date"
        }
        val parts = mutableListOf<String>()
        if (libs.isNotEmpty()) parts += plural(libs.size, "library", "libraries")
        parts += if (lastSeen > 0) "devices seen ${ago((now - lastSeen) / 1000)}" else if (libs.isNotEmpty()) "no other device seen yet" else "open the app to make one"
        s.optJSONObject("usage")?.let { u ->
            val bytes = u.optLong("pinned") + u.optLong("leased") + u.optLong("cache")
            if (bytes > 0) parts += "${size(bytes)} here"
        }
        return Triple(title, parts.joinToString(" · "), lines.takeIf { it.isNotEmpty() }?.joinToString("\n"))
    }

    private fun plural(n: Int, one: String, many: String) = "$n ${if (n == 1) one else many}"

    private fun ago(secs: Long): String = when {
        secs < 60 -> "just now"
        secs < 3600 -> "${secs / 60} min ago"
        secs < 86_400 -> "${secs / 3600} h ago"
        secs < 2 * 86_400 -> "1 day ago"
        else -> "${secs / 86_400} days ago"
    }

    private fun size(b: Long): String = when {
        b >= 1L shl 30 -> String.format(java.util.Locale.ROOT, "%.1f GB", b / 1073741824.0)
        b >= 1L shl 20 -> "${b shr 20} MB"
        else -> "${b shr 10} kB"
    }

    private fun channel() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(CHANNEL, "Storage status", NotificationManager.IMPORTANCE_LOW))
    }

    private fun notification(title: String, text: String, lines: String? = null): Notification {
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val stop = PendingIntent.getService(this, 1, Intent(this, VorkService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE)
        val b = Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_status)
            .setContentTitle(title)
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(false)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
        if (lines != null) b.setStyle(Notification.BigTextStyle().bigText("$text\n\n$lines"))
        return b.build()
    }

    companion object {
        const val CHANNEL = "vork"
        const val NOTIFICATION = 1
        /** Raised when phoneDefaults() gains a setting, so existing installs get it. */
        const val PHONE_DEFAULTS = 2
        const val ACTION_STOP = "org.vork.desktop.STOP"
        const val ACTION_RESTART = "org.vork.desktop.RESTART"

        /** Whether vorkd's process runs (it may not answer yet: starting). */
        @Volatile var daemonAlive = false
        /** Waiting for the vØrk node before vorkd can start. */
        @Volatile var waitingForNode = false
        /** Why vorkd last stopped by itself: its exit and last log lines. */
        @Volatile var lastExit: String? = null
        @Volatile private var restarting = false

        fun start(context: Context) {
            context.startForegroundService(Intent(context, VorkService::class.java))
        }

        fun restartDaemon(context: Context) {
            context.startService(Intent(context, VorkService::class.java).setAction(ACTION_RESTART))
        }

        fun stop(context: Context) {
            context.startService(Intent(context, VorkService::class.java).setAction(ACTION_STOP))
        }
    }
}
