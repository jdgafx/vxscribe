package com.vxscribe.android

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.webkit.JavascriptInterface
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient

/**
 * WebView shell that loads the exact same UI from the paired desktop daemon (so UI and API
 * versions always match). Pairing arrives once via the `vxscribe://pair?data=...` QR deep link,
 * scanned with the phone camera; the token lives in EncryptedSharedPreferences.
 */
class MainActivity : Activity() {
    private lateinit var webView: WebView
    private var pairing: Pairing? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        webView = WebView(this)
        webView.settings.javaScriptEnabled = true
        webView.settings.domStorageEnabled = true
        webView.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                val server = pairing?.server ?: return true
                if (request.url.toString().startsWith("$server/")) return false
                // Drive links etc. open outside, so the token bridge is never exposed to other origins.
                startActivity(Intent(Intent.ACTION_VIEW, request.url))
                return true
            }
        }
        webView.addJavascriptInterface(Bridge(), "VxAndroid")
        setContentView(webView)
        handlePairingIntent(intent)
        load()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (handlePairingIntent(intent)) load()
    }

    private fun handlePairingIntent(intent: Intent?): Boolean {
        val parsed = PairingStore.parse(intent?.data) ?: return false
        PairingStore.save(this, parsed)
        return true
    }

    private fun load() {
        pairing = PairingStore.load(this)
        val p = pairing
        if (p == null) {
            webView.loadData(UNPAIRED_HTML, "text/html", "utf-8")
            return
        }
        requestRuntimePermissions()
        CallRecordingWatcher.schedule(this)
        PendingUploadWorker.enqueue(this)
        webView.loadUrl("${p.server}/")
    }

    private fun requestRuntimePermissions() {
        val wanted = buildList {
            add(Manifest.permission.RECORD_AUDIO)
            if (Build.VERSION.SDK_INT >= 33) {
                add(Manifest.permission.POST_NOTIFICATIONS)
                add(Manifest.permission.READ_MEDIA_AUDIO)
            } else {
                add(Manifest.permission.READ_EXTERNAL_STORAGE)
            }
        }.filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (wanted.isNotEmpty()) requestPermissions(wanted.toTypedArray(), 1)
    }

    /** `window.VxAndroid` for `ui/app.js`; methods run on a WebView binder thread. */
    inner class Bridge {
        @JavascriptInterface
        fun token(): String = pairing?.token ?: ""

        @JavascriptInterface
        fun startRecording() {
            if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                runOnUiThread { requestRuntimePermissions() }
                return
            }
            startForegroundService(Intent(this@MainActivity, RecordingForegroundService::class.java))
        }

        @JavascriptInterface
        fun stopRecording() {
            startService(
                Intent(this@MainActivity, RecordingForegroundService::class.java)
                    .setAction(RecordingForegroundService.ACTION_STOP),
            )
        }
    }

    private companion object {
        const val UNPAIRED_HTML = """<html><body style="font-family:sans-serif;background:#0b1120;color:#f3f4f6;padding:2rem">
            <h2>Universal VXScribe</h2>
            <p>Not paired yet. On the desktop dashboard click <b>Generate Pairing QR</b>,
            then scan it with this phone's camera.</p></body></html>"""
    }
}
