package com.shiguang.mobile.ui

import android.app.Activity
import android.content.Intent
import android.speech.RecognizerIntent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowForward
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.KeyboardArrowUp
import androidx.compose.material.icons.filled.Menu
import androidx.compose.material.icons.filled.Mic
import androidx.compose.material.icons.filled.Psychology
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Warning
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.FileProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.shiguang.mobile.BuildConfig
import com.shiguang.mobile.R
import com.shiguang.mobile.data.model.*
import com.shiguang.mobile.ui.components.MarkdownText
import com.shiguang.mobile.ui.theme.StatusAmber
import com.shiguang.mobile.ui.theme.StatusGreen
import com.shiguang.mobile.ui.theme.StatusRed
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.io.File
import java.util.Locale

// 按真实时间顺序交错的 AI 输出块（思考 -> 工具 -> 思考 -> 工具 -> Markdown 正文）
private sealed class AgentBlock {
    data class Thinking(val text: String) : AgentBlock()
    data class ToolCall(val name: String, val status: String, val detail: String = "") : AgentBlock()
    data class Markdown(val text: String) : AgentBlock()
}

private data class DisplayMessage(
    val id: String,
    val isUser: Boolean,
    val workspaceTag: String? = null,
    val userText: String = "",
    val blocks: List<AgentBlock> = emptyList()
)

private fun extractGitUrl(ws: WorkspaceOverview): String? {
    val all = ws.notes + listOf(ws.summary)
    for (line in all) {
        val m = Regex("""https?://\S+\.git|git@\S+\.git""").find(line)
        if (m != null) return m.value
    }
    return null
}

private fun buildWorkspaceContextPrefix(ws: WorkspaceOverview): String {
    return buildString {
        appendLine("【已选中工作区上下文：${ws.name}】")
        if (ws.summary.isNotBlank()) appendLine("- 简介：${ws.summary}")
        if (ws.servers.isNotEmpty()) {
            appendLine("- 关联服务器：")
            ws.servers.forEach { s ->
                val name = s.serverName.ifBlank { s.serverId }
                val addr = if (s.host.isNotBlank()) "${s.host}:${s.port}" else ""
                val extra = listOfNotNull(
                    s.role.takeIf { it.isNotBlank() }?.let { "角色:$it" },
                    s.serviceName.takeIf { it.isNotBlank() }?.let { "服务:$it" },
                    s.logPath.takeIf { it.isNotBlank() }?.let { "日志:$it" },
                    s.restartCmd.takeIf { it.isNotBlank() }?.let { "重启:$it" }
                ).joinToString(", ")
                appendLine("  * $name ($addr, id=${s.serverId})${if (extra.isNotBlank()) " [$extra]" else ""}")
            }
        }
        if (ws.databases.isNotEmpty()) {
            appendLine("- 关联数据库：")
            ws.databases.forEach { d ->
                val name = d.databaseName.ifBlank { d.databaseId }
                val ro = if (d.readOnly) "只读保护" else "可读写"
                appendLine("  * $name (${d.dbType}/${d.env}, $ro, id=${d.databaseId})${if (d.note.isNotBlank()) " - ${d.note}" else ""}")
            }
        }
        val gitUrl = extractGitUrl(ws)
        if (!gitUrl.isNullOrBlank()) appendLine("- Git 仓库：$gitUrl")
        if (ws.rules.isNotEmpty()) appendLine("- 规则：${ws.rules.joinToString("；")}")
        appendLine("---")
    }
}

/** 从历史用户消息中剥离自动注入的上下文前缀，还原清爽的工作区标签 + 原话 */
private fun parseUserDisplay(raw: String): Pair<String?, String> {
    val ctxMatch = Regex("""^【已选中工作区上下文：([^】]+)】[\s\S]*?\n---\n?([\s\S]*)$""").matchEntire(raw.trim())
    if (ctxMatch != null) {
        return ctxMatch.groupValues[1].trim() to ctxMatch.groupValues[2].trim()
    }
    val shortMatch = Regex("""^【工作区：([^】]+)】([\s\S]*)$""").matchEntire(raw.trim())
    if (shortMatch != null) {
        return shortMatch.groupValues[1].trim() to shortMatch.groupValues[2].trim()
    }
    return null to raw.trim()
}

private fun isFeishuSession(session: ServerChatSession): Boolean {
    val t = session.title.lowercase()
    return t.contains("飞书") || t.contains("feishu") || t.contains("lark") || session.id.startsWith("feishu_")
}

