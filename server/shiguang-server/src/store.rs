use crate::crypto::{generate_token, sha256_hex, Vault};
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use shiguang_protocol::*;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub fn now_iso() -> String {
    Utc::now().to_rfc3339()
}

#[derive(Debug, Clone)]
pub struct FeishuSegment {
    pub id: i64,
    pub session_id: String,
    pub user_hash: String,
    pub day_key: String,
    pub seq: i64,
    pub title: String,
    pub summary: String,
    pub parent_segment_id: Option<i64>,
    pub started_at: String,
    pub last_active_at: String,
    pub closed: bool,
    pub msg_count: i64,
}

#[derive(Debug, Clone)]
pub struct FeishuMsgLink {
    pub feishu_message_id: String,
    pub session_id: String,
    pub segment_id: i64,
    pub chat_message_id: Option<i64>,
    pub role: String,
    pub content_preview: Option<String>,
}

pub struct Store {
    conn: Mutex<Connection>,
    vault: Vault,
    data_dir: PathBuf,
    server_id: String,
}

impl Store {
    pub fn open(data_dir: &Path, vault: Vault) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        std::fs::create_dir_all(data_dir.join("blobs"))?;
        std::fs::create_dir_all(data_dir.join("skills"))?;
        std::fs::create_dir_all(data_dir.join("workspace"))?;
        std::fs::create_dir_all(data_dir.join("tools").join("bin"))?;
        std::fs::create_dir_all(data_dir.join("tools").join("home"))?;

        let db_path = data_dir.join("shiguang-server.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("打开服务端数据库失败: {}", db_path.display()))?;
        // 严格低内存 SQLite 参数
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -4000;
             PRAGMA mmap_size = 0;
             PRAGMA temp_store = FILE;
             PRAGMA foreign_keys = ON;",
        )?;

        migrate(&conn)?;

