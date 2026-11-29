package com.vxscribe.android

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.graphics.Color
import android.view.WindowInsets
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
        // targetSdk 35 forces edge-to-edge: keep the page out from under the system bars.
        window.decorView.setBackgroundColor(Color.parseColor("#0C0C0B"))
        webView.setBackgroundColor(Color.parseColor("#0C0C0B"))
        @Suppress("DEPRECATION")
        window.statusBarColor = Color.parseColor("#0C0C0B")
        if (Build.VERSION.SDK_INT >= 30) {
            webView.setOnApplyWindowInsetsListener { v, insets ->
                val b = insets.getInsets(WindowInsets.Type.systemBars())
                v.setPadding(b.left, b.top, b.right, b.bottom)
                insets
            }
        }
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
            // loadDataWithBaseURL: loadData would need the `#` in the colours URL-encoded.
            webView.loadDataWithBaseURL(null, UNPAIRED_HTML, "text/html", "utf-8", null)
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
        fun startRecording() = startKind(PendingRecordings.KIND_RECORD)

        /** Think out loud: same service, but the upload is sent with `X-VX-Kind: think`. */
        @JavascriptInterface
        fun startThink() = startKind(PendingRecordings.KIND_THINK)

        @JavascriptInterface
        fun isRecording(): Boolean = RecordingForegroundService.activeOutput != null

        /** "think", "record", or "" when not recording. */
        @JavascriptInterface
        fun recordingKind(): String =
            if (RecordingForegroundService.activeOutput == null) "" else RecordingForegroundService.activeKind ?: ""

        private fun startKind(kind: String) {
            if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                runOnUiThread { requestRuntimePermissions() }
                return
            }
            startForegroundService(
                Intent(this@MainActivity, RecordingForegroundService::class.java)
                    .putExtra(RecordingForegroundService.EXTRA_KIND, kind),
            )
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
        const val UNPAIRED_HTML = """<!doctype html><html><head>
            <meta name="viewport" content="width=device-width, initial-scale=1">
            <style>
            body { margin: 0; padding: 1.5rem; background: #0C0C0B; color: #EDE7DB; font-family: sans-serif; line-height: 1.5; }
            h1 { font-family: "JetBrains Mono", monospace; font-weight: 600; }
            h1 { font-size: 1.4rem; color: #C96F3B; }
            </style></head><body>
            <h1>VX Scribe</h1>
            <p>Not paired yet. On your computer open the VX Scribe dashboard, click
            <b>Generate Pairing QR</b>, choose the Android app code, and scan it with this
            phone's camera.</p></body></html>"""
    }
}
