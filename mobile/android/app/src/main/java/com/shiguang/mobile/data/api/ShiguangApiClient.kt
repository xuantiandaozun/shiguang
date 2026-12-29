package com.shiguang.mobile.data.api

import com.shiguang.mobile.data.model.*
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.awaitClose
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.callbackFlow
import kotlinx.coroutines.withContext
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.decodeFromJsonElement
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okhttp3.sse.EventSource
import okhttp3.sse.EventSourceListener
import okhttp3.sse.EventSources
import java.io.IOException
import java.util.concurrent.TimeUnit

class ApiException(val statusCode: Int, message: String) : IOException(message)

class ShiguangApiClient(
    baseUrl: String,
    private val token: String
) {
    val normalizedBaseUrl: String = baseUrl.trim().trimEnd('/')

    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
        explicitNulls = false
    }

    private val http = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .readTimeout(60, TimeUnit.SECONDS)
        .writeTimeout(30, TimeUnit.SECONDS)
        .pingInterval(25, TimeUnit.SECONDS)
        .build()

    private val sseHttp = http.newBuilder()
        .connectTimeout(30, TimeUnit.SECONDS)
        .writeTimeout(60, TimeUnit.SECONDS)
        .readTimeout(0, TimeUnit.SECONDS)
        .retryOnConnectionFailure(true)
        .build()

    private val jsonMedia = "application/json; charset=utf-8".toMediaType()

    private fun apiUrl(path: String, query: Map<String, String?> = emptyMap()): String {
        val raw = "$normalizedBaseUrl/api/v1$path"
        if (query.isEmpty()) return raw
        val builder = raw.toHttpUrlOrNull()?.newBuilder()
            ?: throw IllegalArgumentException("无效的服务器地址: $raw")
        for ((k, v) in query) {
            if (v != null) builder.addQueryParameter(k, v)
        }
        return builder.build().toString()
    }

    private fun wsUrl(path: String, query: Map<String, String?> = emptyMap()): String {
        val httpBase = apiUrl(path, query)
        return when {
            httpBase.startsWith("https://") -> "wss://" + httpBase.removePrefix("https://")
            httpBase.startsWith("http://") -> "ws://" + httpBase.removePrefix("http://")
            else -> httpBase
        }
    }

    private fun Request.Builder.withAuth(): Request.Builder {
        if (token.isNotBlank()) {
            header("Authorization", "Bearer $token")
        }
        return this
    }

    private suspend inline fun <reified T> get(
        path: String,
        query: Map<String, String?> = emptyMap()
    ): T = withContext(Dispatchers.IO) {
        val req = Request.Builder()
            .url(apiUrl(path, query))
            .withAuth()
            .get()
            .build()
        executeAndDecode(req)
    }

    private suspend inline fun <reified Req, reified Res> post(
        path: String,
        body: Req,
        withAuthHeader: Boolean = true
    ): Res = withContext(Dispatchers.IO) {
        val rawBody = json.encodeToString(body).toRequestBody(jsonMedia)
        val builder = Request.Builder()
            .url(apiUrl(path))
            .post(rawBody)
        if (withAuthHeader) builder.withAuth()
        executeAndDecode(builder.build())
    }

    private suspend inline fun <reified Res> postEmpty(path: String): Res =
        withContext(Dispatchers.IO) {
            val req = Request.Builder()
                .url(apiUrl(path))
                .withAuth()
                .post("{}".toRequestBody(jsonMedia))
                .build()
            executeAndDecode(req)
        }

    private suspend fun delete(path: String) = withContext(Dispatchers.IO) {
        val req = Request.Builder()
            .url(apiUrl(path))
            .withAuth()
            .delete()
            .build()
        http.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) {
                throw parseError(resp)
            }
        }
    }

    private inline fun <reified T> executeAndDecode(request: Request): T {
        http.newCall(request).execute().use { resp ->
            val text = resp.body?.string().orEmpty()
            if (!resp.isSuccessful) {
                throw parseErrorText(resp.code, text)
            }
            return json.decodeFromString(text)
        }
    }

    private fun parseError(resp: Response): ApiException {
        return parseErrorText(resp.code, resp.body?.string().orEmpty())
    }

    private fun parseErrorText(code: Int, text: String): ApiException {
        val serverMsg = runCatching {
            json.parseToJsonElement(text).jsonObject["error"]?.jsonPrimitive?.contentOrNull
        }.getOrNull()
        val msg = serverMsg?.takeIf { it.isNotBlank() }
            ?: text.take(200).ifBlank { "请求失败 (HTTP $code)" }
        return ApiException(code, msg)
    }

    // ---- Auth & Health ----

    suspend fun health(): HealthResponse = get("/health")

    suspend fun registerDevice(req: RegisterDeviceRequest): RegisterDeviceResponse =
        post("/auth/register", req, withAuthHeader = false)

    // ---- Workspaces ----

    suspend fun listWorkspaces(): List<WorkspaceOverview> = get("/workspaces")

    // ---- Direct Chat ----

    suspend fun listChatSessions(): List<ServerChatSession> = get("/chat/sessions")

    suspend fun createChatSession(title: String? = null): ServerChatSession =
        post("/chat/sessions", CreateServerChatRequest(title))

    suspend fun deleteChatSession(sessionId: String) = delete("/chat/sessions/$sessionId")

    suspend fun loadChatMessages(sessionId: String): List<ServerChatMessage> =
        get("/chat/sessions/$sessionId/messages")

    suspend fun submitChatMessage(
        sessionId: String,
        content: String,
        modelOverride: String? = null
    ): SubmitChatResponse =
        post("/chat/sessions/$sessionId/submit", SendServerChatRequest(content, modelOverride))

    suspend fun getChatSessionState(sessionId: String): ChatSessionStateResponse =
        get("/chat/sessions/$sessionId/state")

    suspend fun stopChatSession(sessionId: String) {
        postEmpty<JsonObject>("/chat/sessions/$sessionId/stop")
    }

    suspend fun detachChatSession(sessionId: String) {
        postEmpty<JsonObject>("/chat/sessions/$sessionId/detach")
    }

    suspend fun listChatBgTasks(sessionId: String? = null): List<ActiveBgTaskDto> =
        get("/chat/bg-tasks", if (sessionId != null) mapOf("session_id" to sessionId) else emptyMap())

    suspend fun getChatBgTaskDetail(taskId: String): BgTaskDetailDto =
        get("/chat/bg-tasks/$taskId")

    suspend fun cancelChatBgTask(taskId: String) {
        postEmpty<JsonObject>("/chat/bg-tasks/$taskId/cancel")
    }

    fun subscribeChatSessionEvents(
        sessionId: String,
        afterSeq: Long
    ): Flow<SessionStreamEvent> = callbackFlow {
        val req = Request.Builder()
            .url(apiUrl("/chat/sessions/$sessionId/events", mapOf("after_seq" to afterSeq.toString())))
            .withAuth()
            .header("Accept", "text/event-stream")
            .get()
            .build()

        val factory = EventSources.createFactory(sseHttp)
        val listener = object : EventSourceListener() {
            override fun onEvent(
                eventSource: EventSource,
                id: String?,
                type: String?,
                data: String
            ) {
                val env = runCatching { json.parseToJsonElement(data).jsonObject }.getOrNull() ?: return
                val seq = env["seq"]?.jsonPrimitive?.longOrNull ?: id?.toLongOrNull() ?: 0L
                val payload = env["event"]?.jsonObject ?: return
                when (payload["type"]?.jsonPrimitive?.contentOrNull) {
                    "turn_started" -> trySend(SessionStreamEvent.TurnStarted(seq))
                    "reasoning" -> {
                        val t = payload["text"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        if (t.isNotEmpty()) trySend(SessionStreamEvent.Reasoning(seq, t))
                    }
                    "tool" -> {
                        val name = payload["name"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val status = payload["status"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val detail = payload["preview"]?.jsonPrimitive?.contentOrNull
                            ?: payload["summary"]?.jsonPrimitive?.contentOrNull
                            ?: payload["output"]?.jsonPrimitive?.contentOrNull
                            ?: ""
                        trySend(SessionStreamEvent.Tool(seq, name, status, detail))
                    }
                    "token" -> {
                        val t = payload["text"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        if (t.isNotEmpty()) trySend(SessionStreamEvent.Token(seq, t))
                    }
                    "queued_updated" -> {
                        val list = payload["queued"]?.jsonArray?.mapNotNull { el ->
                            runCatching { json.decodeFromJsonElement<QueuedUserItemDto>(el) }.getOrNull()
                        } ?: emptyList()
                        trySend(SessionStreamEvent.QueuedUpdated(seq, list))
                    }
                    "queued_absorbed" -> {
                        val dbId = payload["db_id"]?.jsonPrimitive?.longOrNull ?: 0L
                        val content = payload["content"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val isEvent = payload["event"]?.jsonPrimitive?.booleanOrNull ?: false
                        val answering = payload["answering"]?.jsonPrimitive?.booleanOrNull ?: false
                        trySend(SessionStreamEvent.QueuedAbsorbed(seq, dbId, content, isEvent, answering))
                    }
                    "turn_checkpoint" -> {
                        val dbId = payload["db_id"]?.jsonPrimitive?.longOrNull ?: 0L
                        val content = payload["content"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        trySend(SessionStreamEvent.TurnCheckpoint(seq, dbId, content))
                    }
                    "detached_to_bg" -> {
                        val taskId = payload["task_id"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val title = payload["title"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val dbId = payload["db_id"]?.jsonPrimitive?.longOrNull ?: 0L
                        val content = payload["content"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        trySend(SessionStreamEvent.DetachedToBg(seq, taskId, title, dbId, content))
                    }
                    "done" -> {
                        val dbId = payload["db_id"]?.jsonPrimitive?.longOrNull ?: 0L
                        val content = payload["content"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val fromBg = payload["from_bg_task"]?.jsonPrimitive?.contentOrNull
                        trySend(SessionStreamEvent.Done(seq, dbId, content, fromBg))
                    }
                    "cancelled" -> {
                        val dbId = payload["db_id"]?.jsonPrimitive?.longOrNull ?: 0L
                        val content = payload["content"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        trySend(SessionStreamEvent.Cancelled(seq, dbId, content))
                    }
                    "error" -> {
                        val msg = payload["message"]?.jsonPrimitive?.contentOrNull ?: "服务端返回错误"
                        trySend(SessionStreamEvent.Error(seq, msg))
                    }
                }
            }

            override fun onClosed(eventSource: EventSource) {
                trySend(SessionStreamEvent.Disconnected(0L, "closed"))
                close()
            }

            override fun onFailure(
                eventSource: EventSource,
                t: Throwable?,
                response: Response?
            ) {
                val msg = response?.let { parseError(it).message } ?: t?.message ?: "连接中断"
                trySend(SessionStreamEvent.Disconnected(0L, msg))
                close()
            }
        }
        val source = factory.newEventSource(req, listener)
        awaitClose { source.cancel() }
    }

    fun sendChatMessageStream(
        sessionId: String,
        content: String,
        modelOverride: String? = null
    ): Flow<ChatStreamEvent> = callbackFlow {
        val payload = json.encodeToString(SendServerChatRequest(content, modelOverride))
        val req = Request.Builder()
            .url(apiUrl("/chat/sessions/$sessionId/send"))
            .withAuth()
            .header("Accept", "text/event-stream")
            .post(payload.toRequestBody(jsonMedia))
            .build()

        val factory = EventSources.createFactory(sseHttp)
        val receivedDone = java.util.concurrent.atomic.AtomicBoolean(false)
        val listener = object : EventSourceListener() {
            override fun onEvent(
                eventSource: EventSource,
                id: String?,
                type: String?,
                data: String
            ) {
                val parsed = runCatching { json.parseToJsonElement(data).jsonObject }.getOrNull()
                    ?: return
                when (parsed["type"]?.jsonPrimitive?.contentOrNull) {
                    "token" -> {
                        val t = parsed["text"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        if (t.isNotEmpty()) trySend(ChatStreamEvent.Token(t))
                    }
                    "reasoning" -> {
                        val t = parsed["text"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        if (t.isNotEmpty()) trySend(ChatStreamEvent.Reasoning(t))
                    }
                    "tool" -> {
                        val name = parsed["name"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val status = parsed["status"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        val detail = parsed["preview"]?.jsonPrimitive?.contentOrNull
                            ?: parsed["summary"]?.jsonPrimitive?.contentOrNull
                            ?: parsed["output"]?.jsonPrimitive?.contentOrNull
                            ?: ""
                        trySend(ChatStreamEvent.Tool(name, status, detail))
                    }
                    "done" -> {
                        receivedDone.set(true)
                        val full = parsed["content"]?.jsonPrimitive?.contentOrNull.orEmpty()
                        trySend(ChatStreamEvent.Done(full))
                        close()
                    }
                    "error" -> {
                        receivedDone.set(true)
                        val msg = parsed["message"]?.jsonPrimitive?.contentOrNull ?: "服务端返回错误"
                        trySend(ChatStreamEvent.Error(msg))
                        close()
                    }
                }
            }

            override fun onClosed(eventSource: EventSource) {
                close()
            }

            override fun onFailure(
                eventSource: EventSource,
                t: Throwable?,
                response: Response?
            ) {
                // 正常收到 done 后服务端主动断流会触发 EOFException，忽略不误报错误
                if (receivedDone.get()) {
                    close()
                    return
                }
                val msg = response?.let { parseError(it).message }
                    ?: t?.message
                    ?: "连接中断"
                trySend(ChatStreamEvent.Error(msg))
                close()
            }
        }
        val source = factory.newEventSource(req, listener)
        awaitClose { source.cancel() }
    }

    // ---- Delegated Tasks & Approvals ----

    suspend fun listTasks(): List<ServerTaskSummary> = get("/tasks")

    suspend fun createTask(req: CreateServerTaskRequest): ServerTaskSummary =
        post("/tasks", req)

    suspend fun getTaskDetail(taskId: String): ServerTaskDetail = get("/tasks/$taskId")

    suspend fun replyTask(
        taskId: String,
        message: String,
        approveCheckpoint: Boolean? = null
    ) {
        post<ReplyServerTaskRequest, JsonObject>(
            "/tasks/$taskId/reply",
            ReplyServerTaskRequest(message = message, approveCheckpoint = approveCheckpoint)
        )
    }

    suspend fun cancelTask(taskId: String) {
        postEmpty<JsonObject>("/tasks/$taskId/cancel")
    }

    // ---- Servers / SSH / SFTP ----

    suspend fun listServers(): List<RemoteServerSummary> = get("/servers")

    suspend fun testServer(serverId: String): TestServerResponse =
        postEmpty("/servers/$serverId/test")

    suspend fun trustHostKey(serverId: String, fingerprint: String): RemoteServerSummary =
        post("/servers/$serverId/trust-host-key", TrustHostKeyRequest(fingerprint))

    suspend fun execServerCommand(
        serverId: String,
        req: SshExecRequest
    ): RemoteExecTaskOutputResponse = post("/servers/$serverId/exec", req)

    suspend fun sftpList(serverId: String, path: String = ""): SftpListResponse =
        get("/servers/$serverId/sftp/list", mapOf("path" to path))

    suspend fun sftpReadText(
        serverId: String,
        path: String,
        maxBytes: Int = 64 * 1024,
        fromTail: Boolean = true
    ): SftpReadTextResponse = get(
        "/servers/$serverId/sftp/read",
        mapOf(
            "path" to path,
            "max_bytes" to maxBytes.toString(),
            "from_tail" to fromTail.toString()
        )
    )

    fun openTerminalWebSocket(
        serverId: String,
        cols: Int,
        rows: Int,
        listener: WebSocketListener
    ): WebSocket {
        val url = wsUrl(
            "/servers/$serverId/terminal",
            mapOf("cols" to cols.toString(), "rows" to rows.toString(), "token" to token)
        )
        val req = Request.Builder().url(url).withAuth().build()
        return http.newWebSocket(req, listener)
    }

    // ---- Databases ----

    suspend fun listDatabases(): List<DatabaseProfileSummary> = get("/databases")

    suspend fun testDatabase(dbId: String): TestDatabaseResponse =
        postEmpty("/databases/$dbId/test")

    suspend fun listTables(dbId: String, database: String? = null): DbTablesResponse =
        get("/databases/$dbId/tables", if (database != null) mapOf("database" to database) else emptyMap())

    suspend fun getTableSchema(
        dbId: String,
        table: String,
        schema: String? = null
    ): DbSchemaResponse = get(
        "/databases/$dbId/schema",
        buildMap {
            put("table", table)
            if (!schema.isNullOrBlank()) put("schema", schema)
        }
    )

    suspend fun queryDatabase(dbId: String, req: DbQueryRequest): DbQueryResponse =
        post("/databases/$dbId/query", req)

    // ---- Device Relay ----

    suspend fun listRelayDevices(): RelayDevicesResponse = get("/device-relay/devices")

    suspend fun listRelayDirectory(deviceId: String, path: String): RelayDirectoryResult {
        val body = buildJsonObject { put("path", path) }
        return post("/device-relay/devices/$deviceId/directory", body)
    }

    suspend fun readRelayText(deviceId: String, path: String, maxChars: Int = 16000): String {
        val body = buildJsonObject {
            put("path", path)
            put("operation", buildJsonObject {
                put("kind", "read_text")
                put("max_chars", maxChars)
            })
        }
        val res: JsonObject = post("/device-relay/devices/$deviceId/text", body)
        return res["text"]?.jsonPrimitive?.contentOrNull
            ?: res["content"]?.jsonPrimitive?.contentOrNull
            ?: res.toString()
    }

    // ---- Schedules ----

    suspend fun listSchedules(): List<ScheduledJob> = get("/schedules")

    suspend fun runScheduleNow(jobId: String): String {
        val res: JsonObject = postEmpty("/schedules/$jobId/run")
        return res["run_id"]?.jsonPrimitive?.contentOrNull.orEmpty()
    }

    suspend fun listJobRuns(limit: Int = 40): List<JobRunRecord> =
        get("/schedules/runs", mapOf("limit" to limit.toString()))

    // ---- Android Self-Update ----

    suspend fun getLatestAndroidRelease(): AndroidReleaseInfo = get("/android/release/latest")

    suspend fun downloadAndroidApk(
        downloadPath: String,
        destFile: java.io.File,
        expectedSha256: String,
        onProgress: (Float) -> Unit
    ) = withContext(Dispatchers.IO) {
        val isExternalUrl = downloadPath.startsWith("http://") || downloadPath.startsWith("https://")
        val fullUrl = if (isExternalUrl) downloadPath else "$normalizedBaseUrl$downloadPath"
        val reqBuilder = Request.Builder().url(fullUrl).get()
        // 阿里云 OSS 预签名直链不可附带 Bearer Authorization 头
        if (!isExternalUrl) {
            reqBuilder.withAuth()
        }
        val req = reqBuilder.build()
        sseHttp.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) throw parseError(resp)
            val body = resp.body ?: throw IOException("下载响应为空")
            val total = body.contentLength()
            destFile.parentFile?.mkdirs()
            val digest = java.security.MessageDigest.getInstance("SHA-256")
            body.byteStream().use { input ->
                destFile.outputStream().use { output ->
                    val buf = ByteArray(32 * 1024)
                    var readTotal = 0L
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        output.write(buf, 0, n)
                        digest.update(buf, 0, n)
                        readTotal += n
                        if (total > 0) {
                            onProgress((readTotal.toFloat() / total.toFloat()).coerceIn(0f, 1f))
                        }
                    }
                }
            }
            val actualSha = digest.digest().joinToString("") { "%02x".format(it) }
            if (expectedSha256.isNotBlank() && !actualSha.equals(expectedSha256, ignoreCase = true)) {
                destFile.delete()
                throw IOException("安装包校验失败（SHA-256 不匹配）")
            }
            onProgress(1f)
        }
    }

    // ---- Global Events WebSocket ----

    fun connectGlobalEvents(): Flow<GlobalWsEvent> = callbackFlow {
        val req = Request.Builder()
            .url(wsUrl("/ws", mapOf("token" to token)))
            .withAuth()
            .build()
        val ws = http.newWebSocket(req, object : WebSocketListener() {
            override fun onMessage(webSocket: WebSocket, text: String) {
                val obj = runCatching { json.parseToJsonElement(text).jsonObject }.getOrNull()
                    ?: return
                val type = obj["type"]?.jsonPrimitive?.contentOrNull ?: return
                trySend(GlobalWsEvent(type, obj))
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                close(t)
            }

            override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
                close()
            }
        })
        awaitClose { ws.close(1000, "closed") }
    }
}
