package dev.parcel.transfer

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ContentResolver
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.Process
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.provider.Settings
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructStat
import android.webkit.MimeTypeMap
import androidx.activity.result.ActivityResult
import androidx.annotation.RequiresApi
import androidx.core.content.FileProvider
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.Channel
import app.tauri.plugin.Plugin
import java.io.File
import java.io.FileNotFoundException
import java.util.concurrent.CompletableFuture
import org.json.JSONObject

@InvokeArg
internal class ShareListener {
  lateinit var channel: Channel
}

@TauriPlugin(permissions = [
  Permission(strings = [Manifest.permission.WRITE_EXTERNAL_STORAGE], alias = "downloads")
])
class ParcelFilesPlugin(private val host: Activity) : Plugin(host) {
  private val context = host.applicationContext
  private val resolver = context.contentResolver
  private val receipts = context.getSharedPreferences("parcel-downloads", Context.MODE_PRIVATE)
  private val inbox = File(context.dataDir, "Received").canonicalFile
  private val waiting = mutableListOf<Invoke>()
  private val removing = LinkedHashSet<String>()
  private var exportStamp: String? = null

  @Command
  fun watchShares(invoke: Invoke) {
    val channel = invoke.parseArgs(ShareListener::class.java).channel
    host.runOnUiThread { SharedFiles.listen(context, channel) }
    invoke.resolve()
  }

  @Command
  fun displayName(invoke: Invoke) {
    val uri = Uri.parse(invoke.getArgs().getString("uri"))
    work(invoke) {
      val column = OpenableColumns.DISPLAY_NAME
      val name = resolver.query(uri, arrayOf(column), null, null, null)?.use { cursor ->
        if (cursor.moveToFirst()) cursor.getString(cursor.getColumnIndexOrThrow(column)) else null
      }
      check(!name.isNullOrBlank()) { "Could not read the selected file’s name" }
      invoke.resolveObject(name.map { it.code })
    }
  }

  @Command
  fun isTablet(invoke: Invoke) {
    invoke.resolveObject(host.resources.configuration.smallestScreenWidthDp >= 600)
  }

  @Command
  fun deviceName(invoke: Invoke) {
    val name = runCatching { Settings.Global.getString(resolver, "device_name") }.getOrNull()
    invoke.resolveObject((name?.takeIf { it.isNotBlank() } ?: Build.MODEL).map { it.code })
  }

  private fun work(invoke: Invoke, block: () -> Unit) {
    CompletableFuture.runAsync {
      try {
        block()
      } catch (e: Exception) {
        invoke.reject(e.message ?: "File unavailable")
      }
    }
  }

  private fun source(invoke: Invoke): File {
    val file = File(invoke.getArgs().getString("path"))
    require(file.canonicalFile.parentFile == inbox && file.isFile &&
      OsConstants.S_ISREG(Os.lstat(file.path).st_mode)) { "Received file unavailable" }
    return file.canonicalFile
  }