private fun serverMsgToDisplay(
    m: ServerChatMessage,
    cachedBlocks: List<AgentBlock>? = null
): DisplayMessage {
    if (m.role == "user") {
        val (wsTag, cleanText) = parseUserDisplay(m.content)
        return DisplayMessage(
            id = "srv_${m.id}",
            isUser = true,
            workspaceTag = wsTag,
            userText = cleanText
        )
    }
    val blocks = if (!cachedBlocks.isNullOrEmpty()) {
        cachedBlocks
    } else {
        buildList {
            if (m.reasoning.isNotBlank()) add(AgentBlock.Thinking(m.reasoning.trim()))
            if (m.content.isNotBlank()) add(AgentBlock.Markdown(m.content.trim()))
        }
    }
    return DisplayMessage(
        id = "srv_${m.id}",
        isUser = false,
        blocks = blocks
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MainShell(
    appVm: AppStateViewModel,
    session: AppSessionState
) {
    val api = session.api ?: return
    val creds = session.credentials ?: return
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val drawerState = rememberDrawerState(initialValue = DrawerValue.Closed)
    val listState = rememberLazyListState()

    // 在线自更新状态
    var availableUpdate by remember { mutableStateOf<AndroidReleaseInfo?>(null) }
    var showUpdateDialog by remember { mutableStateOf(false) }
    var updateProgress by remember { mutableStateOf<Float?>(null) }
    var updateMessage by remember { mutableStateOf<String?>(null) }

    // 工作区状态
    var workspaces by remember { mutableStateOf<List<WorkspaceOverview>>(emptyList()) }
    var selectedWorkspace by remember { mutableStateOf<WorkspaceOverview?>(null) }
    var showWorkspacePicker by remember { mutableStateOf(false) }
    var showContextPreview by remember { mutableStateOf(false) }
    var wsSearchQuery by remember { mutableStateOf("") }

    // 会话与消息状态（默认打开即新对话）
    var sessions by remember { mutableStateOf<List<ServerChatSession>>(emptyList()) }
    var activeSessionId by remember { mutableStateOf<String?>(null) }
    var loadingHistory by remember { mutableStateOf(false) }
    var historyLoadError by remember { mutableStateOf<String?>(null) }
    var displayMessages by remember { mutableStateOf<List<DisplayMessage>>(emptyList()) }

    // 保留本机会话内每条助手消息的有序工具/思考块缓存（切换历史会话再回来依然保留完整顺序）
    val sessionBlocksCache = remember { mutableStateMapOf<String, MutableMap<Long, List<AgentBlock>>>() }

    // 流式输出状态（严格按时间顺序交错追加）
    var inputText by remember { mutableStateOf("") }
    var streaming by remember { mutableStateOf(false) }
    var streamingBlocks by remember { mutableStateOf<List<AgentBlock>>(emptyList()) }
    var stickToBottom by remember { mutableStateOf(true) }

    // 失败重试卡片 & 熄屏/切后台断流自动无缝恢复状态
    var failedError by remember { mutableStateOf<String?>(null) }
    var failedRetryPrompt by remember { mutableStateOf<Pair<String, WorkspaceOverview?>?>(null) }
    var recoveringSessionId by remember { mutableStateOf<String?>(null) }
    var recoveringBaselineAssistantId by remember { mutableStateOf<Long>(0L) }
    var resumeTrigger by remember { mutableIntStateOf(0) }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                resumeTrigger++
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    // 待审批任务状态
    var tasks by remember { mutableStateOf<List<ServerTaskSummary>>(emptyList()) }
    var activeApprovalTask by remember { mutableStateOf<ServerTaskDetail?>(null) }
    var approvalBusy by remember { mutableStateOf(false) }
    var showUnpairConfirm by remember { mutableStateOf(false) }

    val voiceLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { res ->
        if (res.resultCode == Activity.RESULT_OK) {
            val spoken = res.data
                ?.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS)
                ?.firstOrNull()
            if (!spoken.isNullOrBlank()) {
                inputText = if (inputText.isBlank()) spoken else "$inputText $spoken"
            }
        }
    }

    fun launchVoice() {
        val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH).apply {
            putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
            putExtra(RecognizerIntent.EXTRA_LANGUAGE, Locale.CHINA.toLanguageTag())
            putExtra(RecognizerIntent.EXTRA_PROMPT, "直接说出项目问题")
        }
        runCatching { voiceLauncher.launch(intent) }
            .onFailure { failedError = "当前设备未安装系统语音识别，请使用输入法自带语音" }
    }

    fun checkForUpdate(manual: Boolean = false) {
        scope.launch {
            if (manual) updateMessage = "正在检查更新..."
            runCatching { api.getLatestAndroidRelease() }
                .onSuccess { info ->
                    if (info.available && info.versionCode > BuildConfig.VERSION_CODE) {
                        availableUpdate = info
                        showUpdateDialog = true
                        updateMessage = null
                    } else if (manual) {
                        updateMessage = "当前已是最新版本 (v${BuildConfig.VERSION_NAME})"
                    }
                }
                .onFailure {
                    if (manual) updateMessage = "检查更新失败：${it.message ?: "请确认服务端已升级"}"
                }
        }
    }

    fun downloadAndInstallUpdate(info: AndroidReleaseInfo) {
        scope.launch {
            updateProgress = 0f
            updateMessage = null
            val apkFile = File(File(context.cacheDir, "apk_updates"), info.filename.ifBlank { "update.apk" })
            runCatching {
                api.downloadAndroidApk(
                    downloadPath = info.downloadPath.ifBlank { "/api/v1/android/release/download?version_code=${info.versionCode}" },
                    destFile = apkFile,
                    expectedSha256 = info.sha256,
                    onProgress = { p -> updateProgress = p }
                )
            }.onSuccess {
                updateProgress = null
                showUpdateDialog = false
                val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", apkFile)
                val installIntent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                runCatching { context.startActivity(installIntent) }
                    .onFailure { failedError = "无法拉起系统安装器：${it.message}" }
            }.onFailure { e ->
                updateProgress = null
                updateMessage = e.message ?: "下载更新失败"
            }
        }
    }

    suspend fun refreshMetadata() {
        runCatching { api.listWorkspaces() }.onSuccess { workspaces = it }
        runCatching { api.listChatSessions() }.onSuccess { list ->
            sessions = list.filterNot(::isFeishuSession)
        }
        runCatching { api.listTasks() }.onSuccess { list ->
            tasks = list
            val waiting = list.count {
                it.status.equals("needs_input", true) || it.status.equals("waiting_approval", true)
            }
            appVm.updatePendingApprovalCount(waiting)
            activeApprovalTask?.task?.id?.let { id ->
                runCatching { api.getTaskDetail(id) }.onSuccess { activeApprovalTask = it }
            }
        }
    }

    /** 显式加载历史会话消息（每次点击强制拉取并清晰回显，失败不静默吞掉） */
    fun openHistorySession(sid: String) {
        if (streaming) return
        activeApprovalTask = null
        activeSessionId = sid
        failedError = null
        failedRetryPrompt = null
        historyLoadError = null
        loadingHistory = true
        scope.launch {
            runCatching { api.loadChatMessages(sid) }
                .onSuccess { list ->
                    val cacheForSession = sessionBlocksCache[sid]
                    displayMessages = list.map { m ->
                        serverMsgToDisplay(m, cacheForSession?.get(m.id))
                    }
                    stickToBottom = true
                    // 如果会话里曾注入过工作区，自动帮用户恢复选中该工作区
                    val lastWsName = displayMessages.lastOrNull { it.isUser && !it.workspaceTag.isNullOrBlank() }?.workspaceTag
                    if (!lastWsName.isNullOrBlank()) {
                        workspaces.find { it.name == lastWsName }?.let { selectedWorkspace = it }
                    }
                }
                .onFailure { e ->
                    historyLoadError = e.message ?: "加载历史记录失败"
                    displayMessages = emptyList()
                }
            loadingHistory = false
        }
    }

    LaunchedEffect(api) {
        refreshMetadata()
        checkForUpdate(manual = false)
    }

    LaunchedEffect(Unit) {
        appVm.wsEvents.collect { ev ->
            if (ev.type == "task_updated" || ev.type == "task_needs_peer" || ev.type == "sync_dirty") {
                refreshMetadata()
            }
        }
    }

    // 监听用户滚动位置：在底部时自动贴底跟随；用户手动上滑看前文时不强行拉回
    LaunchedEffect(listState.isScrollInProgress) {
        if (!listState.isScrollInProgress) {
            stickToBottom = !listState.canScrollForward
        }
    }

    // 滚动到最后一条消息的最底部（使用大 offset，防止长消息被弹回顶部第一行）
    val streamContentSignal = remember(streamingBlocks) {
        streamingBlocks.sumOf {
            when (it) {
                is AgentBlock.Thinking -> it.text.length
                is AgentBlock.ToolCall -> it.name.length + it.status.length + it.detail.length
                is AgentBlock.Markdown -> it.text.length
            }
        }
    }
    // 亮屏/切回前台或 SSE 断流后，自动轮询拉回服务端后台已完成的 AI 回复（无额外提示卡片，无缝续上）
    LaunchedEffect(recoveringSessionId, resumeTrigger) {
        val sid = recoveringSessionId ?: return@LaunchedEffect
        val deadline = System.currentTimeMillis() + 120_000L
        while (recoveringSessionId == sid && System.currentTimeMillis() < deadline) {
            val latest = runCatching { api.loadChatMessages(sid) }.getOrNull()
            if (!latest.isNullOrEmpty()) {
                val lastAssistant = latest.lastOrNull { it.role != "user" }
                if (lastAssistant != null && lastAssistant.id > recoveringBaselineAssistantId) {
                    val cacheForSession = sessionBlocksCache[sid]
                    displayMessages = latest.map { m ->
                        serverMsgToDisplay(m, cacheForSession?.get(m.id))
                    }
                    stickToBottom = true
                    recoveringSessionId = null
                    streamingBlocks = emptyList()
                    failedError = null
                    failedRetryPrompt = null
                    refreshMetadata()
                    return@LaunchedEffect
                }
            }
            delay(2000L)
        }
        if (recoveringSessionId == sid) {
            recoveringSessionId = null
            streamingBlocks = emptyList()
            failedError = "连接超时，点击下方重试或重新打开该对话查看结果"
        }
    }

    val isGenerating = streaming || recoveringSessionId != null

    LaunchedEffect(displayMessages.size, isGenerating, streamingBlocks.size, streamContentSignal, failedError) {
        val totalItems = displayMessages.size +
            (if (isGenerating) 1 else 0) +
            (if (failedError != null) 1 else 0)
        if (totalItems > 0 && stickToBottom) {
            listState.scrollToItem(index = totalItems - 1, scrollOffset = Int.MAX_VALUE)
        }
    }

    fun startNewChat() {
        if (streaming) return
        activeApprovalTask = null
        activeSessionId = null
        displayMessages = emptyList()
        streamingBlocks = emptyList()
        failedError = null
        failedRetryPrompt = null
        historyLoadError = null
    }

    fun appendReasoning(chunk: String) {
        val cur = streamingBlocks.toMutableList()
        val last = cur.lastOrNull()
        if (last is AgentBlock.Thinking) {
            cur[cur.lastIndex] = last.copy(text = last.text + chunk)
        } else {
            cur.add(AgentBlock.Thinking(chunk))
        }
        streamingBlocks = cur
    }

    fun appendTool(name: String, status: String, detail: String) {
        val cur = streamingBlocks.toMutableList()
        val idx = cur.indexOfLast { it is AgentBlock.ToolCall && it.name == name && it.status != "done" }
        if (idx >= 0 && status == "done") {
            val prev = cur[idx] as AgentBlock.ToolCall
            cur[idx] = prev.copy(status = "done", detail = detail.ifBlank { prev.detail })
        } else {
            cur.add(AgentBlock.ToolCall(name = name, status = status.ifBlank { "running" }, detail = detail))
        }
        streamingBlocks = cur
    }

    fun appendToken(chunk: String) {
        val cur = streamingBlocks.toMutableList()
        val last = cur.lastOrNull()
        if (last is AgentBlock.Markdown) {
            cur[cur.lastIndex] = last.copy(text = last.text + chunk)
        } else {
            cur.add(AgentBlock.Markdown(chunk))
        }
        streamingBlocks = cur
    }

    fun sendChat(customText: String? = null, overrideWs: WorkspaceOverview? = null) {
        val ws = overrideWs ?: selectedWorkspace
        if (overrideWs != null) selectedWorkspace = overrideWs
        val userRaw = (customText ?: inputText).trim()
        if (userRaw.isEmpty() || streaming) return
        if (customText == null) inputText = ""
        activeApprovalTask = null
        failedError = null
        failedRetryPrompt = null
        historyLoadError = null
        stickToBottom = true

        val isFirstTurnInSession = activeSessionId == null || displayMessages.isEmpty()
        val payloadToServer = if (ws != null && isFirstTurnInSession) {
            buildWorkspaceContextPrefix(ws) + userRaw
        } else if (ws != null) {
            "【工作区：${ws.name}】$userRaw"
        } else {
            userRaw
        }

        scope.launch {
            streaming = true
            streamingBlocks = emptyList()
            var streamErr: String? = null
            var finalDoneContent = ""

            try {
        val sid = activeSessionId ?: api.createChatSession(
                    ws?.let { "${it.name} · ${userRaw.take(12)}" } ?: userRaw.take(18)
                ).also {
                    activeSessionId = it.id
                    runCatching { api.listChatSessions() }.onSuccess { list ->
                        sessions = list.filterNot(::isFeishuSession)
                    }
                }.id

                val baselineAssistantId = runCatching { api.loadChatMessages(sid) }
                    .getOrNull()
                    ?.lastOrNull { it.role != "user" }
                    ?.id ?: 0L

                displayMessages = displayMessages + DisplayMessage(
                    id = "local_u_${System.currentTimeMillis()}",
                    isUser = true,
                    workspaceTag = ws?.name,
                    userText = userRaw
                )

                api.sendChatMessageStream(sid, payloadToServer).collect { ev ->
                    when (ev) {
                        is ChatStreamEvent.Reasoning -> appendReasoning(ev.text)
                        is ChatStreamEvent.Tool -> appendTool(ev.name, ev.status, ev.detail)
                        is ChatStreamEvent.Token -> appendToken(ev.text)
                        is ChatStreamEvent.Done -> {
                            finalDoneContent = ev.content
                        }
                        is ChatStreamEvent.Error -> {
                            streamErr = ev.message
                        }
                    }
                }

                if (streamErr != null) {
                    // 熄屏/切后台导致的网络断流：服务端 AI 仍在后台继续执行并落库，自动进入无缝恢复轮询！
                    val isClientAbortOrNetwork = !streamErr!!.contains("HTTP 4")
                    if (isClientAbortOrNetwork) {
                        recoveringBaselineAssistantId = baselineAssistantId
                        recoveringSessionId = sid
                        failedRetryPrompt = userRaw to ws
                    } else {
                        failedError = streamErr
                        failedRetryPrompt = userRaw to ws
                    }
                } else {
                    // 如果服务端仅在 done 中返回完整正文且未推 token，补一个 Markdown 块
                    val finalBlocks = if (streamingBlocks.none { it is AgentBlock.Markdown } && finalDoneContent.isNotBlank()) {
                        streamingBlocks + AgentBlock.Markdown(finalDoneContent)
                    } else {
                        streamingBlocks
                    }
                    // 同步拉取服务端持久化的消息 ID，同时把本轮有序块挂到对应助手消息 ID 上
                    val latestList = runCatching { api.loadChatMessages(sid) }.getOrNull()
                    if (!latestList.isNullOrEmpty()) {
                        val lastAssistant = latestList.lastOrNull { it.role != "user" }
                        if (lastAssistant != null && finalBlocks.isNotEmpty()) {
                            val map = sessionBlocksCache.getOrPut(sid) { mutableMapOf() }
                            map[lastAssistant.id] = finalBlocks
                        }
                        val cacheForSession = sessionBlocksCache[sid]
                        displayMessages = latestList.map { m ->
                            serverMsgToDisplay(m, cacheForSession?.get(m.id))
                        }
                    } else if (finalBlocks.isNotEmpty()) {
                        displayMessages = displayMessages + DisplayMessage(
                            id = "local_a_${System.currentTimeMillis()}",
                            isUser = false,
                            blocks = finalBlocks
                        )
                    }
                    refreshMetadata()
                }
            } catch (e: Throwable) {
                failedError = e.message ?: "请求失败，请检查网络或服务端状态"
                failedRetryPrompt = userRaw to ws
            } finally {
                streaming = false
                if (recoveringSessionId == null) {
                    streamingBlocks = emptyList()
                }
            }
        }
    }

    val pendingApprovalTasks = tasks.filter {
        it.status.equals("needs_input", true) || it.status.equals("waiting_approval", true)
    }

    ModalNavigationDrawer(
        drawerState = drawerState,
        drawerContent = {
            ModalDrawerSheet(modifier = Modifier.width(304.dp)) {
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(horizontal = 14.dp, vertical = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp)
                        ) {
                            Image(
                                painter = painterResource(id = R.drawable.shiguang_logo),
                                contentDescription = "拾光",
                                contentScale = ContentScale.Crop,
                                modifier = Modifier
                                    .size(30.dp)
                                    .clip(RoundedCornerShape(8.dp))
                            )
                            Text(
                                text = "拾光 AI",
                                style = MaterialTheme.typography.titleMedium,
                                fontWeight = FontWeight.Bold
                            )
                        }
                        IconButton(onClick = { scope.launch { refreshMetadata(); appVm.refreshHealth() } }) {
                            Icon(Icons.Default.Refresh, contentDescription = "刷新", modifier = Modifier.size(20.dp))
                        }
                    }

                    FilledTonalButton(
                        onClick = {
                            startNewChat()
                            scope.launch { drawerState.close() }
                        },
                        modifier = Modifier.fillMaxWidth(),
                        shape = RoundedCornerShape(14.dp)
                    ) {
                        Icon(Icons.Default.Add, null, modifier = Modifier.size(18.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("开启新对话")
                    }

                    if (pendingApprovalTasks.isNotEmpty()) {
                        Text(
                            text = "待审批操作 (${pendingApprovalTasks.size})",
                            style = MaterialTheme.typography.labelMedium,
                            color = StatusAmber,
                            fontWeight = FontWeight.SemiBold,
                            modifier = Modifier.padding(top = 4.dp)
                        )
                        pendingApprovalTasks.forEach { t ->
                            Surface(
                                onClick = {
                                    scope.launch {
                                        runCatching { api.getTaskDetail(t.id) }
                                            .onSuccess { activeApprovalTask = it }
                                        drawerState.close()
                                    }
                                },
                                shape = RoundedCornerShape(12.dp),
                                color = MaterialTheme.colorScheme.errorContainer.copy(alpha = 0.55f),
                                modifier = Modifier.fillMaxWidth()
                            ) {
                                Column(modifier = Modifier.padding(10.dp)) {
                                    Text(
                                        text = "⚠ ${t.title.ifBlank { t.goal.take(24) }}",
                                        style = MaterialTheme.typography.bodySmall,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis
                                    )
                                    Text(
                                        text = t.question ?: "等待你确认执行",
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onErrorContainer,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis
                                    )
                                }
                            }
                        }
                    }

                    Text(
                        text = "最近对话",
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(top = 4.dp)
                    )

                    LazyColumn(
                        modifier = Modifier.weight(1f),
                        verticalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        if (sessions.isEmpty()) {
                            item {
                                Text(
                                    text = "暂无历史对话",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.padding(8.dp)
                                )
                            }
                        }
                        items(sessions, key = { it.id }) { s ->
                            val selected = activeApprovalTask == null && activeSessionId == s.id
                            Surface(
                                onClick = {
                                    openHistorySession(s.id)
                                    scope.launch { drawerState.close() }
                                },
                                shape = RoundedCornerShape(12.dp),
                                color = if (selected) {
                                    MaterialTheme.colorScheme.primaryContainer
                                } else {
                                    MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.55f)
                                },
                                modifier = Modifier.fillMaxWidth()
                            ) {
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(horizontal = 12.dp, vertical = 10.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.SpaceBetween
                                ) {
                                    Column(modifier = Modifier.weight(1f)) {
                                        Text(
                                            text = s.title.ifBlank { "未命名对话" },
                                            style = MaterialTheme.typography.bodyMedium,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis
                                        )
                                        if (s.msgCount > 0) {
                                            Text(
                                                text = "${s.msgCount} 条消息",
                                                style = MaterialTheme.typography.labelSmall,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant
                                            )
                                        }
                                    }
                                    IconButton(
                                        onClick = {
                                            scope.launch {
                                                runCatching { api.deleteChatSession(s.id) }
                                                sessionBlocksCache.remove(s.id)
                                                if (activeSessionId == s.id) startNewChat()
                                                refreshMetadata()
                                            }
                                        },
                                        modifier = Modifier.size(28.dp)
                                    ) {
                                        Icon(
                                            Icons.Default.Delete,
                                            contentDescription = "删除",
                                            modifier = Modifier.size(16.dp),
                                            tint = MaterialTheme.colorScheme.onSurfaceVariant
                                        )
                                    }
                                }
                            }
                        }
                    }

                    HorizontalDivider()
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            modifier = Modifier.weight(1f)
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(8.dp)
                                    .clip(CircleShape)
                                    .background(if (session.wsConnected) StatusGreen else StatusAmber)
                            )
                            Column {
                                Text(
                                    text = creds.serverUrl.removePrefix("http://").removePrefix("https://"),
                                    style = MaterialTheme.typography.labelSmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                                val rss = session.health?.memoryRssKb?.let { "${it / 1024} MB" }
                                Text(
                                    text = "v${BuildConfig.VERSION_NAME} · 工作区 ${workspaces.size}" + if (rss != null) " · $rss" else "",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant
                                )
                                if (!updateMessage.isNullOrBlank()) {
                                    Text(
                                        text = updateMessage!!,
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.primary
                                    )
                                }
                            }
                        }
                        Row {
                            TextButton(onClick = { checkForUpdate(manual = true) }) {
                                Text("更新", color = MaterialTheme.colorScheme.primary)
                            }
                            TextButton(onClick = { showUnpairConfirm = true }) {
                                Text("重绑", color = MaterialTheme.colorScheme.error)
                            }
                        }
                    }
                }
            }
        }
    ) {
        Scaffold(
            topBar = {
                CenterAlignedTopAppBar(
                    navigationIcon = {
                        IconButton(onClick = { scope.launch { drawerState.open() } }) {
                            BadgedBox(
                                badge = {
                                    if (pendingApprovalTasks.isNotEmpty()) {
                                        Badge { Text(pendingApprovalTasks.size.toString()) }
                                    }
                                }
                            ) {
                                Icon(Icons.Default.Menu, contentDescription = "菜单")
                            }
                        }
                    },
                    title = {
                        Column(horizontalAlignment = Alignment.CenterHorizontally) {
                            val titleText = when {
                                activeApprovalTask != null -> activeApprovalTask!!.task.title.ifBlank { "待审批操作" }
                                activeSessionId != null -> sessions.find { it.id == activeSessionId }?.title?.ifBlank { "对话" } ?: "对话"
                                else -> "新对话"
                            }
                            Text(
                                text = titleText,
                                style = MaterialTheme.typography.titleMedium,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis
                            )
                            Text(
                                text = selectedWorkspace?.let { "工作区：${it.name}（上下文已注入）" }
                                    ?: if (session.wsConnected) "云端在线 · 点击左下 ＋ 选工作区" else "连接中...",
                                style = MaterialTheme.typography.labelSmall,
                                color = if (selectedWorkspace != null) {
                                    MaterialTheme.colorScheme.primary
                                } else {
                                    MaterialTheme.colorScheme.onSurfaceVariant
                                },
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis
                            )
                        }
                    },
                    actions = {
                        IconButton(onClick = { startNewChat() }) {
                            Icon(Icons.Default.Add, contentDescription = "新对话")
                        }
                    }
                )
            }
        ) { innerPadding ->
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(innerPadding)
                    .imePadding()
            ) {
                if (activeApprovalTask != null) {
                    InlineApprovalTaskView(
                        detail = activeApprovalTask!!,
                        busy = approvalBusy,
                        onApprove = { approve ->
                            val tid = activeApprovalTask!!.task.id
                            scope.launch {
                                approvalBusy = true
                                val msg = if (approve) "同意执行，请执行并复查结果" else "拒绝该操作，请给出更安全方案"
                                runCatching { api.replyTask(tid, msg, approve) }
                                refreshMetadata()
                                approvalBusy = false
                            }
                        },
                        onBackToChat = { activeApprovalTask = null },
                        modifier = Modifier.weight(1f)
                    )
                } else if (loadingHistory) {
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth(),
                        contentAlignment = Alignment.Center
                    ) {
                        Column(
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(10.dp)
                        ) {
                            CircularProgressIndicator(strokeWidth = 2.5.dp, modifier = Modifier.size(28.dp))
                            Text(
                                text = "正在加载历史对话...",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant
                            )
                        }
                    }
                } else if (!historyLoadError.isNullOrBlank()) {
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth()
                            .padding(24.dp),
                        contentAlignment = Alignment.Center
                    ) {
                        Column(
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(10.dp)
                        ) {
                            Text(
                                text = "加载历史记录失败：${historyLoadError}",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.error,
                                textAlign = TextAlign.Center
                            )
                            Button(onClick = { activeSessionId?.let(::openHistorySession) }) {
                                Text("重新加载")
                            }
                        }
                    }
                } else if (displayMessages.isEmpty() && !streaming && failedError == null) {
                    // 极简豆包风欢迎页
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth()
                            .padding(horizontal = 20.dp),
                        contentAlignment = Alignment.Center
                    ) {
                        Column(
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(12.dp)
                        ) {
                            Image(
                                painter = painterResource(id = R.drawable.shiguang_logo),
                                contentDescription = "拾光 Logo",
                                contentScale = ContentScale.Crop,
                                modifier = Modifier
                                    .size(68.dp)
                                    .clip(RoundedCornerShape(20.dp))
                            )
                            Text(
                                text = "有什么需要排查的？",
                                style = MaterialTheme.typography.titleLarge,
                                fontWeight = FontWeight.Bold
                            )
                            Text(
                                text = "点击输入框左侧 ＋ 选择公司工作区，直接说出问题，AI 自动去对应服务器和数据库帮你查清楚。",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                textAlign = TextAlign.Center
                            )
                            Spacer(Modifier.height(4.dp))

                            val suggestions = remember(workspaces) {
                                val linked = workspaces.filter { it.servers.isNotEmpty() }.take(3)
                                if (linked.isNotEmpty()) {
                                    linked.map { ws ->
                                        ws to "${ws.name}出问题了，帮我去服务器看看磁盘、日志和数据库有没有异常"
                                    }
                                } else {
                                    listOf(
                                        null to "检查当前所有工作区关联服务器的运行状态",
                                        null to "帮我查看最近一次异常报错并分析原因"
                                    )
                                }
                            }
                            suggestions.forEach { (ws, prompt) ->
                                Surface(
                                    onClick = { sendChat(customText = prompt, overrideWs = ws) },
                                    shape = RoundedCornerShape(14.dp),
                                    border = BorderStroke(1.dp, MaterialTheme.colorScheme.outline.copy(alpha = 0.35f)),
                                    color = MaterialTheme.colorScheme.surface,
                                    modifier = Modifier.fillMaxWidth()
                                ) {
                                    Row(
                                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.SpaceBetween
                                    ) {
                                        Text(
                                            text = prompt,
                                            style = MaterialTheme.typography.bodySmall,
                                            maxLines = 2,
                                            overflow = TextOverflow.Ellipsis,
                                            modifier = Modifier.weight(1f)
                                        )
                                        Spacer(Modifier.width(8.dp))
                                        Icon(
                                            Icons.AutoMirrored.Filled.ArrowForward,
                                            contentDescription = null,
                                            modifier = Modifier.size(16.dp),
                                            tint = MaterialTheme.colorScheme.onSurfaceVariant
                                        )
                                    }
                                }
                            }
                        }
                    }
                } else {
                    LazyColumn(
                        state = listState,
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth()
                            .padding(horizontal = 14.dp),
                        verticalArrangement = Arrangement.spacedBy(16.dp),
                        contentPadding = PaddingValues(vertical = 12.dp)
                    ) {
                        items(displayMessages, key = { it.id }) { msg ->
                            if (msg.isUser) {
                                UserMessageItem(msg.workspaceTag, msg.userText)
                            } else {
                                AssistantTurnItem(blocks = msg.blocks, isStreaming = false)
                            }
                        }
                        if (streaming || recoveringSessionId != null) {
                            item(key = "streaming_turn") {
                                AssistantTurnItem(
                                    blocks = streamingBlocks,
                                    isStreaming = true
                                )
                            }
                        }
                        if (!failedError.isNullOrBlank()) {
                            item(key = "error_card") {
                                HttpErrorRetryCard(
                                    errorText = failedError!!,
                                    onRetry = failedRetryPrompt?.let { (text, ws) ->
                                        { sendChat(customText = text, overrideWs = ws) }
                                    }
                                )
                            }
                        }
                    }
                }

                // 底部极简输入区
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    selectedWorkspace?.let { ws ->
                        val srvText = if (ws.servers.isNotEmpty()) {
                            val first = ws.servers.first().serverName.ifBlank { ws.servers.first().serverId }
                            if (ws.servers.size > 1) "$first +${ws.servers.size - 1}" else first
                        } else "无服务器"
                        val dbText = if (ws.databases.isNotEmpty()) " · ${ws.databases.size}库" else ""
                        val gitText = if (extractGitUrl(ws) != null) " · Git" else ""

                        Surface(
                            shape = RoundedCornerShape(12.dp),
                            color = MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.7f),
                            border = BorderStroke(1.dp, MaterialTheme.colorScheme.primary.copy(alpha = 0.25f)),
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable { showContextPreview = true }
                                    .padding(horizontal = 12.dp, vertical = 7.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween
                            ) {
                                Text(
                                    text = "已注入「${ws.name}」· $srvText$dbText$gitText  查看›",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onPrimaryContainer,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f)
                                )
                                Icon(
                                    Icons.Default.Close,
                                    contentDescription = "取消工作区",
                                    modifier = Modifier
                                        .size(16.dp)
                                        .clickable { selectedWorkspace = null },
                                    tint = MaterialTheme.colorScheme.onPrimaryContainer
                                )
                            }
                        }
                    }

                    Surface(
                        shape = RoundedCornerShape(28.dp),
                        color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.75f),
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 6.dp, vertical = 5.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp)
                        ) {
                            Surface(
                                onClick = {
                                    wsSearchQuery = ""
                                    showWorkspacePicker = true
                                    scope.launch {
                                        runCatching { api.listWorkspaces() }.onSuccess { workspaces = it }
                                    }
                                },
                                shape = CircleShape,
                                color = if (selectedWorkspace != null) {
                                    MaterialTheme.colorScheme.primaryContainer
                                } else {
                                    MaterialTheme.colorScheme.surface
                                },
                                border = BorderStroke(
                                    1.dp,
                                    if (selectedWorkspace != null) MaterialTheme.colorScheme.primary
                                    else MaterialTheme.colorScheme.outline.copy(alpha = 0.35f)
                                ),
                                modifier = Modifier.size(38.dp)
                            ) {
                                Box(contentAlignment = Alignment.Center) {
                                    Icon(
                                        Icons.Default.Add,
                                        contentDescription = "选择工作区",
                                        tint = if (selectedWorkspace != null) MaterialTheme.colorScheme.primary
                                        else MaterialTheme.colorScheme.onSurface,
                                        modifier = Modifier.size(20.dp)
                                    )
                                }
                            }

                            TextField(
                                value = inputText,
                                onValueChange = { inputText = it },
                                placeholder = {
                                    Text(
                                        text = selectedWorkspace?.let { "向「${it.name}」提问..." }
                                            ?: "点左侧 ＋ 选择工作区，说出问题...",
                                        style = MaterialTheme.typography.bodyMedium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis
                                    )
                                },
                                maxLines = 4,
                                colors = TextFieldDefaults.colors(
                                    focusedContainerColor = Color.Transparent,
                                    unfocusedContainerColor = Color.Transparent,
                                    focusedIndicatorColor = Color.Transparent,
                                    unfocusedIndicatorColor = Color.Transparent
                                ),
                                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                                keyboardActions = KeyboardActions(onSend = { sendChat() }),
                                modifier = Modifier.weight(1f)
                            )

                            IconButton(
                                onClick = { launchVoice() },
                                enabled = !streaming,
                                modifier = Modifier.size(38.dp)
                            ) {
                                Icon(Icons.Default.Mic, contentDescription = "语音输入", modifier = Modifier.size(20.dp))
                            }

                            FilledIconButton(
                                onClick = { sendChat() },
                                enabled = !streaming && inputText.isNotBlank(),
                                modifier = Modifier.size(38.dp)
                            ) {
                                Icon(
                                    Icons.AutoMirrored.Filled.Send,
                                    contentDescription = "发送",
                                    modifier = Modifier.size(18.dp)
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    // 工作区选择半屏弹窗
    if (showWorkspacePicker) {
        ModalBottomSheet(onDismissRequest = { showWorkspacePicker = false }) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp)
                    .padding(bottom = 24.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp)
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = "选择工作区 (${workspaces.size})",
                        style = MaterialTheme.typography.titleMedium,
                        fontWeight = FontWeight.Bold
                    )
                    if (selectedWorkspace != null) {
                        TextButton(onClick = {
                            selectedWorkspace = null
                            showWorkspacePicker = false
                        }) { Text("清除已选") }
                    }
                }

                OutlinedTextField(
                    value = wsSearchQuery,
                    onValueChange = { wsSearchQuery = it },
                    placeholder = { Text("搜索工作区或服务器名，如：新超阳、长虹...") },
                    leadingIcon = { Icon(Icons.Default.Search, null, modifier = Modifier.size(18.dp)) },
                    singleLine = true,
                    shape = RoundedCornerShape(14.dp),
                    modifier = Modifier.fillMaxWidth()
                )

                val filtered = workspaces.filter { ws ->
                    wsSearchQuery.isBlank() ||
                        ws.name.contains(wsSearchQuery, ignoreCase = true) ||
                        ws.aliases.any { it.contains(wsSearchQuery, ignoreCase = true) } ||
                        ws.servers.any { it.serverName.contains(wsSearchQuery, ignoreCase = true) }
                }

                if (filtered.isEmpty()) {
                    Text(
                        text = if (workspaces.isEmpty()) {
                            "云端暂无工作区，请在桌面端「云端模式」点击一次「立即同步」。"
                        } else {
                            "未找到匹配的工作区"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(vertical = 20.dp)
                    )
                } else {
                    LazyColumn(
                        modifier = Modifier.heightIn(max = 420.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp)
                    ) {
                        items(filtered, key = { it.name }) { ws ->
                            val isSelected = selectedWorkspace?.name == ws.name
                            val gitUrl = extractGitUrl(ws)
                            Surface(
                                onClick = {
                                    selectedWorkspace = ws
                                    showWorkspacePicker = false
                                },
                                shape = RoundedCornerShape(14.dp),
                                color = if (isSelected) {
                                    MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.65f)
                                } else {
                                    MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f)
                                },
                                border = if (isSelected) {
                                    BorderStroke(1.dp, MaterialTheme.colorScheme.primary)
                                } else null,
                                modifier = Modifier.fillMaxWidth()
                            ) {
                                Column(
                                    modifier = Modifier.padding(12.dp),
                                    verticalArrangement = Arrangement.spacedBy(4.dp)
                                ) {
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                        verticalAlignment = Alignment.CenterVertically
                                    ) {
                                        Text(
                                            text = ws.name,
                                            style = MaterialTheme.typography.titleSmall,
                                            fontWeight = FontWeight.SemiBold
                                        )
                                        if (isSelected) {
                                            Text(
                                                text = "✓ 已选中",
                                                style = MaterialTheme.typography.labelSmall,
                                                color = MaterialTheme.colorScheme.primary,
                                                fontWeight = FontWeight.SemiBold
                                            )
                                        }
                                    }
                                    val meta = buildList {
                                        if (ws.servers.isNotEmpty()) {
                                            add("服务器: " + ws.servers.joinToString("、") { it.serverName.ifBlank { it.serverId } })
                                        }
                                        if (ws.databases.isNotEmpty()) {
                                            add("数据库: ${ws.databases.size}个")
                                        }
                                        if (!gitUrl.isNullOrBlank()) {
                                            add("含 Git")
                                        }
                                    }.joinToString("  |  ")
                                    if (meta.isNotBlank()) {
                                        Text(
                                            text = meta,
                                            style = MaterialTheme.typography.labelSmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            maxLines = 2,
                                            overflow = TextOverflow.Ellipsis
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if (showContextPreview && selectedWorkspace != null) {
        val ws = selectedWorkspace!!
        AlertDialog(
            onDismissRequest = { showContextPreview = false },
            title = { Text("已注入上下文 · ${ws.name}") },
            text = {
                Text(
                    text = buildWorkspaceContextPrefix(ws),
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace
                )
            },
            confirmButton = {
                TextButton(onClick = { showContextPreview = false }) { Text("知道了") }
            }
        )
    }

    if (showUpdateDialog && availableUpdate != null) {
        val info = availableUpdate!!
        AlertDialog(
            onDismissRequest = { if (!info.forceUpdate && updateProgress == null) showUpdateDialog = false },
            title = { Text("发现新版本 v${info.versionName}") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = info.notes.ifBlank { "服务端已发布新的拾光手机端安装包（build ${info.versionCode}，${info.size / 1024 / 1024} MB）。" },
                        style = MaterialTheme.typography.bodySmall
                    )
                    if (updateProgress != null) {
                        LinearProgressIndicator(
                            progress = { updateProgress!! },
                            modifier = Modifier.fillMaxWidth()
                        )
                        Text(
                            text = "下载中 ${(updateProgress!! * 100).toInt()}%...",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.primary
                        )
                    }
                    if (!updateMessage.isNullOrBlank()) {
                        Text(
                            text = updateMessage!!,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error
                        )
                    }
                }
            },
            confirmButton = {
                Button(
                    enabled = updateProgress == null,
                    onClick = { downloadAndInstallUpdate(info) }
                ) { Text(if (updateProgress != null) "下载中..." else "立即更新") }
            },
            dismissButton = {
                if (!info.forceUpdate) {
                    TextButton(
                        enabled = updateProgress == null,
                        onClick = { showUpdateDialog = false }
                    ) { Text("稍后") }
                }
            }
        )
    }

    if (showUnpairConfirm) {
        AlertDialog(
            onDismissRequest = { showUnpairConfirm = false },
            title = { Text("退出当前绑定") },
            text = { Text("将清除本机加密保存的设备凭证，随后可重新扫码绑定服务端。") },
            confirmButton = {
                Button(
                    colors = ButtonDefaults.buttonColors(containerColor = MaterialTheme.colorScheme.error),
                    onClick = {
                        showUnpairConfirm = false
                        appVm.unpair()
                    }
                ) { Text("确认退出") }
            },
            dismissButton = {
                TextButton(onClick = { showUnpairConfirm = false }) { Text("取消") }
            }
        )
    }
}

@Composable
private fun UserMessageItem(workspaceTag: String?, text: String) {
    Column(
        modifier = Modifier.fillMaxWidth(),
        horizontalAlignment = Alignment.End,
        verticalArrangement = Arrangement.spacedBy(4.dp)
    ) {
        if (!workspaceTag.isNullOrBlank()) {
            Surface(
                shape = RoundedCornerShape(999.dp),
                color = MaterialTheme.colorScheme.primaryContainer.copy(alpha = 0.7f),
                border = BorderStroke(1.dp, MaterialTheme.colorScheme.primary.copy(alpha = 0.25f))
            ) {
                Text(
                    text = "工作区：$workspaceTag",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onPrimaryContainer,
                    modifier = Modifier.padding(horizontal = 9.dp, vertical = 2.dp)
                )
            }
        }
        Surface(
            shape = RoundedCornerShape(topStart = 18.dp, topEnd = 18.dp, bottomStart = 18.dp, bottomEnd = 5.dp),
            color = MaterialTheme.colorScheme.primary,
            modifier = Modifier.widthIn(max = 310.dp)
        ) {
            Text(
                text = text,
                style = MaterialTheme.typography.bodyMedium,
                lineHeight = 22.sp,
                color = MaterialTheme.colorScheme.onPrimary,
                modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp)
            )
        }
    }
}

/**
 * 严格按真实时间顺序交错渲染：思考 -> 工具 -> 思考 -> 工具 -> Markdown 正文
 * 正文采用豆包风全宽无气泡排版，思考与工具各自独立折叠卡片。
 */
@Composable
private fun AssistantTurnItem(
    blocks: List<AgentBlock>,
    isStreaming: Boolean
) {
    Column(
        modifier = Modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(8.dp)
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(7.dp)
        ) {
            Image(
                painter = painterResource(id = R.drawable.shiguang_logo),
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier = Modifier
                    .size(20.dp)
                    .clip(RoundedCornerShape(6.dp))
            )
            Text(
                text = "拾光 AI",
                style = MaterialTheme.typography.labelMedium,
                fontWeight = FontWeight.SemiBold,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
            if (isStreaming) {
                CircularProgressIndicator(
                    strokeWidth = 1.8.dp,
                    modifier = Modifier.size(12.dp)
                )
            }
        }

        if (blocks.isEmpty() && isStreaming) {
            Text(
                text = "正在分析问题并连接云端工具...",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
        }

        blocks.forEachIndexed { idx, block ->
            val isLastBlock = idx == blocks.lastIndex
            when (block) {
                is AgentBlock.Thinking -> {
                    ThinkingFoldCard(
                        text = block.text,
                        activeStreaming = isStreaming && isLastBlock
                    )
                }
                is AgentBlock.ToolCall -> {
                    ToolStepCard(block = block)
                }
                is AgentBlock.Markdown -> {
                    MarkdownText(
                        markdown = block.text,
                        modifier = Modifier.padding(horizontal = 2.dp, vertical = 2.dp)
                    )
                }
            }
        }
    }
}

@Composable
private fun ThinkingFoldCard(
    text: String,
    activeStreaming: Boolean
) {
    var expanded by remember { mutableStateOf(false) }
    Surface(
        onClick = { expanded = !expanded },
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outline.copy(alpha = 0.25f)),
        modifier = Modifier.fillMaxWidth()
    ) {
        Column(modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    Icon(
                        Icons.Default.Psychology,
                        contentDescription = null,
                        modifier = Modifier.size(15.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                    Text(
                        text = if (activeStreaming) "正在深度思考..." else "已深度思考（点击${if (expanded) "收起" else "展开"}）",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                }
                Icon(
                    if (expanded) Icons.Default.KeyboardArrowUp else Icons.Default.KeyboardArrowDown,
                    contentDescription = null,
                    modifier = Modifier.size(16.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
            if (expanded) {
                Spacer(Modifier.height(6.dp))
                Text(
                    text = text,
                    style = MaterialTheme.typography.bodySmall,
                    lineHeight = 19.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
        }
    }
}

@Composable
private fun ToolStepCard(block: AgentBlock.ToolCall) {
    var expanded by remember { mutableStateOf(false) }
    val done = block.status == "done"
    Surface(
        onClick = { if (block.detail.isNotBlank()) expanded = !expanded },
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surface,
        border = BorderStroke(
            1.dp,
            if (done) StatusGreen.copy(alpha = 0.35f) else MaterialTheme.colorScheme.primary.copy(alpha = 0.35f)
        ),
        modifier = Modifier.fillMaxWidth()
    ) {
        Column(modifier = Modifier.padding(horizontal = 12.dp, vertical = 9.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    modifier = Modifier.weight(1f)
                ) {
                    if (done) {
                        Icon(
                            Icons.Default.CheckCircle,
                            contentDescription = "完成",
                            tint = StatusGreen,
                            modifier = Modifier.size(16.dp)
                        )
                    } else {
                        CircularProgressIndicator(
                            strokeWidth = 2.dp,
                            modifier = Modifier.size(14.dp)
                        )
                    }
                    Icon(
                        Icons.Default.Build,
                        contentDescription = null,
                        modifier = Modifier.size(14.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                    Text(
                        text = block.name,
                        style = MaterialTheme.typography.labelMedium,
                        fontFamily = FontFamily.Monospace,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis
                    )
                }
                Text(
                    text = if (done) "已完成" else "执行中",
                    style = MaterialTheme.typography.labelSmall,
                    color = if (done) StatusGreen else MaterialTheme.colorScheme.primary
                )
            }
            if (expanded && block.detail.isNotBlank()) {
                Spacer(Modifier.height(6.dp))
                Surface(
                    shape = RoundedCornerShape(8.dp),
                    color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.55f),
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Text(
                        text = block.detail,
                        style = MaterialTheme.typography.bodySmall,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        modifier = Modifier.padding(8.dp)
                    )
                }
            }
        }
    }
}

@Composable
private fun HttpErrorRetryCard(
    errorText: String,
    onRetry: (() -> Unit)?
) {
    Surface(
        shape = RoundedCornerShape(14.dp),
        color = MaterialTheme.colorScheme.errorContainer.copy(alpha = 0.65f),
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.error.copy(alpha = 0.35f)),
        modifier = Modifier.fillMaxWidth()
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                Icon(
                    Icons.Default.Warning,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.error,
                    modifier = Modifier.size(16.dp)
                )
                Text(
                    text = "请求中断",
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.SemiBold,
                    color = MaterialTheme.colorScheme.onErrorContainer
                )
            }
            Text(
                text = errorText,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onErrorContainer
            )
            if (onRetry != null) {
                Button(
                    onClick = onRetry,
                    colors = ButtonDefaults.buttonColors(containerColor = MaterialTheme.colorScheme.error),
                    contentPadding = PaddingValues(horizontal = 14.dp, vertical = 6.dp),
                    modifier = Modifier.height(34.dp)
                ) {
                    Icon(Icons.Default.Refresh, null, modifier = Modifier.size(15.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("一键重试", style = MaterialTheme.typography.labelMedium)
                }
            }
        }
    }
}

@Composable
private fun InlineApprovalTaskView(
    detail: ServerTaskDetail,
    busy: Boolean,
    onApprove: (Boolean) -> Unit,
    onBackToChat: () -> Unit,
    modifier: Modifier = Modifier
) {
    val pending = detail.task.status.equals("needs_input", true) ||
        detail.task.status.equals("waiting_approval", true) ||
        detail.checkpoint != null

    Column(
        modifier = modifier
            .fillMaxWidth()
            .padding(horizontal = 14.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        TextButton(onClick = onBackToChat) { Text("← 返回对话") }

        Card(
            colors = CardDefaults.cardColors(
                containerColor = if (pending) {
                    MaterialTheme.colorScheme.errorContainer.copy(alpha = 0.6f)
                } else {
                    MaterialTheme.colorScheme.surfaceVariant
                }
            ),
            modifier = Modifier.fillMaxWidth()
        ) {
            Column(
                modifier = Modifier.padding(14.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    Icon(
                        if (pending) Icons.Default.Warning else Icons.Default.CheckCircle,
                        contentDescription = null,
                        tint = if (pending) StatusRed else StatusGreen
                    )
                    Text(
                        text = if (pending) "需要人工审批确认" else "审批状态：${detail.task.status}",
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.Bold
                    )
                }
                if (!detail.task.question.isNullOrBlank()) {
                    Text(detail.task.question, style = MaterialTheme.typography.bodyMedium)
                }
                if (detail.checkpoint != null) {
                    Surface(
                        color = MaterialTheme.colorScheme.surface,
                        shape = RoundedCornerShape(8.dp),
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Text(
                            text = detail.checkpoint.toString(),
                            fontFamily = FontFamily.Monospace,
                            style = MaterialTheme.typography.bodySmall,
                            modifier = Modifier.padding(8.dp)
                        )
                    }
                }
                if (pending) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(10.dp)
                    ) {
                        OutlinedButton(
                            onClick = { onApprove(false) },
                            enabled = !busy,
                            modifier = Modifier.weight(1f)
                        ) { Text("拒绝") }
                        Button(
                            onClick = { onApprove(true) },
                            enabled = !busy,
                            modifier = Modifier.weight(1f)
                        ) { Text("同意并执行") }
                    }
                }
            }
        }

        LazyColumn(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(10.dp)
        ) {
            items(detail.messages, key = { it.id }) { m ->
                if (m.role == "user") {
                    UserMessageItem(null, m.content)
                } else {
                    AssistantTurnItem(blocks = listOf(AgentBlock.Markdown(m.content)), isStreaming = false)
                }
            }
        }
    }
}
