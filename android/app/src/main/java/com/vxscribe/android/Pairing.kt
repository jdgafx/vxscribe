package com.vxscribe.android

import android.content.Context
import android.net.Uri
import android.util.Base64
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import org.json.JSONObject

/** Desktop server URL + permanent device token from the one-time QR pairing. */
data class Pairing(val server: String, val deviceId: String, val token: String, val pairedAtSec: Long)

object PairingStore {
    private fun prefs(ctx: Context) = EncryptedSharedPreferences.create(
        ctx,
        "vx_pairing",
        MasterKey.Builder(ctx).setKeyScheme(MasterKey.KeyScheme.AES256_GCM).build(),
        EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
        EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
    )

    fun load(ctx: Context): Pairing? {
        val p = prefs(ctx)
        return Pairing(
            server = p.getString("server", null) ?: return null,
            deviceId = p.getString("device_id", null) ?: return null,
            token = p.getString("token", null) ?: return null,
            pairedAtSec = p.getLong("paired_at", 0),
        )
    }

    fun save(ctx: Context, pairing: Pairing) {
        prefs(ctx).edit()
            .putString("server", pairing.server)
            .putString("device_id", pairing.deviceId)
            .putString("token", pairing.token)
            .putLong("paired_at", pairing.pairedAtSec)
            .apply()
    }

    /** Parses `vxscribe://pair?data=<base64url(json v1)>` as rendered by the desktop QR. */
    fun parse(uri: Uri?): Pairing? = try {
        val data = uri?.takeIf { it.scheme == "vxscribe" && it.host == "pair" }?.getQueryParameter("data")
        data?.let {
            val flags = Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP
            val json = JSONObject(String(Base64.decode(it, flags), Charsets.UTF_8))
            val server = json.getString("server").trimEnd('/')
            if (json.optInt("v") != 1 || !(server.startsWith("http://") || server.startsWith("https://"))) {
                null
            } else {
                Pairing(server, json.getString("device_id"), json.getString("token"), System.currentTimeMillis() / 1000)
            }
        }
    } catch (e: Exception) {
        null
    }
}
