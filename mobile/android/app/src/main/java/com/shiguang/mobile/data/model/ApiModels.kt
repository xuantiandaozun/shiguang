package com.shiguang.mobile.data.model

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject

// ---- Auth & Health ----

@Serializable
data class RegisterDeviceRequest(
    @SerialName("bootstrap_token") val bootstrapToken: String = "",
    @SerialName("invite_token") val inviteToken: String? = null,
    @SerialName("device_id") val deviceId: String,
    @SerialName("device_name") val deviceName: String,
    val platform: String = "android",
    val arch: String = "arm64"
)

@Serializable
data class RegisterDeviceResponse(
    @SerialName("device_id") val deviceId: String,
    @SerialName("device_token") val deviceToken: String,
    @SerialName("server_id") val serverId: String,
    @SerialName("server_version") val serverVersion: String
)

@Serializable
data class HealthResponse(
    val status: String = "ok",
    @SerialName("server_id") val serverId: String = "",
    val version: String = "",
    @SerialName("uptime_secs") val uptimeSecs: Long = 0,
    @SerialName("memory_rss_kb") val memoryRssKb: Long? = null,
    @SerialName("active_tasks") val activeTasks: Int = 0,
    @SerialName("connected_devices") val connectedDevices: Int = 0
)

// ---- Workspaces ----

@Serializable
data class WorkspaceServerView(
    @SerialName("server_id") val serverId: String = "",
    val role: String = "",
    @SerialName("service_name") val serviceName: String = "",
    @SerialName("log_path") val logPath: String = "",
    @SerialName("restart_cmd") val restartCmd: String = "",
    @SerialName("server_name") val serverName: String = "",
    val host: String = "",
    val port: Int = 22,
    val group: String = ""
)

@Serializable
data class WorkspaceDatabaseView(
    @SerialName("database_id") val databaseId: String = "",
    val role: String = "",
    val note: String = "",
    @SerialName("database_name") val databaseName: String = "",
    @SerialName("db_type") val dbType: String = "",
    val env: String = "",
    @SerialName("read_only") val readOnly: Boolean = false
)

@Serializable
data class WorkspaceOverview(
    val name: String = "",
    val aliases: List<String> = emptyList(),
    val summary: String = "",
    val deploy: String = "",
    val rules: List<String> = emptyList(),
    val notes: List<String> = emptyList(),
    val servers: List<WorkspaceServerView> = emptyList(),
    val databases: List<WorkspaceDatabaseView> = emptyList()
)

// ---- Direct Chat ----

@Serializable
data class ServerChatSession(
    val id: String,
    val title: String = "",
    @SerialName("created_at") val createdAt: String = "",
    @SerialName("updated_at") val updatedAt: String = "",
    @SerialName("msg_count") val msgCount: Long = 0
)

@Serializable
data class ServerChatMessage(
    val id: Long = 0,
    @SerialName("session_id") val sessionId: String = "",
    val role: String = "",
    val content: String = "",
    val reasoning: String = "",
    @SerialName("created_at") val createdAt: String = ""
)

@Serializable
data class CreateServerChatRequest(
    val title: String? = null
)

@Serializable
data class SendServerChatRequest(
    val content: String,
    @SerialName("model_override") val modelOverride: String? = null
)

// ---- Delegated Tasks & Approvals ----

@Serializable
data class WorkspaceHint(
    val name: String,
    val summary: String = ""
)

@Serializable
data class SessionContextSnapshot(
    @SerialName("origin_device_id") val originDeviceId: String,
    @SerialName("origin_session_id") val originSessionId: Long = 0,
    @SerialName("session_title") val sessionTitle: String = "",
    @SerialName("workspace_hint") val workspaceHint: WorkspaceHint? = null
)

@Serializable
data class ServerExecutionPolicy(
    @SerialName("allow_web") val allowWeb: Boolean = true,
    @SerialName("allow_shell") val allowShell: Boolean = true,
    @SerialName("allow_cli_tools") val allowCliTools: Boolean = true,
    @SerialName("allow_skills") val allowSkills: Boolean = true,
    @SerialName("checkpoint_on_risk") val checkpointOnRisk: Boolean = true,
    @SerialName("max_rounds") val maxRounds: Int = 30
)

