package com.tvlinkin.phone

import android.content.Context
import android.os.Build
import android.provider.Settings
import java.util.UUID
import org.json.JSONObject

/** 投射畫質選項（規格書 Phase 3：720p / 1080p、30 / 60 fps、碼率）。 */
data class MirrorOptions(
    val longSide: Int = 1280,
    val fps: Int = 30,
    val bitrateMbps: Int = 6,
    val audio: Boolean = true,
    val hevc: Boolean = false,
    /** 聲音用 Opus 壓縮（省流量，延遲多一點點）。 */
    val opus: Boolean = false,
)

/**
 * 手機端設定：設備 ID、名稱、每台電視的配對 Token、投射畫質。
 * Token 只存在這支手機的 SharedPreferences。
 */
class PhoneSettings(context: Context) {
    private val app = context.applicationContext
    private val prefs = app.getSharedPreferences("tvlinkin-phone", Context.MODE_PRIVATE)

    val deviceId: String
        get() = prefs.getString(KEY_DEVICE_ID, null) ?: UUID.randomUUID().toString().also {
            prefs.edit().putString(KEY_DEVICE_ID, it).apply()
        }

    val deviceName: String
        get() = Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME)
            ?.takeIf { it.isNotBlank() }
            ?: Build.MODEL

    fun token(tvId: String): String? = tokens().optString(tvId, "").takeIf { it.isNotEmpty() }

    fun setToken(tvId: String, token: String?) {
        val all = tokens()
        if (token == null) all.remove(tvId) else all.put(tvId, token)
        prefs.edit().putString(KEY_TOKENS, all.toString()).apply()
    }

    private fun tokens(): JSONObject = try {
        JSONObject(prefs.getString(KEY_TOKENS, null) ?: "{}")
    } catch (e: Exception) {
        JSONObject()
    }

    var options: MirrorOptions
        get() = MirrorOptions(
            longSide = prefs.getInt("long_side", 1280),
            fps = prefs.getInt("fps", 30),
            bitrateMbps = prefs.getInt("bitrate_mbps", 6),
            audio = prefs.getBoolean("audio", true),
            hevc = prefs.getBoolean("hevc", false),
            opus = prefs.getBoolean("opus", false),
        )
        set(value) {
            prefs.edit()
                .putInt("long_side", value.longSide)
                .putInt("fps", value.fps)
                .putInt("bitrate_mbps", value.bitrateMbps)
                .putBoolean("audio", value.audio)
                .putBoolean("hevc", value.hevc)
                .putBoolean("opus", value.opus)
                .apply()
        }

    private companion object {
        const val KEY_DEVICE_ID = "device_id"
        const val KEY_TOKENS = "tokens"
    }
}
