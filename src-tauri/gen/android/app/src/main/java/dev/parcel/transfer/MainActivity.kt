package dev.parcel.transfer

import android.content.Intent
import android.content.res.Configuration
import android.net.wifi.WifiManager
import android.os.Bundle
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
  private var multicast: WifiManager.MulticastLock? = null

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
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
