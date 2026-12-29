package com.shiguang.mobile.data.storage

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import java.net.URI
import java.net.URLDecoder
import java.security.KeyStore
import java.util.UUID
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

@Serializable
data class PairedCredentials(
    val serverUrl: String,
    val deviceToken: String,
    val deviceId: String,
    val deviceName: String,
    val serverId: String = ""
)

data class ParsedInviteLink(
    val serverUrl: String,
    val inviteToken: String
)

/**
 * 使用 Android Keystore (AES-256-GCM) 加密保存 device_token 与服务器连接信息。
 */
class SecureCredentialStore(context: Context) {
    private val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val json = Json { ignoreUnknownKeys = true }

    fun load(): PairedCredentials? {
        val raw = prefs.getString(KEY_PAYLOAD, null) ?: return null
        return runCatching {
            val decrypted = decrypt(raw)
            json.decodeFromString<PairedCredentials>(decrypted)
        }.getOrNull()
    }

    fun save(credentials: PairedCredentials) {
        val encoded = json.encodeToString(credentials)
        val encrypted = encrypt(encoded)
        prefs.edit().putString(KEY_PAYLOAD, encrypted).apply()
    }

    fun clear() {
        prefs.edit().remove(KEY_PAYLOAD).apply()
    }

    fun getOrCreateDeviceId(): String {
        val existing = prefs.getString(KEY_DEVICE_ID, null)
        if (!existing.isNullOrBlank()) return existing
        val created = "android-" + UUID.randomUUID().toString().replace("-", "").take(16)
        prefs.edit().putString(KEY_DEVICE_ID, created).apply()
        return created
    }

    private fun getOrCreateKey(): SecretKey {
        val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        val existing = ks.getKey(KEY_ALIAS, null) as? SecretKey
        if (existing != null) return existing
        val keyGen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        val spec = KeyGenParameterSpec.Builder(
            KEY_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .build()
        keyGen.init(spec)
        return keyGen.generateKey()
    }

    private fun encrypt(plainText: String): String {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, getOrCreateKey())
        val iv = cipher.iv
        val cipherBytes = cipher.doFinal(plainText.toByteArray(Charsets.UTF_8))
        val combined = ByteArray(1 + iv.size + cipherBytes.size)
        combined[0] = iv.size.toByte()
        System.arraycopy(iv, 0, combined, 1, iv.size)
        System.arraycopy(cipherBytes, 0, combined, 1 + iv.size, cipherBytes.size)
        return Base64.encodeToString(combined, Base64.NO_WRAP)
    }

    private fun decrypt(encoded: String): String {
        val combined = Base64.decode(encoded, Base64.NO_WRAP)
        val ivLen = combined[0].toInt() and 0xFF
        val iv = combined.copyOfRange(1, 1 + ivLen)
        val cipherBytes = combined.copyOfRange(1 + ivLen, combined.size)
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, getOrCreateKey(), GCMParameterSpec(128, iv))
        val plain = cipher.doFinal(cipherBytes)
        return String(plain, Charsets.UTF_8)
    }

    companion object {
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEY_ALIAS = "shiguang_mobile_cred_v1"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val PREFS_NAME = "shiguang_secure_prefs"
        private const val KEY_PAYLOAD = "cred_gcm_v1"
        private const val KEY_DEVICE_ID = "local_device_id"

        /**
         * 支持解析：
         * 1. 桌面端一次性导入链接：`http(s)://host:port/#invite=sginv_...` 或 `?invite=sginv_...`
         * 2. 二维码 JSON：`{"server_url":"http://...","invite_token":"sginv_..."}`
         */
        fun parseInvitePayload(rawInput: String): Result<ParsedInviteLink> {
            val cleaned = rawInput.trim().trim('"', '\'', '`', ' ')
            if (cleaned.isEmpty()) {
                return Result.failure(IllegalArgumentException("导入内容不能为空"))
            }
            if (cleaned.startsWith("{")) {
                return runCatching {
                    val obj = Json.parseToJsonElement(cleaned).jsonObject
                    val url = (obj["server_url"] ?: obj["serverUrl"] ?: obj["url"])
                        ?.jsonPrimitive?.content?.trim().orEmpty()
                    val token = (obj["invite_token"] ?: obj["inviteToken"] ?: obj["invite"])
                        ?.jsonPrimitive?.content?.trim().orEmpty()
                    require(url.startsWith("http://") || url.startsWith("https://")) {
                        "二维码中的服务器地址格式无效"
                    }
                    require(token.startsWith("sginv_")) {
                        "二维码中的一次性令牌必须以 sginv_ 开头"
                    }
                    ParsedInviteLink(url.trimEnd('/'), token)
                }
            }
            return runCatching {
                val uri = URI(cleaned)
                require(uri.scheme == "http" || uri.scheme == "https") {
                    "请使用 http:// 或 https:// 开头的导入链接"
                }
                val host = requireNotNull(uri.host) { "导入链接缺少主机地址" }
                val portPart = if (uri.port != -1) ":${uri.port}" else ""
                val baseUrl = "${uri.scheme}://$host$portPart"
                val token = extractQueryParam(uri.rawFragment, "invite")
                    ?: extractQueryParam(uri.rawQuery, "invite")
                    ?: throw IllegalArgumentException("链接中未找到 invite=sginv_... 参数")
                require(token.startsWith("sginv_")) {
                    "一次性令牌格式无效（应以 sginv_ 开头）"
                }
                ParsedInviteLink(baseUrl, token)
            }
        }

        private fun extractQueryParam(segment: String?, key: String): String? {
            if (segment.isNullOrBlank()) return null
            val trimmed = segment.trimStart('?', '#', '/')
            for (pair in trimmed.split('&')) {
                val idx = pair.indexOf('=')
                if (idx <= 0) continue
                val k = pair.substring(0, idx).trim()
                if (k == key) {
                    return URLDecoder.decode(pair.substring(idx + 1).trim(), "UTF-8")
                }
            }
            return null
        }
    }
}