        let server_id: String = match conn
            .query_row("SELECT value FROM meta WHERE key='server_id'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        {
            Some(id) if !id.is_empty() => id,
            _ => {
                let id = format!("srv_{}", uuid::Uuid::new_v4().simple());
                conn.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES('server_id', ?1)",
                    params![id],
                )?;
                id
            }
        };

        Ok(Self {
            conn: Mutex::new(conn),
            vault,
            data_dir: data_dir.to_path_buf(),
            server_id,
        })
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    // ---- Auth & Devices ----

    pub fn register_device(&self, req: &RegisterDeviceRequest) -> Result<RegisterDeviceResponse> {
        let now = now_iso();
        let token = generate_token("sgdev");
        let token_hash = sha256_hex(token.as_bytes());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO devices(device_id, device_name, platform, arch, token_hash, revoked, last_seen_at, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)
             ON CONFLICT(device_id) DO UPDATE SET
               device_name=excluded.device_name,
               platform=excluded.platform,
               arch=excluded.arch,
               token_hash=excluded.token_hash,
               revoked=0,
               last_seen_at=excluded.last_seen_at",
            params![
                req.device_id,
                req.device_name,
                req.platform,
                req.arch,
                token_hash,
                now
            ],
        )?;
        Ok(RegisterDeviceResponse {
            device_id: req.device_id.clone(),
            device_token: token,
            server_id: self.server_id.clone(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
        })
    }

    /// 校验设备 Token（或 Web 会话 Token），返回 device_id。
    pub fn verify_device_token(&self, token: &str) -> Result<Option<String>> {
        let hash = sha256_hex(token.as_bytes());
        let conn = self.conn.lock().unwrap();
        let dev: Option<String> = conn
            .query_row(
                "SELECT device_id FROM devices WHERE token_hash=?1 AND revoked=0",
                params![hash],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(ref id) = dev {
            let _ = conn.execute(
                "UPDATE devices SET last_seen_at=?1 WHERE device_id=?2",
                params![now_iso(), id],
            );
        }
        Ok(dev)
    }

    pub fn list_devices(&self, online_ids: &HashSet<String>) -> Result<Vec<DeviceInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT device_id, device_name, platform, arch, last_seen_at, created_at
             FROM devices WHERE revoked=0 ORDER BY last_seen_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let device_id: String = r.get(0)?;
                Ok(DeviceInfo {
                    online: online_ids.contains(&device_id),
                    device_id,
                    device_name: r.get(1)?,
                    platform: r.get(2)?,
                    arch: r.get(3)?,
                    last_seen_at: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn revoke_device(&self, device_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE devices SET revoked=1 WHERE device_id=?1",
            params![device_id],
        )?;
        Ok(n > 0)
    }

    // ---- 短期 Web 登录 Token（默认 24 小时有效） ----

    pub fn create_web_link_token(&self, created_by: &str, ttl_hours: u64) -> Result<CreateWebLinkTokenResponse> {
        let hours = ttl_hours.clamp(1, 168);
        let now = Utc::now();
        let expires = now + chrono::Duration::hours(hours as i64);
        let token = generate_token("sgweb");
        let token_hash = sha256_hex(token.as_bytes());
        let conn = self.conn.lock().unwrap();
        // 顺手清理已过期记录，保持表极小
        let _ = conn.execute(
            "DELETE FROM web_sessions WHERE expires_at < ?1",
            params![now.to_rfc3339()],
        );
        conn.execute(
            "INSERT INTO web_sessions(token_hash, created_by, expires_at, revoked, created_at)
             VALUES(?1, ?2, ?3, 0, ?4)",
            params![token_hash, created_by, expires.to_rfc3339(), now.to_rfc3339()],
        )?;
        Ok(CreateWebLinkTokenResponse {
            token,
            expires_at: expires.to_rfc3339(),
            ttl_hours: hours,
        })
    }

    /// 校验短期 Web Token，返回 `(created_by, expires_at)`；过期或吊销返回 None。
    pub fn verify_web_link_token(&self, token: &str) -> Result<Option<(String, String)>> {
        if !token.starts_with("sgweb_") {
            return Ok(None);
        }
        let hash = sha256_hex(token.as_bytes());
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT created_by, expires_at FROM web_sessions WHERE token_hash=?1 AND revoked=0",
                params![hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((created_by, expires_at)) = row else {
            return Ok(None);
        };
        let Ok(exp) = chrono::DateTime::parse_from_rfc3339(&expires_at) else {
            return Ok(None);
        };
        if exp.with_timezone(&Utc) <= Utc::now() {
            return Ok(None);
        }
        Ok(Some((created_by, expires_at)))
    }

    // ---- 一次性设备导入令牌（sginv_，用完即废） ----

    pub fn create_device_invite(
        &self,
        created_by: &str,
        ttl_minutes: u64,
    ) -> Result<CreateDeviceInviteResponse> {
        let mins = ttl_minutes.clamp(5, 1440);
        let now = Utc::now();
        let expires = now + chrono::Duration::minutes(mins as i64);
        let token = generate_token("sginv");
        let token_hash = sha256_hex(token.as_bytes());
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "DELETE FROM device_invites WHERE expires_at < ?1 OR used_at IS NOT NULL",
            params![now.to_rfc3339()],
        );
        conn.execute(
            "INSERT INTO device_invites(token_hash, created_by, expires_at, used_at, used_by_device_id, created_at)
             VALUES(?1, ?2, ?3, NULL, NULL, ?4)",
            params![token_hash, created_by, expires.to_rfc3339(), now.to_rfc3339()],
        )?;
        Ok(CreateDeviceInviteResponse {
            invite_token: token,
            expires_at: expires.to_rfc3339(),
            ttl_minutes: mins,
        })
    }

    /// 原子消费一次性导入令牌并注册新设备；令牌无效、过期或已被使用时返回 `Ok(None)`。
    pub fn register_device_with_invite(
        &self,
        req: &RegisterDeviceRequest,
        invite_token: &str,
    ) -> Result<Option<RegisterDeviceResponse>> {
        let tok = invite_token.trim();
        if !tok.starts_with("sginv_") {
            return Ok(None);
        }
        let invite_hash = sha256_hex(tok.as_bytes());
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let device_token = generate_token("sgdev");
        let device_token_hash = sha256_hex(device_token.as_bytes());

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT expires_at, used_at FROM device_invites WHERE token_hash=?1",
                params![invite_hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((expires_at, used_at)) = row else {
            return Ok(None);
        };
        if used_at.is_some() {
            return Ok(None);
        }
        let Ok(exp) = chrono::DateTime::parse_from_rfc3339(&expires_at) else {
            return Ok(None);
        };
        if exp.with_timezone(&Utc) <= now_dt {
            return Ok(None);
        }

        let affected = tx.execute(
            "UPDATE device_invites SET used_at=?1, used_by_device_id=?2
             WHERE token_hash=?3 AND used_at IS NULL",
            params![now, req.device_id, invite_hash],
        )?;
        if affected != 1 {
            return Ok(None);
        }

        tx.execute(
            "INSERT INTO devices(device_id, device_name, platform, arch, token_hash, revoked, last_seen_at, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)
             ON CONFLICT(device_id) DO UPDATE SET
               device_name=excluded.device_name,
               platform=excluded.platform,
               arch=excluded.arch,
               token_hash=excluded.token_hash,
               revoked=0,
               last_seen_at=excluded.last_seen_at",
            params![
                req.device_id,
                req.device_name,
                req.platform,
                req.arch,
                device_token_hash,
                now
            ],
        )?;
        tx.commit()?;

        Ok(Some(RegisterDeviceResponse {
            device_id: req.device_id.clone(),
            device_token,
            server_id: self.server_id.clone(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
        }))
    }

    // ---- Sync Engine ----

    pub fn latest_rev(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let rev: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(rev), 0) FROM sync_items",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(rev)
    }

    pub fn push_mutations(&self, req: &SyncPushRequest) -> Result<(SyncPushResponse, Vec<SyncNamespace>)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut cur_rev: i64 = tx
            .query_row("SELECT COALESCE(MAX(rev), 0) FROM sync_items", [], |r| r.get(0))
            .unwrap_or(0);
        let mut applied = 0usize;
        let mut conflicts = Vec::new();
        let mut dirty_ns: Vec<SyncNamespace> = Vec::new();

        for m in &req.mutations {
            let ns_str = m.namespace.as_str();
            let existing: Option<String> = tx
                .query_row(
                    "SELECT updated_at FROM sync_items WHERE namespace=?1 AND entity_id=?2",
                    params![ns_str, m.entity_id],
                    |r| r.get(0),
                )
                .optional()?;

            if !req.force_overwrite {
                if let Some(ref srv_ts) = existing {
                    if srv_ts.as_str() > m.updated_at.as_str() {
                        conflicts.push(SyncConflict {
                            namespace: m.namespace,
                            entity_id: m.entity_id.clone(),
                            server_updated_at: srv_ts.clone(),
                            client_updated_at: m.updated_at.clone(),
                        });
                        continue;
                    }
                }
            }

            cur_rev += 1;
            let op_str = match m.op {
                SyncOp::Upsert => "upsert",
                SyncOp::Delete => "delete",
            };
            let stored_payload = match (&m.payload, m.op) {
                (Some(val), SyncOp::Upsert) => {
                    let raw = serde_json::to_string(val)?;
                    if m.namespace.is_sensitive() {
                        self.vault.encrypt(&raw)?
                    } else {
                        raw
                    }
                }
                _ => String::new(),
            };

            tx.execute(
                "INSERT INTO sync_items(namespace, entity_id, rev, op, payload, updated_at, source_device_id)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(namespace, entity_id) DO UPDATE SET
                   rev=excluded.rev,
                   op=excluded.op,
                   payload=excluded.payload,
                   updated_at=excluded.updated_at,
                   source_device_id=excluded.source_device_id",
                params![
                    ns_str,
                    m.entity_id,
                    cur_rev,
                    op_str,
                    stored_payload,
                    m.updated_at,
                    req.device_id
                ],
            )?;
            applied += 1;
            if !dirty_ns.contains(&m.namespace) {
                dirty_ns.push(m.namespace);
            }
        }
        tx.commit()?;

        Ok((
            SyncPushResponse {
                latest_rev: cur_rev,
                applied,
                conflicts,
            },
            dirty_ns,
        ))
    }

    pub fn pull_since(
        &self,
        since_rev: i64,
        limit: usize,
        namespace_filter: Option<SyncNamespace>,
    ) -> Result<SyncPullResponse> {
        let conn = self.conn.lock().unwrap();
        let latest_rev: i64 = conn
            .query_row("SELECT COALESCE(MAX(rev), 0) FROM sync_items", [], |r| r.get(0))
            .unwrap_or(0);
        let limit_plus = (limit.clamp(1, 500) + 1) as i64;
        let rows: Vec<(i64, String, String, String, String, String, String)> =
            if let Some(ns) = namespace_filter {
                let mut stmt = conn.prepare(
                    "SELECT rev, namespace, entity_id, op, payload, updated_at, source_device_id
                     FROM sync_items WHERE rev > ?1 AND namespace = ?2
                     ORDER BY rev ASC LIMIT ?3",
                )?;
                let collected = stmt
                    .query_map(params![since_rev, ns.as_str(), limit_plus], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            } else {
                let mut stmt = conn.prepare(
                    "SELECT rev, namespace, entity_id, op, payload, updated_at, source_device_id
                     FROM sync_items WHERE rev > ?1
                     ORDER BY rev ASC LIMIT ?2",
                )?;
                let collected = stmt
                    .query_map(params![since_rev, limit_plus], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                collected
            };

        let has_more = rows.len() > limit;
        let mut items = Vec::with_capacity(rows.len().min(limit));
        for (rev, ns_s, entity_id, op_s, payload_raw, updated_at, source_device_id) in
            rows.into_iter().take(limit)
        {
            let Some(namespace) = SyncNamespace::from_str_opt(&ns_s) else {
                continue;
            };
            let op = if op_s == "delete" {
                SyncOp::Delete
            } else {
                SyncOp::Upsert
            };
            let payload = if op == SyncOp::Upsert && !payload_raw.is_empty() {
                let plain = self.vault.decrypt(&payload_raw)?;
                serde_json::from_str(&plain).ok()
            } else {
                None
            };
            items.push(SyncRecord {
                rev,
                namespace,
                entity_id,
                op,
                payload,
                updated_at,
                source_device_id,
            });
        }

        Ok(SyncPullResponse {
            latest_rev,
            items,
            has_more,
        })
    }

    pub fn list_namespace_active(&self, ns: SyncNamespace) -> Result<Vec<(String, Value, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT entity_id, payload, updated_at FROM sync_items
             WHERE namespace=?1 AND op='upsert' ORDER BY entity_id ASC",
        )?;
        let rows = stmt
            .query_map(params![ns.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, raw, ts) in rows {
            if raw.is_empty() {
                continue;
            }
            let plain = self.vault.decrypt(&raw)?;
            if let Ok(val) = serde_json::from_str::<Value>(&plain) {
                out.push((id, val, ts));
            }
        }
        Ok(out)
    }

    pub fn get_sync_item(&self, ns: SyncNamespace, entity_id: &str) -> Result<Option<Value>> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload FROM sync_items WHERE namespace=?1 AND entity_id=?2 AND op='upsert'",
                params![ns.as_str(), entity_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        let plain = self.vault.decrypt(&raw)?;
        Ok(serde_json::from_str(&plain).ok())
    }

    pub fn sync_summary(&self) -> Result<SyncSummaryResponse> {
        let conn = self.conn.lock().unwrap();
        let latest_rev: i64 = conn
            .query_row("SELECT COALESCE(MAX(rev), 0) FROM sync_items", [], |r| r.get(0))
            .unwrap_or(0);
        let mut stmt = conn.prepare(
            "SELECT namespace, COUNT(*) FROM sync_items WHERE op='upsert' GROUP BY namespace",
        )?;
        let mut counts = BTreeMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (ns, c) = row?;
            counts.insert(ns, c);
        }
        Ok(SyncSummaryResponse { latest_rev, counts })
    }

    // ---- Content-Addressed Blobs (Skills & Attachments) ----

    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!("无效的 blob sha256");
        }
        let sub = &sha256[..2];
        Ok(self.data_dir.join("blobs").join(sub).join(sha256))
    }

    pub fn check_missing_blobs(&self, hashes: &[String]) -> Vec<String> {
        hashes
            .iter()
            .filter(|h| self.blob_path(h).map(|p| !p.exists()).unwrap_or(false))
            .cloned()
            .collect()
    }

    pub fn put_blob(&self, expected_sha256: &str, bytes: &[u8]) -> Result<()> {
        let actual = sha256_hex(bytes);
        if actual != expected_sha256.to_lowercase() {
            anyhow::bail!("blob 校验失败: 期望 {expected_sha256}, 实际 {actual}");
        }
        let path = self.blob_path(&actual)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, bytes)?;
        Ok(())
    }

    pub fn get_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(sha256)?;
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read(&path)?))
    }

    /// 将已同步的 Skills 清单物化到 `$DATA/skills/<name>/` 供服务端 AI 直接阅读。
    pub fn materialize_skills(&self) -> Result<()> {
        let skills_root = self.data_dir.join("skills");
        std::fs::create_dir_all(&skills_root)?;
        for (_id, val, _ts) in self.list_namespace_active(SyncNamespace::Skills)? {
            let Ok(manifest) = serde_json::from_value::<SkillSyncManifest>(val) else {
                continue;
            };
            if manifest.internal_only || manifest.name.contains("..") || manifest.name.contains('/') || manifest.name.contains('\\') {
                continue;
            }
            let dir = skills_root.join(&manifest.name);
            let _ = std::fs::create_dir_all(&dir);
            for file in &manifest.files {
                if file.rel_path.contains("..") || Path::new(&file.rel_path).is_absolute() {
                    continue;
                }
                if let Ok(Some(bytes)) = self.get_blob(&file.sha256) {
                    let target = dir.join(&file.rel_path);
                    if let Some(parent) = target.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&target, &bytes);
                }
            }
        }
        Ok(())
    }

    // ---- Delegated Server Tasks ----

    pub fn create_task(
        &self,
        req: &CreateServerTaskRequest,
        origin_device_id: &str,
    ) -> Result<ServerTaskSummary> {
        let id = format!("srvtask_{}", uuid::Uuid::new_v4().simple());
        let now = now_iso();
        let origin_session_id = req
            .context_snapshot
            .as_ref()
            .map(|c| c.origin_session_id)
            .unwrap_or(0);
        let last_msg_id = req
            .context_snapshot
            .as_ref()
            .map(|c| c.last_msg_id)
            .unwrap_or(0);
        let context_json = serde_json::to_string(&req.context_snapshot)?;
        let policy_json = serde_json::to_string(&req.execution_policy)?;

        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO server_tasks(id, title, goal, origin_device_id, origin_session_id, status, context_json, policy_json, model_override, last_msg_id, model_messages_json, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7, ?8, ?9, '[]', ?10, ?10)",
            params![
                id,
                req.title,
                req.goal,
                origin_device_id,
                origin_session_id,
                context_json,
                policy_json,
                req.model_override.clone().unwrap_or_default(),
                last_msg_id,
                now
            ],
        )?;
        conn.execute(
            "INSERT INTO server_task_messages(task_id, role, content, meta_json, created_at)
             VALUES(?1, 'user', ?2, '{}', ?3)",
            params![id, req.goal, now],
        )?;

        Ok(ServerTaskSummary {
            id,
            title: req.title.clone(),
            goal: req.goal.clone(),
            origin_device_id: origin_device_id.to_string(),
            origin_session_id,
            status: "queued".into(),
            question: None,
            result: None,
            last_msg_id,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn list_tasks(&self, limit: usize) -> Result<Vec<ServerTaskSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, goal, origin_device_id, origin_session_id, status, question, result, last_msg_id, created_at, updated_at
             FROM server_tasks ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(ServerTaskSummary {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    goal: r.get(2)?,
                    origin_device_id: r.get(3)?,
                    origin_session_id: r.get(4)?,
                    status: r.get(5)?,
                    question: r.get(6)?,
                    result: r.get(7)?,
                    last_msg_id: r.get(8)?,
                    created_at: r.get(9)?,
                    updated_at: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_task_detail(&self, id: &str) -> Result<Option<ServerTaskDetail>> {
        let conn = self.conn.lock().unwrap();
        let task: Option<ServerTaskSummary> = conn
            .query_row(
                "SELECT id, title, goal, origin_device_id, origin_session_id, status, question, result, last_msg_id, created_at, updated_at
                 FROM server_tasks WHERE id=?1",
                params![id],
                |r| {
                    Ok(ServerTaskSummary {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        goal: r.get(2)?,
                        origin_device_id: r.get(3)?,
                        origin_session_id: r.get(4)?,
                        status: r.get(5)?,
                        question: r.get(6)?,
                        result: r.get(7)?,
                        last_msg_id: r.get(8)?,
                        created_at: r.get(9)?,
                        updated_at: r.get(10)?,
                    })
                },
            )
            .optional()?;
        let Some(task) = task else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(
            "SELECT id, task_id, role, content, meta_json, created_at
             FROM server_task_messages WHERE task_id=?1 ORDER BY id ASC",
        )?;
        let messages = stmt
            .query_map(params![id], |r| {
                Ok(ServerTaskMessage {
                    id: r.get(0)?,
                    task_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    meta_json: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let checkpoint_raw: Option<String> = conn
            .query_row(
                "SELECT checkpoint_json FROM server_tasks WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let checkpoint = checkpoint_raw.and_then(|s| serde_json::from_str(&s).ok());
        Ok(Some(ServerTaskDetail {
            task,
            messages,
            checkpoint,
        }))
    }

    pub fn load_task_runtime(
        &self,
        id: &str,
    ) -> Result<(
        ServerTaskSummary,
        Option<SessionContextSnapshot>,
        ServerExecutionPolicy,
        String,
        Vec<Value>,
    )> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, title, goal, origin_device_id, origin_session_id, status, question, result, last_msg_id, created_at, updated_at, context_json, policy_json, model_override, model_messages_json
                 FROM server_tasks WHERE id=?1",
                params![id],
                |r| {
                    Ok((
                        ServerTaskSummary {
                            id: r.get(0)?,
                            title: r.get(1)?,
                            goal: r.get(2)?,
                            origin_device_id: r.get(3)?,
                            origin_session_id: r.get(4)?,
                            status: r.get(5)?,
                            question: r.get(6)?,
                            result: r.get(7)?,
                            last_msg_id: r.get(8)?,
                            created_at: r.get(9)?,
                            updated_at: r.get(10)?,
                        },
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                        r.get::<_, String>(13)?,
                        r.get::<_, String>(14)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| anyhow!("服务端任务不存在: {id}"))?;
        let ctx = serde_json::from_str(&row.1).unwrap_or(None);
        let policy = serde_json::from_str(&row.2).unwrap_or_default();
        let model_msgs = serde_json::from_str(&row.4).unwrap_or_default();
        Ok((row.0, ctx, policy, row.3, model_msgs))
    }

    pub fn save_task_state(
        &self,
        id: &str,
        status: &str,
        question: Option<&str>,
        result: Option<&str>,
        checkpoint: Option<&Value>,
        model_messages: Option<&[Value]>,
    ) -> Result<()> {
        let now = now_iso();
        let conn = self.conn.lock().unwrap();
        let cp_json = checkpoint.map(|v| v.to_string());
        if let Some(msgs) = model_messages {
            let msgs_json = serde_json::to_string(msgs)?;
            conn.execute(
                "UPDATE server_tasks SET status=?2, question=?3, result=?4, checkpoint_json=?5, model_messages_json=?6, updated_at=?7 WHERE id=?1",
                params![id, status, question, result, cp_json, msgs_json, now],
            )?;
        } else {
            conn.execute(
                "UPDATE server_tasks SET status=?2, question=?3, result=?4, checkpoint_json=?5, updated_at=?6 WHERE id=?1",
                params![id, status, question, result, cp_json, now],
            )?;
        }
        Ok(())
    }

    pub fn append_task_message(&self, id: &str, role: &str, content: &str, meta_json: &str) -> Result<()> {
        let now = now_iso();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO server_task_messages(task_id, role, content, meta_json, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![id, role, content, meta_json, now],
        )?;
        conn.execute(
            "UPDATE server_tasks SET updated_at=?2 WHERE id=?1",
            params![id, now],
        )?;
        Ok(())
    }

    pub fn update_task_last_msg_id(&self, id: &str, last_msg_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE server_tasks SET last_msg_id=?2 WHERE id=?1",
            params![id, last_msg_id],
        )?;
        Ok(())
    }

    // ---- Server Direct Chat Sessions (isolated from desktop local chat!) ----

    /// Claim before invoking tools: a redelivered IM event must not replay side effects.
    #[cfg(test)]
    pub(crate) fn claim_feishu_message(&self, session: &str, message: &str) -> Result<bool> {
        self.claim_feishu_message_with_title(session, "飞书私信", message)
    }

    pub(crate) fn claim_feishu_message_with_title(
        &self,
        session: &str,
        title: &str,
        message: &str,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let fresh = tx.execute(
            "INSERT OR IGNORE INTO feishu_received(message_id) VALUES(?1)",
            params![message],
        )? == 1;
        if fresh {
            tx.execute(
                "INSERT OR IGNORE INTO server_chat_sessions(id,title,created_at,updated_at)
                 VALUES(?1,?2,?3,?3)",
                params![session, title, now_iso()],
            )?;
        }
        tx.commit()?;
        Ok(fresh)
    }

    #[cfg(test)]
    pub(crate) fn save_feishu_turn(&self, session: &str, question: &str, answer: &str, reasoning: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let now = now_iso();
        tx.execute(
            "INSERT INTO server_chat_messages(session_id,role,content,reasoning,created_at)
             VALUES(?1,'user',?2,'',?5), (?1,'assistant',?3,?4,?5)",
            params![session, question, answer, reasoning, now],
        )?;
        tx.execute("UPDATE server_chat_sessions SET updated_at=?2 WHERE id=?1", params![session, now])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn ensure_feishu_session(
        &self,
        session_id: &str,
        title: &str,
        now: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO server_chat_sessions(id,title,created_at,updated_at)
             VALUES(?1,?2,?3,?3)",
            params![session_id, title, now],
        )?;
        Ok(())
    }

    pub(crate) fn create_feishu_segment(
        &self,
        session_id: &str,
        user_hash: &str,
        day_key: &str,
        parent_segment_id: Option<i64>,
        now: &str,
    ) -> Result<FeishuSegment> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let title = format!("飞书私信 · {day_key}");
        tx.execute(
            "INSERT OR IGNORE INTO server_chat_sessions(id,title,created_at,updated_at)
             VALUES(?1,?2,?3,?3)",
            params![session_id, title, now],
        )?;
        let seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM feishu_segments WHERE user_hash=?1 AND day_key=?2",
                params![user_hash, day_key],
                |r| r.get(0),
            )?;
        tx.execute(
            "INSERT INTO feishu_segments(session_id, user_hash, day_key, seq, title, summary, parent_segment_id, started_at, last_active_at, closed)
             VALUES(?1, ?2, ?3, ?4, '', '', ?5, ?6, ?6, 0)",
            params![session_id, user_hash, day_key, seq, parent_segment_id, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(FeishuSegment {
            id,
            session_id: session_id.to_string(),
            user_hash: user_hash.to_string(),
            day_key: day_key.to_string(),
            seq,
            title: String::new(),
            summary: String::new(),
            parent_segment_id,
            started_at: now.to_string(),
            last_active_at: now.to_string(),
            closed: false,
            msg_count: 0,
        })
    }

    pub(crate) fn get_feishu_segment(&self, segment_id: i64) -> Result<Option<FeishuSegment>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
                    s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
                    (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
             FROM feishu_segments s WHERE s.id = ?1",
            params![segment_id],
            map_feishu_segment,
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn list_feishu_segments_for_day(
        &self,
        user_hash: &str,
        day_key: &str,
    ) -> Result<Vec<FeishuSegment>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
                    s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
                    (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
             FROM feishu_segments s
             WHERE s.user_hash = ?1 AND s.day_key = ?2
             ORDER BY s.seq ASC",
        )?;
        let rows = stmt
            .query_map(params![user_hash, day_key], map_feishu_segment)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub(crate) fn latest_feishu_segment_for_day(
        &self,
        user_hash: &str,
        day_key: &str,
    ) -> Result<Option<FeishuSegment>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
                    s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
                    (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
             FROM feishu_segments s
             WHERE s.user_hash = ?1 AND s.day_key = ?2
             ORDER BY s.seq DESC LIMIT 1",
            params![user_hash, day_key],
            map_feishu_segment,
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn latest_non_empty_feishu_segment(
        &self,
        user_hash: &str,
    ) -> Result<Option<FeishuSegment>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
                    s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
                    (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id) AS cnt
             FROM feishu_segments s
             WHERE s.user_hash = ?1
               AND EXISTS (SELECT 1 FROM server_chat_messages m WHERE m.segment_id = s.id)
             ORDER BY s.last_active_at DESC, s.id DESC LIMIT 1",
            params![user_hash],
            map_feishu_segment,
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn close_feishu_segments_for_day(&self, user_hash: &str, day_key: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE feishu_segments SET closed = 1 WHERE user_hash = ?1 AND day_key = ?2 AND closed = 0",
            params![user_hash, day_key],
        )?;
        Ok(n)
    }

    pub(crate) fn reactivate_feishu_segment(&self, segment_id: i64, now: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE feishu_segments SET closed = 0, last_active_at = ?2 WHERE id = ?1",
            params![segment_id, now],
        )?;
        Ok(())
    }

    pub(crate) fn load_segment_messages(
        &self,
        segment_id: i64,
        limit: usize,
    ) -> Result<Vec<ServerChatMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, role, content, reasoning, created_at
             FROM server_chat_messages WHERE segment_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![segment_id, limit as i64], |r| {
                Ok(ServerChatMessage {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    reasoning: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn save_feishu_segment_turn(
        &self,
        session_id: &str,
        segment_id: i64,
        user_msg_id: &str,
        question: &str,
        answer: &str,
        reasoning: &str,
        paused_for_continue: bool,
        now: &str,
    ) -> Result<(i64, i64)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO server_chat_messages(session_id, role, content, reasoning, created_at, segment_id, external_msg_id)
             VALUES(?1, 'user', ?2, '', ?3, ?4, ?5)",
            params![session_id, question, now, segment_id, user_msg_id],
        )?;
        let user_row_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO server_chat_messages(session_id, role, content, reasoning, created_at, segment_id, external_msg_id)
             VALUES(?1, 'assistant', ?2, ?3, ?4, ?5, '')",
            params![session_id, answer, reasoning, now, segment_id],
        )?;
        let assistant_row_id = tx.last_insert_rowid();

        if !user_msg_id.is_empty() {
            tx.execute(
                "INSERT OR REPLACE INTO feishu_msg_links(feishu_message_id, session_id, segment_id, chat_message_id, role, created_at)
                 VALUES(?1, ?2, ?3, ?4, 'user', ?5)",
                params![user_msg_id, session_id, segment_id, user_row_id, now],
            )?;
        }

        let seg_title = compact_inline(question, 36);
        let mut seg_summary = compact_inline(answer, 80);
        if paused_for_continue {
            if seg_summary.is_empty() {
                seg_summary = "[已达最大执行步数，待确认继续]".into();
            } else {
                seg_summary = format!("[待确认继续] {seg_summary}");
            }
        }
        tx.execute(
            "UPDATE feishu_segments
             SET title = CASE WHEN title = '' THEN ?2 ELSE title END,
                 summary = CASE WHEN ?3 != '' THEN ?3 ELSE summary END,
                 last_active_at = ?4,
                 closed = 0
             WHERE id = ?1",
            params![segment_id, seg_title, seg_summary, now],
        )?;
        tx.execute(
            "UPDATE server_chat_sessions SET updated_at = ?2 WHERE id = ?1",
            params![session_id, now],
        )?;
        tx.commit()?;
        Ok((user_row_id, assistant_row_id))
    }

    pub(crate) fn link_feishu_messages(
        &self,
        session_id: &str,
        segment_id: i64,
        chat_message_id: Option<i64>,
        role: &str,
        feishu_message_ids: &[String],
    ) -> Result<()> {
        if feishu_message_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let now = now_iso();
        for fid in feishu_message_ids {
            if fid.trim().is_empty() {
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO feishu_msg_links(feishu_message_id, session_id, segment_id, chat_message_id, role, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![fid, session_id, segment_id, chat_message_id, role, now],
            )?;
        }
        if let (Some(cid), Some(first_id)) = (chat_message_id, feishu_message_ids.first()) {
            let _ = tx.execute(
                "UPDATE server_chat_messages SET external_msg_id = ?2 WHERE id = ?1 AND external_msg_id = ''",
                params![cid, first_id],
            );
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn lookup_feishu_msg_link(&self, feishu_message_id: &str) -> Result<Option<FeishuMsgLink>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT l.feishu_message_id, l.session_id, l.segment_id, l.chat_message_id, l.role, m.content
             FROM feishu_msg_links l
             LEFT JOIN server_chat_messages m ON m.id = l.chat_message_id
             WHERE l.feishu_message_id = ?1",
            params![feishu_message_id],
            |r| {
                let raw_content: Option<String> = r.get(5)?;
                Ok(FeishuMsgLink {
                    feishu_message_id: r.get(0)?,
                    session_id: r.get(1)?,
                    segment_id: r.get(2)?,
                    chat_message_id: r.get(3)?,
                    role: r.get(4)?,
                    content_preview: raw_content.map(|c| compact_inline(&c, 200)),
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn recall_feishu_history(
        &self,
        user_hash: &str,
        default_day_key: &str,
        date: Option<&str>,
        segment_seq: Option<i64>,
        keyword: Option<&str>,
        limit: usize,
    ) -> Result<String> {
        let limit = limit.clamp(1, 30);
        let conn = self.conn.lock().unwrap();

        // 1. 若指定了关键词，跨当前用户的全部飞书历史（含按天会话与升级前旧单会话）检索
        if let Some(kw) = keyword.map(str::trim).filter(|s| !s.is_empty()) {
            let pattern = format!("%{kw}%");
            let exact_legacy = format!("feishu_{user_hash}");
            let daily_prefix = format!("feishu_{user_hash}_%");
            let day_session = date
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|d| format!("feishu_{user_hash}_{d}"));

            let mut rows_out = Vec::new();
            if let Some(sess) = day_session {
                let mut stmt = conn.prepare(
                    "SELECT m.session_id, COALESCE(s.day_key, ''), COALESCE(s.seq, 0), m.role, m.content, m.created_at
                     FROM server_chat_messages m
                     LEFT JOIN feishu_segments s ON s.id = m.segment_id
                     WHERE m.session_id = ?1 AND m.content LIKE ?2
                     ORDER BY m.id DESC LIMIT ?3",
                )?;
                let iter = stmt.query_map(params![sess, pattern, limit as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })?;
                for row in iter {
                    rows_out.push(row?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT m.session_id, COALESCE(s.day_key, ''), COALESCE(s.seq, 0), m.role, m.content, m.created_at
                     FROM server_chat_messages m
                     LEFT JOIN feishu_segments s ON s.id = m.segment_id
                     WHERE (m.session_id = ?1 OR m.session_id LIKE ?2) AND m.content LIKE ?3
                     ORDER BY m.id DESC LIMIT ?4",
                )?;
                let iter = stmt.query_map(params![exact_legacy, daily_prefix, pattern, limit as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })?;
                for row in iter {
                    rows_out.push(row?);
                }
            }
            if rows_out.is_empty() {
                return Ok(format!("未找到包含关键词「{kw}」的飞书历史记录。"));
            }
            rows_out.reverse();
            let mut out = format!("找到 {} 条匹配关键词「{}」的飞书历史记录：\n", rows_out.len(), kw);
            for (sess, day, seq, role, content, ts) in rows_out {
                let tag = if !day.is_empty() && seq > 0 {
                    format!("{day} #{seq}")
                } else {
                    sess
                };
                out.push_str(&format!(
                    "\n[{} | {} | {}]\n{}\n",
                    tag,
                    ts,
                    role,
                    content.chars().take(1200).collect::<String>()
                ));
            }
            return Ok(out);
        }

        let target_day = date
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_day_key);

        // 2. 指定了片段序号：拉取该片段详细对话
        if let Some(seq) = segment_seq {
            let seg: Option<FeishuSegment> = conn
                .query_row(
                    "SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
                            s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
                            (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
                     FROM feishu_segments s
                     WHERE s.user_hash = ?1 AND s.day_key = ?2 AND s.seq = ?3",
                    params![user_hash, target_day, seq],
                    map_feishu_segment,
                )
                .optional()?;
            let Some(seg) = seg else {
                return Ok(format!("未找到 {target_day} 的话题 #{seq}。"));
            };
            let mut stmt = conn.prepare(
                "SELECT role, content, created_at FROM server_chat_messages
                 WHERE segment_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let mut msgs: Vec<(String, String, String)> = stmt
                .query_map(params![seg.id, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            msgs.reverse();
            if msgs.is_empty() {
                return Ok(format!("{target_day} 话题 #{seq} 暂无消息记录。"));
            }
            let mut out = format!(
                "【{} 话题 #{}：{}】（共 {} 条，展示最近 {} 条）\n",
                target_day,
                seq,
                if seg.title.is_empty() { "未命名" } else { &seg.title },
                seg.msg_count,
                msgs.len()
            );
            for (role, content, ts) in msgs {
                out.push_str(&format!(
                    "\n[{} | {}]\n{}\n",
                    ts,
                    role,
                    content.chars().take(2000).collect::<String>()
                ));
            }
            return Ok(out);
        }

        // 3. 仅指定日期（或无参数）：列出该日期的全部话题片段摘要
        let mut stmt = conn.prepare(
            "SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
                    s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
                    (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
             FROM feishu_segments s
             WHERE s.user_hash = ?1 AND s.day_key = ?2
             ORDER BY s.seq ASC LIMIT ?3",
        )?;
        let segs: Vec<FeishuSegment> = stmt
            .query_map(params![user_hash, target_day, limit as i64], map_feishu_segment)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if segs.is_empty() {
            // 若查不到按天片段，再提示近期有哪些日期有记录
            let mut dstmt = conn.prepare(
                "SELECT DISTINCT day_key FROM feishu_segments WHERE user_hash = ?1 ORDER BY day_key DESC LIMIT 7",
            )?;
            let days: Vec<String> = dstmt
                .query_map(params![user_hash], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if days.is_empty() {
                return Ok(format!("{target_day} 暂无飞书分段会话记录。"));
            }
            return Ok(format!(
                "{target_day} 暂无飞书会话记录。最近有记录的日期：{}。",
                days.join("、")
            ));
        }
        let mut out = format!("【{target_day} 飞书话题片段列表】（可用 date + segment_seq 查阅详情）：\n");
        for s in segs {
            let turns = s.msg_count / 2;
            out.push_str(&format!(
                "- #{} ({} ~ {}, {}轮) 主题：{} | 摘要：{}\n",
                s.seq,
                s.started_at,
                s.last_active_at,
                turns.max(1),
                if s.title.is_empty() { "未命名" } else { &s.title },
                if s.summary.is_empty() { "（无）" } else { &s.summary }
            ));
        }
        Ok(out)
    }

    pub fn create_chat_session(&self, title: Option<&str>) -> Result<ServerChatSession> {
        let id = format!("srvchat_{}", uuid::Uuid::new_v4().simple());
        let title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("新服务端会话")
            .to_string();
        let now = now_iso();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO server_chat_sessions(id, title, created_at, updated_at) VALUES(?1, ?2, ?3, ?3)",
            params![id, title, now],
        )?;
        Ok(ServerChatSession {
            id,
            title,
            created_at: now.clone(),
            updated_at: now,
            msg_count: 0,
        })
    }

    pub fn list_chat_sessions(&self) -> Result<Vec<ServerChatSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.title, s.created_at, s.updated_at, COUNT(m.id)
             FROM server_chat_sessions s
             LEFT JOIN server_chat_messages m ON m.session_id = s.id
             GROUP BY s.id
             ORDER BY s.updated_at DESC LIMIT 100",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ServerChatSession {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    created_at: r.get(2)?,
                    updated_at: r.get(3)?,
                    msg_count: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_chat_session(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM server_chat_sessions WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn load_chat_messages(&self, session_id: &str, limit: usize) -> Result<Vec<ServerChatMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, role, content, reasoning, created_at
             FROM server_chat_messages WHERE session_id=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![session_id, limit as i64], |r| {
                Ok(ServerChatMessage {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    role: r.get(2)?,
                    content: r.get(3)?,
                    reasoning: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    pub fn append_chat_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        reasoning: &str,
    ) -> Result<i64> {
        let now = now_iso();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO server_chat_messages(session_id, role, content, reasoning, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![session_id, role, content, reasoning, now],
        )?;
        let msg_id = conn.last_insert_rowid();
        // 第一条用户消息自动更新默认标题
        if role == "user" {
            let short: String = content.trim().chars().take(24).collect();
            if !short.is_empty() {
                let _ = conn.execute(
                    "UPDATE server_chat_sessions SET title=?2, updated_at=?3 WHERE id=?1 AND title='新服务端会话'",
                    params![session_id, short, now],
                );
            }
        }
        conn.execute(
            "UPDATE server_chat_sessions SET updated_at=?2 WHERE id=?1",
            params![session_id, now],
        )?;
        Ok(msg_id)
    }

    // ---- Scheduled Job Runs & CLI Status ----

    pub fn record_job_run(&self, run: &JobRunRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO job_runs(id, job_id, job_name, runner_type, device_id, status, summary, output, started_at, finished_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
               status=excluded.status,
               summary=excluded.summary,
               output=excluded.output,
               finished_at=excluded.finished_at",
            params![
                run.id,
                run.job_id,
                run.job_name,
                run.runner_type,
                run.device_id,
                run.status,
                run.summary,
                run.output,
                run.started_at,
                run.finished_at
            ],
        )?;
        Ok(())
    }

    pub fn list_job_runs(&self, job_id: Option<&str>, limit: usize) -> Result<Vec<JobRunRecord>> {
        let conn = self.conn.lock().unwrap();
        if let Some(jid) = job_id {
            let mut stmt = conn.prepare(
                "SELECT id, job_id, job_name, runner_type, device_id, status, summary, output, started_at, finished_at
                 FROM job_runs WHERE job_id=?1 ORDER BY started_at DESC LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![jid, limit as i64], map_job_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, job_id, job_name, runner_type, device_id, status, summary, output, started_at, finished_at
                 FROM job_runs ORDER BY started_at DESC LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![limit as i64], map_job_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        }
    }

    pub fn save_cli_status(&self, status: &CliRuntimeStatus) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO cli_status(tool_id, host_kind, installed, version, auth_ok, message, checked_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(tool_id, host_kind) DO UPDATE SET
               installed=excluded.installed,
               version=excluded.version,
               auth_ok=excluded.auth_ok,
               message=excluded.message,
               checked_at=excluded.checked_at",
            params![
                status.tool_id,
                status.host_kind,
                status.installed as i32,
                status.version,
                status.auth_ok as i32,
                status.message,
                status.checked_at
            ],
        )?;
        Ok(())
    }

    pub fn list_cli_status(&self) -> Result<Vec<CliRuntimeStatus>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT tool_id, host_kind, installed, version, auth_ok, message, checked_at
             FROM cli_status ORDER BY tool_id ASC, host_kind ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(CliRuntimeStatus {
                    tool_id: r.get(0)?,
                    host_kind: r.get(1)?,
                    installed: r.get::<_, i32>(2)? != 0,
                    version: r.get(3)?,
                    auth_ok: r.get::<_, i32>(4)? != 0,
                    message: r.get(5)?,
                    checked_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

fn map_job_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRunRecord> {
    Ok(JobRunRecord {
        id: r.get(0)?,
        job_id: r.get(1)?,
        job_name: r.get(2)?,
        runner_type: r.get(3)?,
        device_id: r.get(4)?,
        status: r.get(5)?,
        summary: r.get(6)?,
        output: r.get(7)?,
        started_at: r.get(8)?,
        finished_at: r.get(9)?,
    })
}

fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS meta(
          key TEXT PRIMARY KEY,
          value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS devices(
          device_id TEXT PRIMARY KEY,
          device_name TEXT NOT NULL,
          platform TEXT NOT NULL DEFAULT '',
          arch TEXT NOT NULL DEFAULT '',
          token_hash TEXT NOT NULL,
          revoked INTEGER NOT NULL DEFAULT 0,
          last_seen_at TEXT NOT NULL,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_devices_token_hash ON devices(token_hash);

        CREATE TABLE IF NOT EXISTS web_sessions(
          token_hash TEXT PRIMARY KEY,
          created_by TEXT NOT NULL,
          expires_at TEXT NOT NULL,
          revoked INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS device_invites(
          token_hash TEXT PRIMARY KEY,
          created_by TEXT NOT NULL,
          expires_at TEXT NOT NULL,
          used_at TEXT,
          used_by_device_id TEXT,
          created_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sync_items(
          namespace TEXT NOT NULL,
          entity_id TEXT NOT NULL,
          rev INTEGER NOT NULL,
          op TEXT NOT NULL,
          payload TEXT NOT NULL DEFAULT '',
          updated_at TEXT NOT NULL,
          source_device_id TEXT NOT NULL DEFAULT '',
          PRIMARY KEY(namespace, entity_id)
        );
        CREATE INDEX IF NOT EXISTS idx_sync_items_rev ON sync_items(rev);

        CREATE TABLE IF NOT EXISTS server_tasks(
          id TEXT PRIMARY KEY,
          title TEXT NOT NULL,
          goal TEXT NOT NULL,
          origin_device_id TEXT NOT NULL DEFAULT '',
          origin_session_id INTEGER NOT NULL DEFAULT 0,
          status TEXT NOT NULL,
          question TEXT,
          result TEXT,
          checkpoint_json TEXT,
          context_json TEXT NOT NULL DEFAULT 'null',
          policy_json TEXT NOT NULL DEFAULT '{}',
          model_override TEXT NOT NULL DEFAULT '',
          last_msg_id INTEGER NOT NULL DEFAULT 0,
          model_messages_json TEXT NOT NULL DEFAULT '[]',
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS server_task_messages(
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          task_id TEXT NOT NULL REFERENCES server_tasks(id) ON DELETE CASCADE,
          role TEXT NOT NULL,
          content TEXT NOT NULL,
          meta_json TEXT NOT NULL DEFAULT '{}',
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_server_task_messages ON server_task_messages(task_id, id);

        CREATE TABLE IF NOT EXISTS feishu_received(message_id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS server_chat_sessions(
          id TEXT PRIMARY KEY,
          title TEXT NOT NULL,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS server_chat_messages(
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          session_id TEXT NOT NULL REFERENCES server_chat_sessions(id) ON DELETE CASCADE,
          role TEXT NOT NULL,
          content TEXT NOT NULL,
          reasoning TEXT NOT NULL DEFAULT '',
          created_at TEXT NOT NULL,
          segment_id INTEGER,
          external_msg_id TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_server_chat_messages ON server_chat_messages(session_id, id);

        CREATE TABLE IF NOT EXISTS feishu_segments(
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          session_id TEXT NOT NULL REFERENCES server_chat_sessions(id) ON DELETE CASCADE,
          user_hash TEXT NOT NULL,
          day_key TEXT NOT NULL,
          seq INTEGER NOT NULL,
          title TEXT NOT NULL DEFAULT '',
          summary TEXT NOT NULL DEFAULT '',
          parent_segment_id INTEGER,
          started_at TEXT NOT NULL,
          last_active_at TEXT NOT NULL,
          closed INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_feishu_segments_user_day ON feishu_segments(user_hash, day_key, seq);
        CREATE INDEX IF NOT EXISTS idx_feishu_segments_session ON feishu_segments(session_id, id);

        CREATE TABLE IF NOT EXISTS feishu_msg_links(
          feishu_message_id TEXT PRIMARY KEY,
          session_id TEXT NOT NULL,
          segment_id INTEGER NOT NULL,
          chat_message_id INTEGER,
          role TEXT NOT NULL,
          created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_feishu_msg_links_seg ON feishu_msg_links(segment_id);

        CREATE TABLE IF NOT EXISTS job_runs(
          id TEXT PRIMARY KEY,
          job_id TEXT NOT NULL,
          job_name TEXT NOT NULL DEFAULT '',
          runner_type TEXT NOT NULL,
          device_id TEXT NOT NULL DEFAULT '',
          status TEXT NOT NULL,
          summary TEXT NOT NULL DEFAULT '',
          output TEXT NOT NULL DEFAULT '',
          started_at TEXT NOT NULL,
          finished_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_job_runs_job ON job_runs(job_id, started_at DESC);

        CREATE TABLE IF NOT EXISTS cli_status(
          tool_id TEXT NOT NULL,
          host_kind TEXT NOT NULL,
          installed INTEGER NOT NULL DEFAULT 0,
          version TEXT NOT NULL DEFAULT '',
          auth_ok INTEGER NOT NULL DEFAULT 0,
          message TEXT NOT NULL DEFAULT '',
          checked_at TEXT NOT NULL,
          PRIMARY KEY(tool_id, host_kind)
        );
        "#,
    )?;
    ensure_column(conn, "server_chat_messages", "segment_id", "INTEGER")?;
    ensure_column(
        conn,
        "server_chat_messages",
        "external_msg_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_server_chat_messages_seg ON server_chat_messages(segment_id, id)",
        [],
    )?;
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, col: &str, def: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .any(|name| name == col);
    if !exists {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])?;
    }
    Ok(())
}

fn map_feishu_segment(r: &rusqlite::Row<'_>) -> rusqlite::Result<FeishuSegment> {
    Ok(FeishuSegment {
        id: r.get(0)?,
        session_id: r.get(1)?,
        user_hash: r.get(2)?,
        day_key: r.get(3)?,
        seq: r.get(4)?,
        title: r.get(5)?,
        summary: r.get(6)?,
        parent_segment_id: r.get(7)?,
        started_at: r.get(8)?,
        last_active_at: r.get(9)?,
        closed: r.get::<_, i32>(10)? != 0,
        msg_count: r.get(11)?,
    })
}

pub(crate) fn compact_inline(text: &str, max_chars: usize) -> String {
    let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in normalized.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_store() -> (PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("sg-srv-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir, Vault::new([42u8; 32])).unwrap();
        (dir, store)
    }

    #[test]
    fn device_invite_is_strictly_one_time() {
        let (dir, store) = temp_store();
        let inv = store.create_device_invite("laptop-1", 30).unwrap();
        assert!(inv.invite_token.starts_with("sginv_"));

        let req = RegisterDeviceRequest {
            bootstrap_token: String::new(),
            invite_token: Some(inv.invite_token.clone()),
            device_id: "home-pc-1".into(),
            device_name: "家里电脑".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
        };
        let first = store
            .register_device_with_invite(&req, &inv.invite_token)
            .unwrap();
        assert!(first.is_some());
        let dev_tok = first.unwrap().device_token;
        assert_eq!(
            store.verify_device_token(&dev_tok).unwrap().as_deref(),
            Some("home-pc-1")
        );

        // 二次使用同一个一次性邀请码必须被拒绝
        let second = store
            .register_device_with_invite(&req, &inv.invite_token)
            .unwrap();
        assert!(second.is_none());

        // Web 免密令牌不能用于设备导入
        let web = store.create_web_link_token("laptop-1", 24).unwrap();
        let rejected = store
            .register_device_with_invite(&req, &web.token)
            .unwrap();
        assert!(rejected.is_none());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plugin_settings_and_data_are_encrypted_at_rest() {
        let (dir, store) = temp_store();
        let now = now_iso();
        store
            .push_mutations(&SyncPushRequest {
                device_id: "laptop-1".into(),
                force_overwrite: true,
                mutations: vec![
                    SyncMutation {
                        namespace: SyncNamespace::PluginSettings,
                        entity_id: "plugin.oss-drive".into(),
                        op: SyncOp::Upsert,
                        payload: Some(json!({ "access_key_secret": "super-secret-ak" })),
                        updated_at: now.clone(),
                    },
                    SyncMutation {
                        namespace: SyncNamespace::PluginData,
                        entity_id: "oss-drive".into(),
                        op: SyncOp::Upsert,
                        payload: Some(json!({ "bookmarks": ["/docs"] })),
                        updated_at: now,
                    },
                ],
            })
            .unwrap();

        // 确认数据库原始载荷已加密，不含明文密钥
        {
            let conn = store.conn.lock().unwrap();
            let raw: String = conn
                .query_row(
                    "SELECT payload FROM sync_items WHERE namespace='plugin_settings' AND entity_id='plugin.oss-drive'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(raw.starts_with("enc:v1:"));
            assert!(!raw.contains("super-secret-ak"));
        }

        // 拉取时自动解密还原
        let pulled = store.pull_since(0, 50, None).unwrap();
        assert_eq!(pulled.items.len(), 2);
        let ps = pulled
            .items
            .iter()
            .find(|i| i.namespace == SyncNamespace::PluginSettings)
            .unwrap();
        assert_eq!(
            ps.payload.as_ref().unwrap()["access_key_secret"],
            "super-secret-ak"
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
