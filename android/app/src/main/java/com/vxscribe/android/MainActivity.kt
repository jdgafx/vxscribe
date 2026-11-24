package com.vxscribe.android

import android.os.Bundle
import android.webkit.WebView
import androidx.appcompat.app.AppCompatActivity

/**
 * WebView shell hosting the exact same Universal VXScribe UI (`ui/`) paired once via
 * `vxscribe://pair?data=...` QR code over private Tailscale/LAN (permanent 256-bit device token).
 *
 * Worker 4 owns full JS bridge integration, encrypted token persistence, QR deep-link handler,
 * and native recording / folder watcher controls.
 */
class MainActivity : AppCompatActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val webView = WebView(this)
        webView.settings.javaScriptEnabled = true
        webView.settings.domStorageEnabled = true
        setContentView(webView)
    }
}