  private fun needsPermission() = Build.VERSION.SDK_INT < 29 &&
    context.checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) != PackageManager.PERMISSION_GRANTED

  private fun withDownloads(invoke: Invoke) {
    if (!needsPermission()) return runDownload(invoke)
    host.runOnUiThread {
      if (!needsPermission()) return@runOnUiThread runDownload(invoke)
      waiting.add(invoke)
      if (waiting.size == 1) {
        try {
          requestPermissionForAlias("downloads", invoke, "storageReady")
        } catch (e: Exception) {
          waiting.clear()
          invoke.reject("Could not request Downloads access")
        }
      }
    }
  }

  @Command
  fun publish(invoke: Invoke) = withDownloads(invoke)

  @Command
  fun openDownload(invoke: Invoke) = withDownloads(invoke)

  @Command
  fun shareOriginal(invoke: Invoke) {
    host.runOnUiThread {
      try {
        val file = source(invoke)
        val uri = FileProvider.getUriForFile(context, context.packageName + ".fileprovider", file)
        val send = Intent(Intent.ACTION_SEND).setType(mime(file))
          .putExtra(Intent.EXTRA_STREAM, uri)
          .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        send.clipData = ClipData.newRawUri(file.name, uri)
        val chooser = Intent.createChooser(send, null)
          .putExtra(Intent.EXTRA_EXCLUDE_COMPONENTS, arrayOf(host.componentName))
        host.startActivity(chooser)
        invoke.resolve()
      } catch (e: Exception) {
        invoke.reject(e.message ?: "Could not open the share sheet")
      }
    }
  }

  @Command
  fun exportCopy(invoke: Invoke) {
    host.runOnUiThread {
      if (exportStamp != null) {
        invoke.reject("The save picker is already open")
        return@runOnUiThread
      }
      try {
        val file = source(invoke)
        val create = Intent(Intent.ACTION_CREATE_DOCUMENT)
          .addCategory(Intent.CATEGORY_OPENABLE)
          .setType(mime(file))
          .putExtra(Intent.EXTRA_TITLE, file.name)
        exportStamp = stamp(Os.lstat(file.path))
        startActivityForResult(invoke, create, "copyReady")
      } catch (e: Exception) {
        exportStamp = null
        invoke.reject(e.message ?: "Could not open the save picker")
      }
    }
  }

  @ActivityCallback
  fun copyReady(invoke: Invoke, result: ActivityResult) {
    val key = exportStamp
    exportStamp = null
    if (result.resultCode == Activity.RESULT_CANCELED) return invoke.resolveObject(false)
    work(invoke) {
      check(result.resultCode == Activity.RESULT_OK) { "Could not choose a destination" }
      val uri = checkNotNull(result.data?.data) { "No save destination selected" }
      check(uri.scheme == ContentResolver.SCHEME_CONTENT &&
        uri.authority?.substringAfterLast('@') != context.packageName + ".fileprovider" &&
        context.checkUriPermission(uri, Process.myPid(), Process.myUid(),
          Intent.FLAG_GRANT_WRITE_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED) { "Invalid save destination" }
      source(invoke).inputStream().use { input ->
        val before = Os.fstat(input.fd)
        check(stamp(before) == key) { "File changed while choosing a destination" }
        val count = checkNotNull(resolver.openOutputStream(uri, "wt")) { "Could not save a copy" }
          .use { input.copyTo(it, 1024 * 1024) }
        check(count == before.st_size && stamp(Os.fstat(input.fd)) == key) { "File changed during copy" }
      }
      invoke.resolveObject(true)
    }
  }

  @Command
  fun removeDownload(invoke: Invoke) = withDownloads(invoke)

  @PermissionCallback
  fun storageReady(invoke: Invoke) {
    waiting.remove(invoke)
    runDownload(invoke)
    waiting.forEach(::runDownload)
    waiting.clear()
  }

  private fun runDownload(invoke: Invoke) {
    work(invoke) {
      val file = source(invoke)
      if (invoke.command != "removeDownload" || receipts.contains(file.name)) {
        check(!needsPermission()) { "Allow storage access to use Downloads" }
      }
      if (invoke.command == "removeDownload") {
        synchronized(receipts) {
          val key = stamp(Os.lstat(file.path))
          remove(file, key)
          // A queued publication must not recreate a confirmed deletion.
          removing.add(key)
          if (removing.size > 128) removing.remove(removing.first())
        }
      } else {
        val location = synchronized(receipts) { publishOnce(file) }
        if (invoke.command == "openDownload") {
          val uri = if (location.scheme == "file") {
            FileProvider.getUriForFile(context, context.packageName + ".fileprovider", File(location.path!!))
          } else location
          val intent = Intent(Intent.ACTION_VIEW).setDataAndType(uri, mime(file))
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
          context.startActivity(intent)
        }
      }
      invoke.resolve()
    }
  }

  @Command
  fun thumbnail(invoke: Invoke) {
    work(invoke) {
      val file = source(invoke)
      val png = File.createTempFile("parcel-thumb-", ".png", context.cacheDir)
      try {
        Preview.write(file, mime(file), png)
        invoke.resolveObject(png.name)
      } catch (e: Exception) {
        png.delete()
        throw e
      }
    }
  }

  private fun mime(file: File) = MimeTypeMap.getSingleton()
    .getMimeTypeFromExtension(file.extension.lowercase()) ?: when (file.extension.lowercase()) {
      "epub" -> "application/epub+zip"
      "mkv" -> "video/x-matroska"
      "mov" -> "video/quicktime"
      else -> "application/octet-stream"
    }

  private fun stamp(stat: StructStat): String {
    check(OsConstants.S_ISREG(stat.st_mode)) { "Not a regular file" }
    if (Build.VERSION.SDK_INT < 27) {
      return listOf(stat.st_ino, stat.st_size, stat.st_mtime, 0L, stat.st_ctime, 0L).joinToString(":")
    }
    return listOf(stat.st_ino, stat.st_size, stat.st_mtim.tv_sec, stat.st_mtim.tv_nsec,
      stat.st_ctim.tv_sec, stat.st_ctim.tv_nsec).joinToString(":")
  }

  private fun destinationStamp(uri: Uri): String? {
    if (uri.scheme == "file") {
      val file = File(uri.path!!)
      check(file.canonicalFile.parentFile == legacyFolder().canonicalFile)
      return if (file.exists()) stamp(Os.lstat(file.path)) else null
    }
    check(Build.VERSION.SDK_INT >= 29 && uri.authority == MediaStore.AUTHORITY)
    val owner = MediaStore.MediaColumns.OWNER_PACKAGE_NAME
    val cursor = checkNotNull(resolver.query(uri, arrayOf(owner), null, null, null))
    cursor.use {
      if (!it.moveToFirst()) return null
      check(it.getString(0) == context.packageName) { "This download no longer belongs to Parcel" }
    }
    return try {
      resolver.openFileDescriptor(uri, "r")?.use { stamp(Os.fstat(it.fileDescriptor)) }
        ?: error("Cannot inspect Downloads")
    } catch (_: FileNotFoundException) {
      null
    }
  }

  private fun record(file: File, key: String): JSONObject? {
    val old = receipts.getString(file.name, null)?.let { JSONObject(it) } ?: return null
    return old.takeIf { it.getString("source") == key }
  }

  private fun publishOnce(file: File): Uri {
    val key = stamp(Os.lstat(file.path))
    check(key !in removing) { "File is being removed" }
    record(file, key)?.let { old ->
      val uri = Uri.parse(old.getString("uri"))
      val current = destinationStamp(uri)
      check(current != null) { "The copy in Downloads has been removed" }
      check(current == old.getString("stamp")) { "The copy in Downloads has changed" }
      return uri
    }
    val (location, reserved) = if (Build.VERSION.SDK_INT >= 29) insert(file) to null else reserve(file)
    try {
      val fd = reserved ?: checkNotNull(resolver.openFileDescriptor(location, "w"))
      val count = ParcelFileDescriptor.AutoCloseOutputStream(fd).use { out ->
        file.inputStream().use { it.copyTo(out, 1024 * 1024) }
      }
      check(count == file.length() && key == stamp(Os.lstat(file.path))) { "File changed during copy" }
      if (Build.VERSION.SDK_INT >= 29) {
        val ready = ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }
        check(resolver.update(location, ready, null, null) == 1) { "Could not publish download" }
      }
      val data = JSONObject().put("source", key).put("uri", location.toString())
        .put("stamp", checkNotNull(destinationStamp(location)))
      check(receipts.edit().putString(file.name, data.toString()).commit()) { "Could not record download" }
      return location
    } catch (e: Exception) {
      runCatching { delete(location) }
      throw e
    }
  }

  @RequiresApi(29)
  private fun insert(file: File): Uri {
    val values = ContentValues().apply {
      put(MediaStore.MediaColumns.DISPLAY_NAME, file.name)
      put(MediaStore.MediaColumns.MIME_TYPE, mime(file))
      put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/Parcel/")
      put(MediaStore.MediaColumns.IS_PENDING, 1)
    }
    val downloads = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
    return checkNotNull(resolver.insert(downloads, values)) {
      "Cannot create a file in Downloads"
    }
  }

  @Suppress("DEPRECATION")
  private fun legacyFolder() =
    File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "Parcel")

  private fun reserve(file: File): Pair<Uri, ParcelFileDescriptor> {
    val dir = legacyFolder()
    check(dir.isDirectory || dir.mkdirs()) { "Downloads not available" }
    val suffix = file.name.removePrefix(file.nameWithoutExtension)
    for (index in 0..999) {
      val name = if (index == 0) file.name else file.nameWithoutExtension + " (" + index + ")" + suffix
      val candidate = File(dir, name)
      val flags = OsConstants.O_CREAT or OsConstants.O_EXCL or OsConstants.O_WRONLY
      val fd = try {
        Os.open(candidate.path, flags, OsConstants.S_IRUSR or OsConstants.S_IWUSR)
      } catch (e: ErrnoException) {
        if (e.errno == OsConstants.EEXIST) continue
        throw e
      }
      try {
        return Uri.fromFile(candidate) to ParcelFileDescriptor.dup(fd)
      } catch (e: Exception) {
        candidate.delete()
        throw e
      } finally {
        Os.close(fd)
      }
    }
    error("Too many copies in Downloads")
  }

  private fun remove(file: File, key: String) {
    val old = record(file, key) ?: return
    val location = Uri.parse(old.getString("uri"))
    destinationStamp(location)?.let {
      check(it == old.getString("stamp")) { "Downloads copy changed. Review it in Files." }
      delete(location)
    }
    check(receipts.edit().remove(file.name).commit())
  }

  private fun delete(uri: Uri) {
    val deleted = if (uri.scheme == "file") File(uri.path!!).delete()
      else resolver.delete(uri, null, null) == 1
    check(deleted) { "Could not remove the Downloads copy" }
  }
}
