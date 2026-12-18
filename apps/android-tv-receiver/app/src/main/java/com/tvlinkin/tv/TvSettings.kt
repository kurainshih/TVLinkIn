package com.tvlinkin.tv

import android.content.Context
import android.os.Build
import android.provider.Settings
import java.util.UUID
import org.json.JSONArray
import org.json.JSONObject
import uniffi.cast_ffi.PairingMode
import uniffi.cast_ffi.TrustedSender

/**
 * 電視端設定（規格書 Phase 4「電視設定頁」）：設備名稱、配對方式、已配對的發送端。
 * 存在 SharedPreferences，Token 只留在這台電視上。
 */
class TvSettings(context: Context) {
    private val app = context.applicationContext
    private val prefs = app.getSharedPreferences("tvlinkin", Context.MODE_PRIVATE)

    /** 第一次啟動時產生並保存設備 ID。 */
    val deviceId: String
        get() = prefs.getString(KEY_DEVICE_ID, null) ?: UUID.randomUUID().toString().also {
            prefs.edit().putString(KEY_DEVICE_ID, it).apply()
        }

    /** 自訂名稱；沒設定時用系統的設備名稱。 */
    var deviceName: String
        get() = prefs.getString(KEY_NAME, null)?.takeIf { it.isNotBlank() } ?: systemName()
        set(value) {
            val trimmed = value.trim()
            prefs.edit().apply {
                if (trimmed.isEmpty() || trimmed == systemName()) remove(KEY_NAME) else putString(KEY_NAME, trimmed)
            }.apply()
        }

    var pairingMode: PairingMode
        get() = when (prefs.getString(KEY_PAIRING, null)) {
            "pin" -> PairingMode.PIN
            else -> PairingMode.CONFIRM
        }
        set(value) {
            prefs.edit().putString(KEY_PAIRING, if (value == PairingMode.PIN) "pin" else "confirm").apply()
        }

    var trustedSenders: List<TrustedSender>
        get() {
            val raw = prefs.getString(KEY_TRUSTED, null) ?: return emptyList()
            return try {
                val arr = JSONArray(raw)
                (0 until arr.length()).map { i ->
                    val o = arr.getJSONObject(i)
                    TrustedSender(
                        deviceId = o.getString("id"),
                        deviceName = o.optString("name"),
                        token = o.getString("token"),
                    )
                }
            } catch (e: Exception) {
                emptyList()
            }
        }
        set(value) {
            val arr = JSONArray()
            value.forEach {
                arr.put(JSONObject().put("id", it.deviceId).put("name", it.deviceName).put("token", it.token))
            }
            prefs.edit().putString(KEY_TRUSTED, arr.toString()).apply()
        }

    /** 新配對的發送端：同一台裝置只留最新的 Token。 */
    fun addTrusted(sender: TrustedSender) {
        trustedSenders = trustedSenders.filter { it.deviceId != sender.deviceId } + sender
    }

    fun removeTrusted(deviceId: String) {
        trustedSenders = trustedSenders.filter { it.deviceId != deviceId }
    }

    private fun systemName(): String =
        Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME)
            ?.takeIf { it.isNotBlank() }
            ?: Build.MODEL

    companion object {
        private const val KEY_DEVICE_ID = "device_id"
        private const val KEY_NAME = "device_name"
        private const val KEY_PAIRING = "pairing_mode"
        private const val KEY_TRUSTED = "trusted_senders"
    }
}
