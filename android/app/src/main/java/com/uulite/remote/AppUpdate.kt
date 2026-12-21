package com.uulite.remote

import android.app.AlertDialog
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.Settings
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.FileProvider
import org.json.JSONObject
import java.io.File
import java.io.InputStream
import java.net.URL
import java.security.MessageDigest
import javax.net.ssl.HttpsURLConnection

/** Manual checks only. No room information or credentials go to the release host. */
internal class AppUpdate(private val activity: AppCompatActivity, private val en: () -> Boolean) {
    private val repo = "ZJK20520/uulite-remote"
    private var busy = false
    private var pending: File? = null
    private val permission = activity.registerForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        val file = pending ?: return@registerForActivityResult
        pending = null
        if (activity.packageManager.canRequestPackageInstalls()) openInstaller(file)
        else notifyUser(text("未授权安装，已取消更新", "Installation permission was not granted"))
    }

    private fun text(zh: String, english: String) = if (en()) english else zh
    private fun notifyUser(message: String) = Toast.makeText(activity, message, Toast.LENGTH_LONG).show()

    private fun <T> read(address: String, block: (InputStream) -> T): T {
        var url = URL(address)
        repeat(5) {
            check(url.protocol == "https" && url.userInfo == null && url.port == -1 &&
                url.host in setOf("api.github.com", "github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com"))
            val c = url.openConnection() as HttpsURLConnection
            try {
                c.connectTimeout = 12000
                c.readTimeout = 30000
                c.instanceFollowRedirects = false
                c.setRequestProperty("User-Agent", "UULite/" + BuildConfig.VERSION_NAME)
                when (c.responseCode) {
                    200 -> return c.inputStream.use(block)
                    301, 302, 303, 307, 308 -> url = URL(url, c.getHeaderField("Location"))
                    else -> error("HTTP " + c.responseCode)
                }
            } finally { c.disconnect() }
        }
        error("Too many redirects")
    }

    private data class Release(val tag: String, val url: String, val size: Long, val hash: String, val code: Int)

    private fun latest(): Release? {
        val data = read("https://api.github.com/repos/$repo/releases/latest") {
            JSONObject(it.bufferedReader().readText())
        }
        check(!data.getBoolean("draft") && !data.getBoolean("prerelease"))
        val tag = data.getString("tag_name")
        check(Regex("""v[1-9]\d{0,5}\.\d{1,2}\.\d{1,2}""").matches(tag))
        val (major, minor, patch) = tag.drop(1).split('.').map { it.toInt() }
        require(major <= 209999)
        val code = major * 10000 + minor * 100 + patch
        if (code <= BuildConfig.VERSION_CODE) return null
        val name = "UULite-$tag-Android.apk"
        val url = "https://github.com/$repo/releases/download/$tag/$name"
        val assets = data.getJSONArray("assets")
        for (i in 0 until assets.length()) {
            val a = assets.getJSONObject(i)
            if (a.optString("name") != name) continue
            val size = a.getLong("size")
            val digest = a.getString("digest")
            check(a.getString("state") == "uploaded" && a.getString("browser_download_url") == url)
            check(size in 1L..268435456L && Regex("sha256:[a-f0-9]{64}").matches(digest))
            return Release(tag, url, size, digest.substringAfter(':'), code)
        }
        error("Missing APK")
    }

    fun checkNow() {
        if (busy) return
        busy = true
        notifyUser(text("正在检查更新…", "Checking for updates…"))
        Thread {
            val result = runCatching { latest() }
            activity.runOnUiThread {
                busy = false
                if (activity.isFinishing || activity.isDestroyed) return@runOnUiThread
                val release = result.getOrElse {
                    notifyUser(text("检测失败，请检查网络或稍后再试", "Update check failed. Please retry later."))
                    return@runOnUiThread
                }
                if (release == null) {
                    notifyUser(text("已是最新版", "Already up to date"))
                    return@runOnUiThread
                }
                AlertDialog.Builder(activity).setTitle("UU Lite " + release.tag)
                    .setMessage(text("下载并校验安装包后，将打开系统安装界面。", "Download, verify and open the system installer?") +
                        "\n" + "%.1f MiB".format(release.size / 1048576.0))
                    .setPositiveButton(text("立即更新", "Update now")) { _, _ -> download(release) }
                    .setNegativeButton(android.R.string.cancel, null).show()
            }
        }.start()
    }

    @Suppress("DEPRECATION")
    private fun download(release: Release) {
        if (busy) return
        busy = true
        val dialog = AlertDialog.Builder(activity).setTitle(release.tag)
            .setMessage(text("正在下载…", "Downloading…")).setCancelable(false)
            .setNegativeButton(android.R.string.cancel, null).show()
        val worker = Thread {
            val file = File(activity.cacheDir, "updates/update.apk")
            val part = File(file.parentFile, "update.part")
            val result = runCatching {
                file.parentFile!!.mkdirs()
                val sha = MessageDigest.getInstance("SHA-256")
                var n = 0L
                var percent = -1
                read(release.url) { input ->
                    part.outputStream().use { output ->
                        val buf = ByteArray(65536)
                        while (true) {
                            if (Thread.currentThread().isInterrupted) throw InterruptedException()
                            val count = input.read(buf)
                            if (count < 0) break
                            n += count
                            check(n <= release.size)
                            output.write(buf, 0, count)
                            sha.update(buf, 0, count)
                            val next = (100 * n / release.size).toInt()
                            if (next != percent) {
                                percent = next
                                activity.runOnUiThread {
                                    if (dialog.isShowing) dialog.setMessage(text("正在下载 ", "Downloading ") + next + "%")
                                }
                            }
                        }
                    }
                }
                check(n == release.size && sha.digest().joinToString("") { "%02x".format(it) } == release.hash)
                check(part.renameTo(file))
                val pm = activity.packageManager
                val apk = checkNotNull(pm.getPackageArchiveInfo(file.path, PackageManager.GET_SIGNATURES))
                check(apk.packageName == activity.packageName && apk.versionCode == release.code)
                val installed = pm.getPackageInfo(activity.packageName, PackageManager.GET_SIGNATURES)
                apk.signatures?.singleOrNull() != null && apk.signatures?.singleOrNull() == installed.signatures?.singleOrNull()
            }
            part.delete()
            val cancelled = Thread.currentThread().isInterrupted || result.exceptionOrNull() is InterruptedException
            activity.runOnUiThread {
                busy = false
                if (activity.isFinishing || activity.isDestroyed) return@runOnUiThread
                if (!dialog.isShowing || cancelled) return@runOnUiThread
                dialog.dismiss()
                when {
                    result.isFailure -> notifyUser(text("下载或校验失败，更新已停止", "Download or verification failed"))
                    !result.getOrThrow() -> notifyUser(text("签名不一致，无法覆盖安装。请先备份连接配置。", "Different signature. Back up connection settings before migrating."))
                    else -> openInstaller(file)
                }
            }
        }
        dialog.getButton(AlertDialog.BUTTON_NEGATIVE).setOnClickListener { worker.interrupt(); dialog.dismiss() }
        worker.start()
    }

    private fun openInstaller(file: File) {
        try {
            if (!activity.packageManager.canRequestPackageInstalls()) {
                pending = file
                permission.launch(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + activity.packageName)))
                return
            }
            val uri = FileProvider.getUriForFile(activity, activity.packageName + ".updates", file)
            activity.startActivity(Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        } catch (_: Exception) {
            pending = null
            notifyUser(text("无法打开系统安装界面", "Unable to open system installer"))
        }
    }
}
