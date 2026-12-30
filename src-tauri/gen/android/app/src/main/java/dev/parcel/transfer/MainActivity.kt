package dev.parcel.transfer

import android.content.Intent
import android.content.res.Configuration
import android.net.wifi.WifiManager
import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  private var multicast: WifiManager.MulticastLock? = null

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
      view.setPadding(safe.left, safe.top, safe.right, safe.bottom)
      insets.inset(safe.left, safe.top, safe.right, safe.bottom)
    }
    updateSystemBars(resources.configuration)
    if (savedInstanceState == null && (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) == 0) {
      SharedFiles.receive(applicationContext, intent)
    }
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    SharedFiles.receive(applicationContext, intent)
  }

  override fun onConfigurationChanged(newConfig: Configuration) {
    super.onConfigurationChanged(newConfig)
    enableEdgeToEdge()
    updateSystemBars(newConfig)
  }

  private fun updateSystemBars(config: Configuration) {
    val content = findViewById<View>(android.R.id.content)
    val dark = (config.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
    content.setBackgroundColor(if (dark) 0xff151922.toInt() else 0xfff7f9fc.toInt())
    ViewCompat.requestApplyInsets(content)
  }

  override fun onStart() {
    super.onStart()
    val wifi = applicationContext.getSystemService(WifiManager::class.java)
    multicast = wifi?.createMulticastLock("Parcel:discovery")?.apply { acquire() }
  }

  override fun onStop() {
    multicast?.release()
    multicast = null
    super.onStop()
  }
}