@Serializable
data class CreateServerTaskRequest(
    val title: String,
    val goal: String,
    @SerialName("context_snapshot") val contextSnapshot: SessionContextSnapshot? = null,
    @SerialName("execution_policy") val executionPolicy: ServerExecutionPolicy = ServerExecutionPolicy(),
    @SerialName("model_override") val modelOverride: String? = null
)

@Serializable
data class ReplyServerTaskRequest(
    val message: String,
    @SerialName("approve_checkpoint") val approveCheckpoint: Boolean? = null
)

@Serializable
data class ServerTaskSummary(
    val id: String,
    val title: String = "",
    val goal: String = "",
    @SerialName("origin_device_id") val originDeviceId: String = "",
    @SerialName("origin_session_id") val originSessionId: Long = 0,
    val status: String = "",
    val question: String? = null,
    val result: String? = null,
    @SerialName("last_msg_id") val lastMsgId: Long = 0,
    @SerialName("created_at") val createdAt: String = "",
    @SerialName("updated_at") val updatedAt: String = ""
)

@Serializable
data class ServerTaskMessage(
    val id: Long = 0,
    @SerialName("task_id") val taskId: String = "",
    val role: String = "",
    val content: String = "",
    @SerialName("meta_json") val metaJson: String = "",
    @SerialName("created_at") val createdAt: String = ""
)

@Serializable
data class ServerTaskDetail(
    val task: ServerTaskSummary,
    val messages: List<ServerTaskMessage> = emptyList(),
    val checkpoint: JsonElement? = null
)

// ---- Servers / SSH / SFTP ----

@Serializable
data class RemoteServerSummary(
    val id: String,
    val name: String = "",
    val host: String = "",
    val port: Int = 22,
    val username: String = "",
    val group: String = "",
    val tags: List<String> = emptyList(),
    val note: String = "",
    val auth: String = "password",
    val fingerprint: String? = null,
    @SerialName("has_secret") val hasSecret: Boolean = false,
    @SerialName("has_private_key") val hasPrivateKey: Boolean = false
)

@Serializable
data class TestServerResponse(
    val status: String = "error", // connected | needs_trust | error
    val fingerprint: String? = null,
    @SerialName("expected_fingerprint") val expectedFingerprint: String? = null,
    val message: String = ""
)

@Serializable
data class TrustHostKeyRequest(
    val fingerprint: String
)

@Serializable
data class SshExecRequest(
    val command: String,
    val workdir: String? = null,
    @SerialName("timeout_secs") val timeoutSecs: Long = 120,
    @SerialName("wait_ms") val waitMs: Long = 15000
)

@Serializable
data class RemoteExecTask(
    val id: String,
    @SerialName("server_id") val serverId: String = "",
    @SerialName("server_name") val serverName: String = "",
    val command: String = "",
    val workdir: String? = null,
    val status: String = "",
    @SerialName("exit_code") val exitCode: Int? = null,
    val error: String? = null,
    @SerialName("output_bytes") val outputBytes: Long = 0,
    @SerialName("started_at") val startedAt: String = "",
    @SerialName("finished_at") val finishedAt: String? = null
)

@Serializable
data class RemoteExecTaskOutputResponse(
    val task: RemoteExecTask,
    val output: String = "",
    @SerialName("next_offset") val nextOffset: Long = 0,
    @SerialName("has_more") val hasMore: Boolean = false
)

@Serializable
data class SftpEntry(
    val name: String,
    val path: String,
    @SerialName("is_dir") val isDir: Boolean = false,
    val size: Long = 0,
    val modified: Long? = null,
    val permissions: String = ""
)

@Serializable
data class SftpListResponse(
    val path: String = "",
    val entries: List<SftpEntry> = emptyList(),
    val truncated: Boolean = false
)

@Serializable
data class SftpReadTextResponse(
    val path: String = "",
    val content: String = "",
    val size: Long = 0,
    val truncated: Boolean = false,
    @SerialName("from_tail") val fromTail: Boolean = false
)

// ---- Databases ----

@Serializable
data class DatabaseProfileSummary(
    val id: String,
    val name: String = "",
    @SerialName("db_type") val dbType: String = "mysql",
    val env: String = "dev",
    val group: String = "",
    val host: String = "",
    val port: Int = 3306,
    val database: String = "",
    val username: String = "",
    @SerialName("ssl_mode") val sslMode: String = "preferred",
    @SerialName("ssh_server_id") val sshServerId: String? = null,
    @SerialName("read_only") val readOnly: Boolean = false,
    val note: String = "",
    @SerialName("has_password") val hasPassword: Boolean = false
)

