package dev.parcel.transfer

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import android.graphics.pdf.PdfRenderer
import android.media.MediaMetadataRetriever
import android.media.ThumbnailUtils
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Size
import java.io.File
import java.util.zip.ZipFile
import kotlin.math.max

internal object Preview {
  private const val LIMIT = 256
  private const val MAX_COVER_BYTES = 8 * 1024 * 1024

  @Synchronized
  fun write(file: File, mime: String, dest: File) {
    val bitmap = when {
      file.extension.lowercase() in listOf("epub", "cbz", "docx", "pptx", "odt") -> cover(file)
      mime == "application/pdf" -> pdf(file)
      mime.startsWith("image/") -> decode { BitmapFactory.decodeFile(file.path, it) }
      mime.startsWith("video/") && Build.VERSION.SDK_INT >= 29 ->
        ThumbnailUtils.createVideoThumbnail(file, Size(LIMIT, LIMIT), null)
      mime.startsWith("audio/") || mime.startsWith("video/") -> media(file, mime)
      else -> null
    } ?: error("No preview available")
    val ratio = LIMIT.toFloat() / max(bitmap.width, bitmap.height)
    val scaled = if (ratio < 1) Bitmap.createScaledBitmap(bitmap,
      max(1, (bitmap.width * ratio).toInt()), max(1, (bitmap.height * ratio).toInt()), true)
      else bitmap
    try {
      dest.outputStream().use { check(scaled.compress(Bitmap.CompressFormat.PNG, 100, it)) }
    } finally {
      if (scaled !== bitmap) scaled.recycle()
      bitmap.recycle()
    }
  }

  private fun media(file: File, mime: String): Bitmap? {
    val retriever = MediaMetadataRetriever()
    try {
      retriever.setDataSource(file.path)
      if (mime.startsWith("audio/")) return retriever.embeddedPicture?.let { image(it) }
      if (Build.VERSION.SDK_INT >= 27) {
        return retriever.getScaledFrameAtTime(-1, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, LIMIT, LIMIT)
      }
      return retriever.frameAtTime
    } finally {
      retriever.release()
    }
  }

  private fun decode(read: (BitmapFactory.Options) -> Bitmap?): Bitmap? {
    val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    read(options)
    if (options.outWidth < 1 || options.outHeight < 1) return null
    val side = max(options.outWidth, options.outHeight)
    options.inSampleSize = max(1, Integer.highestOneBit(side / LIMIT))
    options.inJustDecodeBounds = false
    return read(options)
  }

  private fun image(data: ByteArray) = decode { BitmapFactory.decodeByteArray(data, 0, data.size, it) }

  private fun cover(file: File): Bitmap? = ZipFile(file).use { zip ->
    val entry = zip.entries().asSequence().take(4096).filter { item ->
      item.size in 1..MAX_COVER_BYTES.toLong() &&
        item.name.substringAfterLast('.').lowercase() in listOf("png", "jpg", "jpeg", "webp")
    }.maxByOrNull {
      when {
        it.name.contains("cover", true) -> 2
        it.name.contains("thumbnail", true) -> 1
        else -> 0
      }
    } ?: return@use null
    val bytes = ByteArray(entry.size.toInt())
    zip.getInputStream(entry).use { java.io.DataInputStream(it).readFully(bytes) }
    image(bytes)
  }

  private fun pdf(file: File): Bitmap? {
    val descriptor = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    val renderer = try {
      PdfRenderer(descriptor)
    } catch (e: Exception) {
      descriptor.close()
      throw e
    }
    renderer.use {
      if (it.pageCount == 0) return null
      it.openPage(0).use { page ->
        val scale = LIMIT.toFloat() / max(page.width, page.height)
        val bitmap = Bitmap.createBitmap(max(1, (page.width * scale).toInt()),
          max(1, (page.height * scale).toInt()), Bitmap.Config.ARGB_8888)
        bitmap.eraseColor(Color.WHITE)
        page.render(bitmap, null, null, PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY)
        return bitmap
      }
    }
  }
}
