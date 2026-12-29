use crate::{CliRuntimeStatus, JobRunRecord, SyncNamespace};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsServerEvent {
    Hello {
        server_id: String,
        latest_rev: i64,
    },
    SyncDirty {
        latest_rev: i64,
        namespaces: Vec<SyncNamespace>,
        source_device_id: String,
    },
    TaskUpdated {
        task_id: String,
        origin_device_id: String,
        origin_session_id: i64,
        status: String,
        summary: String,
    },
    TaskStreamDelta {
        task_id: String,
        kind: String, // "token" | "reasoning" | "tool"
        text: String,
    },
    TaskNeedsPeer {
        task_id: String,
        origin_device_id: String,
        origin_session_id: i64,
        question: String,
        checkpoint: Option<Value>,
    },
    JobRunReported {
        run: JobRunRecord,
    },
    CliStatusUpdated {
        status: CliRuntimeStatus,
    },
    ChatSessionUpdated {
        session_id: String,
        status: String,
        last_seq: u64,
    },
    BgTasksChanged {
        active_count: usize,
    },
    Pong,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsClientEvent {
    Ping,
}