@Serializable
data class TestDatabaseResponse(
    val ok: Boolean = false,
    val version: String = "",
    @SerialName("latency_ms") val latencyMs: Long = 0,
    @SerialName("via_ssh_tunnel") val viaSshTunnel: Boolean = false,
    val message: String = ""
)

@Serializable
data class DbTableInfo(
    val schema: String = "",
    val name: String = "",
    @SerialName("table_type") val tableType: String = "",
    @SerialName("row_estimate") val rowEstimate: Long? = null,
    val comment: String = ""
)

@Serializable
data class DbTablesResponse(
    val database: String = "",
    val tables: List<DbTableInfo> = emptyList()
)

@Serializable
data class DbColumnInfo(
    val name: String = "",
    @SerialName("data_type") val dataType: String = "",
    val nullable: Boolean = true,
    @SerialName("is_primary_key") val isPrimaryKey: Boolean = false,
    @SerialName("default_value") val defaultValue: String? = null,
    val comment: String = ""
)

@Serializable
data class DbIndexInfo(
    val name: String = "",
    val unique: Boolean = false,
    val columns: List<String> = emptyList()
)

@Serializable
data class DbSchemaResponse(
    val schema: String = "",
    val table: String = "",
    val columns: List<DbColumnInfo> = emptyList(),
    val indexes: List<DbIndexInfo> = emptyList()
)

@Serializable
data class DbQueryRequest(
    val sql: String,
    val database: String? = null,
    @SerialName("max_rows") val maxRows: Int = 200,
    @SerialName("timeout_secs") val timeoutSecs: Long = 15,
    @SerialName("allow_write") val allowWrite: Boolean = false,
    @SerialName("allow_dangerous") val allowDangerous: Boolean = false
)

@Serializable
data class DbQueryResponse(
    @SerialName("risk_level") val riskLevel: String = "read_only",
    val columns: List<String> = emptyList(),
    val rows: List<List<JsonElement>> = emptyList(),
    @SerialName("rows_affected") val rowsAffected: Long = 0,
    val truncated: Boolean = false,
    @SerialName("elapsed_ms") val elapsedMs: Long = 0
)

// ---- Device Relay ----

@Serializable
data class RelayDeviceItem(
    val id: String,
    val name: String = "",
    val online: Boolean = false,
    @SerialName("group_id") val groupId: String? = null,
    val stopped: Boolean = false,
    val version: String? = null,
    val autostart: Boolean? = null
)

@Serializable
data class RelayDevicesResponse(
    val devices: List<RelayDeviceItem> = emptyList()
)

@Serializable
data class RelayDirectoryEntry(
    val name: String = "",
    val directory: Boolean = false,
    val size: Long = 0
)

@Serializable
data class RelayDirectoryResult(
    val entries: List<RelayDirectoryEntry> = emptyList(),
    val truncated: Boolean = false,
    val error: String? = null
)

// ---- Scheduled Jobs ----

@Serializable
data class ScheduledJob(
    val id: String,
    val name: String = "",
    val description: String = "",
    val prompt: String = "",
    @SerialName("cron_expr") val cronExpr: String = "",
    val timezone: String = "Asia/Shanghai",
    @SerialName("execution_target") val executionTarget: String = "server",
    @SerialName("target_device_name") val targetDeviceName: String? = null,
    val enabled: Boolean = true,
    @SerialName("run_count") val runCount: Long = 0,
    @SerialName("last_run_at") val lastRunAt: String? = null,
    @SerialName("next_run_at") val nextRunAt: String? = null
)

@Serializable
data class JobRunRecord(
    val id: String,
    @SerialName("job_id") val jobId: String = "",
    @SerialName("job_name") val jobName: String = "",
    @SerialName("runner_type") val runnerType: String = "",
    val status: String = "",
    val summary: String = "",
    val output: String = "",
    @SerialName("started_at") val startedAt: String = "",
    @SerialName("finished_at") val finishedAt: String? = null
)

// ---- Streaming Events ----

