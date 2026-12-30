package dev.parcel.transfer

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.os.Process
import android.os.SystemClock
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import android.webkit.MimeTypeMap
import androidx.core.content.IntentCompat
import app.tauri.plugin.Channel
import java.io.File
import java.io.OutputStream
import java.util.concurrent.CompletableFuture

internal object SharedFiles {
  private const val MAX_BYTES = 1L shl 40
  private const val MAX_ITEMS = 16
  private var listener: Channel? = null
  private var pending: Intent? = null
  @Volatile private var current: CancellationSignal? = null

  private class ShareError(message: String) : Exception(message)
  private class Item(val name: String, val file: ParcelFileDescriptor)

  fun listen(context: Context, channel: Channel) {
    listener = channel
    pending?.let { receive(context, it) }
    pending = null
  }

  fun receive(context: Context, intent: Intent) {
    if (intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE) return
    val channel = listener
    if (channel == null) {
      pending = intent
      return
    }
    val previous = current
    val signal = CancellationSignal()
    current = signal
    CompletableFuture.runAsync {
      previous?.cancel()
      val items = mutableListOf<Item>()
      try {
        signal.throwIfCanceled()
        collect(context, intent, signal, items)
        val files = items.map { mapOf("name" to it.name.map { ch -> ch.code }, "fd" to it.file.fd) }
        synchronized(channel) {
          if (current === signal) channel.sendObject(mapOf("files" to files))
        }
      } catch (e: Exception) {
        val message = (e as? ShareError)?.message ?: "Could not read the shared files. Try sharing local copies."
        synchronized(channel) {
          if (current === signal) channel.sendObject(mapOf("error" to message))
        }
      } finally {
        items.forEach { runCatching { it.file.close() } }
      }
    }
  }

  private fun collect(context: Context, intent: Intent, signal: CancellationSignal, items: MutableList<Item>) {
    val many = intent.action == Intent.ACTION_SEND_MULTIPLE
    val clip = intent.clipData
    val streams: List<Uri> = if (many) {
      IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
    } else {
      listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
    }
    val uris = streams.ifEmpty {
      (0 until (clip?.itemCount ?: 0)).mapNotNull { clip?.getItemAt(it)?.uri }
    }
    if (uris.isNotEmpty()) {
      checkCount(uris.size)
      for ((index, uri) in uris.withIndex()) {
        signal.throwIfCanceled()
        items.add(when (uri.scheme) {
          "https", "http" -> textItem(context, uri.toString())
          else -> open(context, uri, signal, index)
        })
      }
      return
    }
    val texts = if (many) intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT).orEmpty()
      else listOfNotNull(intent.getCharSequenceExtra(Intent.EXTRA_TEXT) ?: clip?.getItemAt(0)?.text)
    checkCount(texts.size)
    for (text in texts) items.add(textItem(context, text))
  }

  private fun textItem(context: Context, text: CharSequence): Item {
    val name = if (text.startsWith("https://") || text.startsWith("http://")) "Link.txt" else "Text.txt"
    return Item(name, temporary(context) { out -> out.bufferedWriter().use { it.append(text) } })
  }

  private fun checkCount(size: Int) {
    if (size !in 1..MAX_ITEMS) throw ShareError("Choose 1 to 16 files.")
  }

  private fun open(context: Context, uri: Uri, signal: CancellationSignal, index: Int): Item {
    require(uri.scheme == "content" && !uri.authority.isNullOrEmpty())
    require(uri.authority?.substringAfterLast('@') != context.packageName + ".fileprovider")
    require(context.checkUriPermission(uri, Process.myPid(), Process.myUid(),
      Intent.FLAG_GRANT_READ_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED)
    val resolver = context.contentResolver
    val columns = arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
    var reported: Long? = null
    var label: String? = null
    resolver.query(uri, columns, null, null, null, signal)?.use {
      if (it.moveToFirst()) {
        val name = it.getColumnIndex(columns[0])
        val size = it.getColumnIndex(columns[1])
        if (name >= 0) label = it.getString(name)
        if (size >= 0 && !it.isNull(size)) reported = it.getLong(size).takeIf { n -> n >= 0 }
      }
    }
    val name = label?.substringAfterLast('/')?.substringAfterLast('\\')?.trim()
      ?.takeIf { it.isNotBlank() && it != "." && it != ".." && it.toByteArray().size <= 255 }
      ?: run {
        val ext = MimeTypeMap.getSingleton().getExtensionFromMimeType(resolver.getType(uri)) ?: "bin"
        "Item-${index + 1}.$ext"
      }
    val asset = checkNotNull(resolver.openAssetFileDescriptor(uri, "r", signal))
    asset.use {
      val fd = asset.fileDescriptor
      val stat = Os.fstat(fd)
      val length = asset.declaredLength.takeIf { it >= 0 } ?: reported
      if (length != null && length > MAX_BYTES) throw ShareError("Choose files of 1 TiB or less.")
      val regular = OsConstants.S_ISREG(stat.st_mode)
      val stream = OsConstants.S_ISFIFO(stat.st_mode) || OsConstants.S_ISSOCK(stat.st_mode)
      require(regular || stream)
      val whole = asset.startOffset == 0L && (length == null || stat.st_size == length)
      if (regular && whole && stat.st_size > 0 && !asset.parcelFileDescriptor.canDetectErrors() &&
        runCatching { Os.lseek(fd, 0, OsConstants.SEEK_CUR) }.isSuccess) {
        return Item(name, ParcelFileDescriptor.dup(fd))
      }
      val room = minOf(MAX_BYTES, context.cacheDir.usableSpace - (8L shl 20))
      if (length != null && length > room) throw ShareError("Not enough space to prepare this file.")
      val poll = arrayOf(StructPollfd().apply {
        this.fd = asset.fileDescriptor
        events = OsConstants.POLLIN.toShort()
      })
      return Item(name, temporary(context) { out ->
        asset.createInputStream().use { input ->
          val block = ByteArray(256 * 1024)
          var written = 0L
          var lastData = SystemClock.elapsedRealtime()
          while (asset.declaredLength < 0 || written < asset.declaredLength) {
            signal.throwIfCanceled()
            if (stream && Os.poll(poll, 500) == 0) {
              if (SystemClock.elapsedRealtime() - lastData > 90_000) throw ShareError("File provider timed out.")
              continue
            }
            val n = input.read(block)
            if (n < 0) break
            written += n
            if (written > room) throw ShareError("Not enough space to prepare this file.")
            out.write(block, 0, n)
            lastData = SystemClock.elapsedRealtime()
          }
          check(length == null || written == length)
        }
      })
    }
  }

  private fun temporary(context: Context, write: (OutputStream) -> Unit): ParcelFileDescriptor {
    val path = File.createTempFile("parcel-share-", ".tmp", context.cacheDir)
    try {
      val file = ParcelFileDescriptor.open(path, ParcelFileDescriptor.MODE_READ_ONLY)
      try {
        path.outputStream().use { output ->
          check(path.delete())
          write(output)
        }
        return file
      } catch (e: Throwable) {
        file.close()
        throw e
      }
    } finally {
      path.delete()
    }
  }
}
