package com.shiguang.mobile.ui

import android.app.Application
import android.os.Build
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.shiguang.mobile.data.api.ShiguangApiClient
import com.shiguang.mobile.data.model.GlobalWsEvent
import com.shiguang.mobile.data.model.HealthResponse
import com.shiguang.mobile.data.model.RegisterDeviceRequest
import com.shiguang.mobile.data.storage.PairedCredentials
import com.shiguang.mobile.data.storage.SecureCredentialStore
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.catch
import kotlinx.coroutines.launch

data class AppSessionState(
    val credentials: PairedCredentials? = null,
    val api: ShiguangApiClient? = null,
    val health: HealthResponse? = null,
    val wsConnected: Boolean = false,
    val pendingApprovalCount: Int = 0
)

class AppStateViewModel(application: Application) : AndroidViewModel(application) {
    private val store = SecureCredentialStore(application)

    private val _session = MutableStateFlow(AppSessionState())
    val session: StateFlow<AppSessionState> = _session.asStateFlow()

    private val _wsEvents = MutableSharedFlow<GlobalWsEvent>(extraBufferCapacity = 32)
    val wsEvents: SharedFlow<GlobalWsEvent> = _wsEvents.asSharedFlow()

    private var wsJob: Job? = null

    init {
        val saved = store.load()
        if (saved != null) {
            activateCredentials(saved)
        }
    }

    fun defaultDeviceName(): String {
        val brand = Build.BRAND.replaceFirstChar { it.uppercase() }
        val model = Build.MODEL
        return if (model.startsWith(brand, ignoreCase = true)) model else "$brand $model"
    }

    suspend fun pairWithInvite(rawInvite: String, deviceName: String): Result<Unit> {
        val parsed = SecureCredentialStore.parseInvitePayload(rawInvite)
            .getOrElse { return Result.failure(it) }
        return registerAndSave(
            serverUrl = parsed.serverUrl,
            inviteToken = parsed.inviteToken,
            bootstrapToken = "",
            deviceName = deviceName.ifBlank { defaultDeviceName() }
        )
    }

    suspend fun pairWithBootstrap(
        serverUrl: String,
        bootstrapToken: String,
        deviceName: String
    ): Result<Unit> {
        val cleanUrl = serverUrl.trim().trimEnd('/')
        if (!cleanUrl.startsWith("http://") && !cleanUrl.startsWith("https://")) {
            return Result.failure(IllegalArgumentException("服务器地址需以 http:// 或 https:// 开头"))
        }
        if (bootstrapToken.isBlank()) {
            return Result.failure(IllegalArgumentException("请输入 Bootstrap Token"))
        }
        return registerAndSave(
            serverUrl = cleanUrl,
            inviteToken = null,
            bootstrapToken = bootstrapToken.trim(),
            deviceName = deviceName.ifBlank { defaultDeviceName() }
        )
    }

    private suspend fun registerAndSave(
        serverUrl: String,
        inviteToken: String?,
        bootstrapToken: String,
        deviceName: String
    ): Result<Unit> = runCatching {
        val tempApi = ShiguangApiClient(serverUrl, "")
        val deviceId = store.getOrCreateDeviceId()
        val arch = Build.SUPPORTED_ABIS.firstOrNull() ?: "arm64"
        val resp = tempApi.registerDevice(
            RegisterDeviceRequest(
                bootstrapToken = bootstrapToken,
                inviteToken = inviteToken,
                deviceId = deviceId,
                deviceName = deviceName,
                platform = "android",
                arch = arch
            )
        )
        val creds = PairedCredentials(
            serverUrl = serverUrl,
            deviceToken = resp.deviceToken,
            deviceId = resp.deviceId,
            deviceName = deviceName,
            serverId = resp.serverId
        )
        store.save(creds)
        activateCredentials(creds)
    }

    private fun activateCredentials(creds: PairedCredentials) {
        val api = ShiguangApiClient(creds.serverUrl, creds.deviceToken)
        _session.value = AppSessionState(credentials = creds, api = api)
        refreshHealth()
        startWsLoop(api)
    }

    fun refreshHealth() {
        val api = _session.value.api ?: return
        viewModelScope.launch {
            runCatching { api.health() }.onSuccess { h ->
                _session.value = _session.value.copy(health = h)
            }
            runCatching { api.listTasks() }.onSuccess { tasks ->
                val waiting = tasks.count {
                    it.status.equals("needs_input", ignoreCase = true) ||
                        it.status.equals("waiting_approval", ignoreCase = true)
                }
                _session.value = _session.value.copy(pendingApprovalCount = waiting)
            }
        }
    }

    fun updatePendingApprovalCount(count: Int) {
        _session.value = _session.value.copy(pendingApprovalCount = count)
    }

    private fun startWsLoop(api: ShiguangApiClient) {
        wsJob?.cancel()
        wsJob = viewModelScope.launch {
            while (true) {
                var hadError = false
                api.connectGlobalEvents()
                    .catch {
                        hadError = true
                        _session.value = _session.value.copy(wsConnected = false)
                    }
                    .collect { ev ->
                        if (ev.type == "hello") {
                            _session.value = _session.value.copy(wsConnected = true)
                        }
                        if (ev.type == "task_needs_peer" || ev.type == "task_updated") {
                            refreshHealth()
                        }
                        _wsEvents.tryEmit(ev)
                    }
                _session.value = _session.value.copy(wsConnected = false)
                delay(if (hadError) 4000L else 2500L)
            }
        }
    }

    fun unpair() {
        wsJob?.cancel()
        wsJob = null
        store.clear()
        _session.value = AppSessionState()
    }
}