@Serializable
data class LiveBlockDto(
    val kind: String = "", // "thinking" | "tool" | "markdown"
    val text: String = "",
    val name: String = "",
    val status: String = "",
    val detail: String = ""
)

@Serializable
data class QueuedUserItemDto(
    val id: String = "",
    val content: String = "",
    @SerialName("created_at") val createdAt: String = ""
)

@Serializable
data class ActiveBgTaskDto(
    val id: String = "",
    val kind: String = "remote", // "remote" | "investigation"
    @SerialName("session_id") val sessionId: String = "",
    val title: String = "",
    val status: String = "running",
    @SerialName("step_summary") val stepSummary: String = "",
    @SerialName("started_at") val startedAt: String = "",
    @SerialName("finished_at") val finishedAt: String? = null,
    @SerialName("output_preview") val outputPreview: String = ""
)

@Serializable
data class BgTaskDetailDto(
    val task: ActiveBgTaskDto,
    val blocks: List<LiveBlockDto> = emptyList(),
    val output: String = ""
)

@Serializable
data class ChatSessionStateResponse(
    @SerialName("session_id") val sessionId: String = "",
    val running: Boolean = false,
    @SerialName("last_seq") val lastSeq: Long = 0,
    @SerialName("active_blocks") val activeBlocks: List<LiveBlockDto> = emptyList(),
    @SerialName("queued_messages") val queuedMessages: List<QueuedUserItemDto> = emptyList(),
    @SerialName("bg_tasks") val bgTasks: List<ActiveBgTaskDto> = emptyList()
)

@Serializable
data class SubmitChatResponse(
    val status: String = "started", // "started" | "queued"
    @SerialName("msg_id") val msgId: Long? = null,
    @SerialName("queue_id") val queueId: String? = null,
    val cursor: Long = 0,
    val queued: List<QueuedUserItemDto> = emptyList()
)

sealed class SessionStreamEvent {
    abstract val seq: Long

    data class TurnStarted(override val seq: Long) : SessionStreamEvent()
    data class Reasoning(override val seq: Long, val text: String) : SessionStreamEvent()
    data class Tool(override val seq: Long, val name: String, val status: String, val detail: String = "") : SessionStreamEvent()
    data class Token(override val seq: Long, val text: String) : SessionStreamEvent()
    data class QueuedUpdated(override val seq: Long, val queued: List<QueuedUserItemDto>) : SessionStreamEvent()
    data class QueuedAbsorbed(
        override val seq: Long,
        val dbId: Long,
        val content: String,
        val event: Boolean,
        val answering: Boolean
    ) : SessionStreamEvent()
    data class TurnCheckpoint(override val seq: Long, val dbId: Long, val content: String) : SessionStreamEvent()
    data class DetachedToBg(
        override val seq: Long,
        val taskId: String,
        val title: String,
        val dbId: Long,
        val content: String
    ) : SessionStreamEvent()
    data class Done(
        override val seq: Long,
        val dbId: Long,
        val content: String,
        val fromBgTask: String? = null
    ) : SessionStreamEvent()
    data class Cancelled(override val seq: Long, val dbId: Long, val content: String) : SessionStreamEvent()
    data class Error(override val seq: Long, val message: String) : SessionStreamEvent()
    data class Disconnected(override val seq: Long = 0, val message: String = "") : SessionStreamEvent()
}

sealed class ChatStreamEvent {
    data class Token(val text: String) : ChatStreamEvent()
    data class Reasoning(val text: String) : ChatStreamEvent()
    data class Tool(val name: String, val status: String, val detail: String = "") : ChatStreamEvent()
    data class Done(val content: String) : ChatStreamEvent()
    data class Error(val message: String) : ChatStreamEvent()
}

data class GlobalWsEvent(
    val type: String,
    val raw: JsonObject
)

// ---- Android Self-Update ----

@Serializable
data class AndroidReleaseInfo(
    val available: Boolean = false,
    @SerialName("version_code") val versionCode: Int = 0,
    @SerialName("version_name") val versionName: String = "",
    val notes: String = "",
    @SerialName("force_update") val forceUpdate: Boolean = false,
    val filename: String = "",
    val size: Long = 0,
    val sha256: String = "",
    @SerialName("published_at") val publishedAt: String = "",
    @SerialName("download_path") val downloadPath: String = ""
)
