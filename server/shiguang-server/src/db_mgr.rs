use crate::ssh_mgr::SshManager;
use crate::store::{now_iso, Store};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::TryStreamExt;
use russh::Disconnect;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shiguang_protocol::*;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow, PgSslMode};
use sqlx::{Column, Connection, Executor, Row, TypeInfo, ValueRef};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_CONCURRENT_DB_OPS: usize = 8;
const CONNECT_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StoredDbMeta {
    pub id: String,
    pub name: String,
    pub db_type: String,
    pub env: String,
    pub group: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub ssl_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_server_id: Option<String>,
    pub read_only: bool,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
}

impl StoredDbMeta {
    fn to_summary(&self, has_password: bool) -> DatabaseProfileSummary {
        let db_type = normalize_db_type(&self.db_type);
        let port = if self.port == 0 {
            default_port_for(&db_type)
        } else {
            self.port
        };
        DatabaseProfileSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            db_type,
            env: if self.env.is_empty() {
                "dev".into()
            } else {
                self.env.clone()
            },
            group: self.group.clone(),
            host: self.host.clone(),
            port,
            database: self.database.clone(),
            username: self.username.clone(),
            ssl_mode: normalize_ssl_mode(&self.ssl_mode),
            ssh_server_id: self
                .ssh_server_id
                .clone()
                .filter(|s| !s.trim().is_empty()),
            read_only: self.read_only,
            note: self.note.clone(),
            last_used_at: self.last_used_at,
            has_password,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedDatabase {
    pub meta: StoredDbMeta,
    pub password: Option<String>,
}

/// 临时本地回环 SSH 隧道，Drop 时自动取消并释放资源。
struct SshTunnelGuard {
    local_port: u16,
    cancel: CancellationToken,
}

impl Drop for SshTunnelGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub struct DbManager {
    store: Arc<Store>,
    ssh: Arc<SshManager>,
    ws_tx: broadcast::Sender<WsServerEvent>,
    slots: Arc<Semaphore>,
}

impl DbManager {
    pub fn new(
        store: Arc<Store>,
        ssh: Arc<SshManager>,
        ws_tx: broadcast::Sender<WsServerEvent>,
    ) -> Self {
        Self {
            store,
            ssh,
            ws_tx,
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_DB_OPS)),
        }
    }

    // ---- CRUD（复用 SyncNamespace::Databases） ----

    fn parse_bundle(id: &str, val: Value) -> Option<LoadedDatabase> {
        let bundle: DatabaseSyncBundle = serde_json::from_value(val).ok()?;
        let mut meta: StoredDbMeta = serde_json::from_value(bundle.profile).ok()?;
        if meta.id.is_empty() {
            meta.id = id.to_string();
        }
        meta.db_type = normalize_db_type(&meta.db_type);
        if meta.port == 0 {
            meta.port = default_port_for(&meta.db_type);
        }
        meta.ssl_mode = normalize_ssl_mode(&meta.ssl_mode);
        meta.ssh_server_id = meta.ssh_server_id.filter(|s| !s.trim().is_empty());
        Some(LoadedDatabase {
            meta,
            password: bundle.password.filter(|s| !s.is_empty()),
        })
    }

    pub fn load_database(&self, db_id: &str) -> Result<LoadedDatabase> {
        let rows = self.store.list_namespace_active(SyncNamespace::Databases)?;
        for (id, val, _) in rows {
            if id == db_id {
                if let Some(loaded) = Self::parse_bundle(&id, val) {
                    return Ok(loaded);
                }
            }
        }
        bail!("未找到数据库连接（id={db_id}）")
    }

    pub fn list_databases(&self) -> Result<Vec<DatabaseProfileSummary>> {
        let rows = self.store.list_namespace_active(SyncNamespace::Databases)?;
        let mut list: Vec<DatabaseProfileSummary> = rows
            .into_iter()
            .filter_map(|(id, val, _)| Self::parse_bundle(&id, val))
            .map(|d| d.meta.to_summary(d.password.is_some()))
            .collect();
        list.sort_by(|a, b| {
            a.env
                .cmp(&b.env)
                .then_with(|| a.group.cmp(&b.group))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(list)
    }

    pub fn get_database(&self, db_id: &str) -> Result<Option<DatabaseProfileSummary>> {
        match self.load_database(db_id) {
            Ok(d) => Ok(Some(d.meta.to_summary(d.password.is_some()))),
            Err(_) => Ok(None),
        }
    }

    fn save_bundle(&self, loaded: &LoadedDatabase) -> Result<()> {
        let bundle = DatabaseSyncBundle {
            profile: serde_json::to_value(&loaded.meta)?,
            password: loaded.password.clone(),
        };
        let req = SyncPushRequest {
            device_id: "server".into(),
            force_overwrite: true,
            mutations: vec![SyncMutation {
                namespace: SyncNamespace::Databases,
                entity_id: loaded.meta.id.clone(),
                op: SyncOp::Upsert,
                payload: Some(serde_json::to_value(&bundle)?),
                updated_at: now_iso(),
            }],
        };
        let (resp, dirty) = self.store.push_mutations(&req)?;
        let _ = self.ws_tx.send(WsServerEvent::SyncDirty {
            latest_rev: resp.latest_rev,
            namespaces: dirty,
            source_device_id: "server".into(),
        });
        Ok(())
    }

    pub fn create_database(&self, req: UpsertDatabaseRequest) -> Result<DatabaseProfileSummary> {
        let host = req.host.trim();
        let username = req.username.trim();
        if host.is_empty() || username.is_empty() {
            bail!("host 和 username 不能为空");
        }
        let db_type = normalize_db_type(&req.db_type);
        let port = if req.port == 0 {
            default_port_for(&db_type)
        } else {
            req.port
        };
        let id = Uuid::new_v4().to_string();
        let name = if req.name.trim().is_empty() {
            if req.database.trim().is_empty() {
                format!("{db_type}@{host}:{port}")
            } else {
                format!("{} ({})", req.database.trim(), host)
            }
        } else {
            req.name.trim().to_string()
        };
        let loaded = LoadedDatabase {
            meta: StoredDbMeta {
                id,
                name,
                db_type,
                env: if req.env.trim().is_empty() {
                    "dev".into()
                } else {
                    req.env.trim().to_string()
                },
                group: req.group.trim().to_string(),
                host: host.to_string(),
                port,
                database: req.database.trim().to_string(),
                username: username.to_string(),
                ssl_mode: normalize_ssl_mode(&req.ssl_mode),
                ssh_server_id: req.ssh_server_id.filter(|s| !s.trim().is_empty()),
                read_only: req.read_only,
                note: req.note,
                last_used_at: None,
            },
            password: req.password.filter(|s| !s.is_empty()),
        };
        self.save_bundle(&loaded)?;
        Ok(loaded.meta.to_summary(loaded.password.is_some()))
    }

    pub fn update_database(
        &self,
        db_id: &str,
        req: UpsertDatabaseRequest,
    ) -> Result<DatabaseProfileSummary> {
        let mut loaded = self.load_database(db_id)?;
        if !req.name.trim().is_empty() {
            loaded.meta.name = req.name.trim().to_string();
        }
        if !req.db_type.trim().is_empty() {
            loaded.meta.db_type = normalize_db_type(&req.db_type);
        }
        if !req.env.trim().is_empty() {
            loaded.meta.env = req.env.trim().to_string();
        }
        loaded.meta.group = req.group.trim().to_string();
        if !req.host.trim().is_empty() {
            loaded.meta.host = req.host.trim().to_string();
        }
        if req.port > 0 {
            loaded.meta.port = req.port;
        }
        loaded.meta.database = req.database.trim().to_string();
        if !req.username.trim().is_empty() {
            loaded.meta.username = req.username.trim().to_string();
        }
        if !req.ssl_mode.trim().is_empty() {
            loaded.meta.ssl_mode = normalize_ssl_mode(&req.ssl_mode);
        }
        loaded.meta.ssh_server_id = req.ssh_server_id.filter(|s| !s.trim().is_empty());
        loaded.meta.read_only = req.read_only;
        loaded.meta.note = req.note;
        if let Some(pw) = req.password {
            loaded.password = if pw.is_empty() { None } else { Some(pw) };
        }
        self.save_bundle(&loaded)?;
        Ok(loaded.meta.to_summary(loaded.password.is_some()))
    }

    pub fn delete_database(&self, db_id: &str) -> Result<()> {
        let _ = self.load_database(db_id)?;
        let req = SyncPushRequest {
            device_id: "server".into(),
            force_overwrite: true,
            mutations: vec![SyncMutation {
                namespace: SyncNamespace::Databases,
                entity_id: db_id.to_string(),
                op: SyncOp::Delete,
                payload: None,
                updated_at: now_iso(),
            }],
        };
        let (resp, dirty) = self.store.push_mutations(&req)?;
        let _ = self.ws_tx.send(WsServerEvent::SyncDirty {
            latest_rev: resp.latest_rev,
            namespaces: dirty,
            source_device_id: "server".into(),
        });
        Ok(())
    }

    // ---- SSH 隧道建立 ----

    async fn open_tunnel(
        &self,
        ssh_server_id: &str,
        target_host: &str,
        target_port: u16,
    ) -> Result<SshTunnelGuard> {
        let (_, handle) = self
            .ssh
            .connect_session(ssh_server_id)
            .await
            .with_context(|| format!("建立数据库 SSH 隧道失败（server_id={ssh_server_id}）"))?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("绑定本地 SSH 隧道端口失败")?;
        let local_port = listener.local_addr()?.port();
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let host = target_host.to_string();

        tokio::spawn(async move {
            let handle = Arc::new(handle);
            loop {
                tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    accept_res = listener.accept() => {
                        let Ok((mut tcp_stream, _)) = accept_res else {
                            break;
                        };
                        let h = handle.clone();
                        let dst_host = host.clone();
                        tokio::spawn(async move {
                            if let Ok(channel) = h
                                .channel_open_direct_tcpip(dst_host, target_port as u32, "127.0.0.1", local_port as u32)
                                .await
                            {
                                let mut ssh_stream = channel.into_stream();
                                let _ = tokio::io::copy_bidirectional(&mut tcp_stream, &mut ssh_stream).await;
                            }
                        });
                    }
                }
            }
            let _ = handle
                .disconnect(Disconnect::ByApplication, "db tunnel closed", "en")
                .await;
        });

        Ok(SshTunnelGuard { local_port, cancel })
    }

    async fn resolve_endpoint(
        &self,
        loaded: &LoadedDatabase,
    ) -> Result<(String, u16, Option<SshTunnelGuard>)> {
        if let Some(ref ssh_id) = loaded.meta.ssh_server_id {
            let guard = self
                .open_tunnel(ssh_id, &loaded.meta.host, loaded.meta.port)
                .await?;
            let port = guard.local_port;
            Ok(("127.0.0.1".into(), port, Some(guard)))
        } else {
            Ok((loaded.meta.host.clone(), loaded.meta.port, None))
        }
    }

    async fn connect_mysql(
        &self,
        loaded: &LoadedDatabase,
        override_db: Option<&str>,
    ) -> Result<(MySqlConnection, Option<SshTunnelGuard>)> {
        let (host, port, tunnel) = self.resolve_endpoint(loaded).await?;
        let mut opts = MySqlConnectOptions::new()
            .host(&host)
            .port(port)
            .username(&loaded.meta.username);
        if let Some(ref pw) = loaded.password {
            opts = opts.password(pw);
        }
        let db_name = override_db
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let d = loaded.meta.database.trim();
                (!d.is_empty()).then_some(d)
            });
        if let Some(db) = db_name {
            opts = opts.database(db);
        }
        opts = opts.ssl_mode(match loaded.meta.ssl_mode.as_str() {
            "disabled" => MySqlSslMode::Disabled,
            "required" => MySqlSslMode::Required,
            _ => MySqlSslMode::Preferred,
        });
        let conn = tokio::time::timeout(
            Duration::from_secs(CONNECT_TIMEOUT_SECS),
            MySqlConnection::connect_with(&opts),
        )
        .await
        .map_err(|_| anyhow!("MySQL 连接超时（{CONNECT_TIMEOUT_SECS}s）"))?
        .map_err(|e| anyhow!("MySQL 连接失败：{e}"))?;
        Ok((conn, tunnel))
    }

    async fn connect_postgres(
        &self,
        loaded: &LoadedDatabase,
        override_db: Option<&str>,
    ) -> Result<(PgConnection, Option<SshTunnelGuard>)> {
        let (host, port, tunnel) = self.resolve_endpoint(loaded).await?;
        let mut opts = PgConnectOptions::new()
            .host(&host)
            .port(port)
            .username(&loaded.meta.username);
        if let Some(ref pw) = loaded.password {
            opts = opts.password(pw);
        }
        let db_name = override_db
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let d = loaded.meta.database.trim();
                (!d.is_empty()).then_some(d)
            });
        if let Some(db) = db_name {
            opts = opts.database(db);
        }
        opts = opts.ssl_mode(match loaded.meta.ssl_mode.as_str() {
            "disabled" => PgSslMode::Disable,
            "required" => PgSslMode::Require,
            _ => PgSslMode::Prefer,
        });
        let conn = tokio::time::timeout(
            Duration::from_secs(CONNECT_TIMEOUT_SECS),
            PgConnection::connect_with(&opts),
        )
        .await
        .map_err(|_| anyhow!("PostgreSQL 连接超时（{CONNECT_TIMEOUT_SECS}s）"))?
        .map_err(|e| anyhow!("PostgreSQL 连接失败：{e}"))?;
        Ok((conn, tunnel))
    }

    // ---- 测试连接 ----

    pub async fn test_connection(&self, db_id: &str) -> TestDatabaseResponse {
        let started = Instant::now();
        let loaded = match self.load_database(db_id) {
            Ok(d) => d,
            Err(e) => {
                return TestDatabaseResponse {
                    ok: false,
                    version: String::new(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    via_ssh_tunnel: false,
                    message: e.to_string(),
                };
            }
        };
        let via_tunnel = loaded.meta.ssh_server_id.is_some();
        let res: Result<String> = match loaded.meta.db_type.as_str() {
            "postgres" => match self.connect_postgres(&loaded, None).await {
                Ok((mut conn, _tunnel)) => {
                    let v: Result<String, _> = sqlx::query_scalar("SELECT version()")
                        .fetch_one(&mut conn)
                        .await;
                    let _ = conn.close().await;
                    v.map_err(|e| anyhow!("探活查询失败：{e}"))
                }
                Err(e) => Err(e),
            },
            _ => match self.connect_mysql(&loaded, None).await {
                Ok((mut conn, _tunnel)) => {
                    let v: Result<String, _> = sqlx::query_scalar("SELECT VERSION()")
                        .fetch_one(&mut conn)
                        .await;
                    let _ = conn.close().await;
                    v.map_err(|e| anyhow!("探活查询失败：{e}"))
                }
                Err(e) => Err(e),
            },
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        match res {
            Ok(version) => TestDatabaseResponse {
                ok: true,
                version: version.chars().take(120).collect(),
                latency_ms,
                via_ssh_tunnel: via_tunnel,
                message: format!(
                    "连接成功（{}{}，耗时 {}ms）",
                    loaded.meta.db_type,
                    if via_tunnel { "，经 SSH 隧道" } else { "" },
                    latency_ms
                ),
            },
            Err(e) => TestDatabaseResponse {
                ok: false,
                version: String::new(),
                latency_ms,
                via_ssh_tunnel: via_tunnel,
                message: e.to_string(),
            },
        }
    }

    // ---- 列出数据库 / 表 / 表结构 ----

    pub async fn list_tables(
        &self,
        db_id: &str,
        override_db: Option<&str>,
    ) -> Result<DbTablesResponse> {
        let _permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("获取数据库执行槽位失败"))?;
        let loaded = self.load_database(db_id)?;
        match loaded.meta.db_type.as_str() {
            "postgres" => {
                let (mut conn, _tunnel) = self.connect_postgres(&loaded, override_db).await?;
                let current_db: String = sqlx::query_scalar("SELECT current_database()")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap_or_else(|_| loaded.meta.database.clone());
                let rows = sqlx::query(
                    "SELECT n.nspname AS schema_name,
                            c.relname AS table_name,
                            CASE c.relkind
                              WHEN 'r' THEN 'TABLE'
                              WHEN 'p' THEN 'PARTITIONED TABLE'
                              WHEN 'v' THEN 'VIEW'
                              WHEN 'm' THEN 'MATERIALIZED VIEW'
                              ELSE 'OTHER'
                            END AS table_type,
                            GREATEST(c.reltuples::bigint, 0) AS row_estimate,
                            COALESCE(obj_description(c.oid, 'pg_class'), '') AS comment
                     FROM pg_class c
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE c.relkind IN ('r', 'p', 'v', 'm')
                       AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
                     ORDER BY n.nspname, c.relname
                     LIMIT 2000",
                )
                .fetch_all(&mut conn)
                .await
                .map_err(|e| anyhow!("查询 PostgreSQL 表列表失败：{e}"))?;
                let tables = rows
                    .into_iter()
                    .map(|r| DbTableInfo {
                        schema: r.try_get("schema_name").unwrap_or_default(),
                        name: r.try_get("table_name").unwrap_or_default(),
                        table_type: r.try_get("table_type").unwrap_or_default(),
                        row_estimate: r.try_get::<i64, _>("row_estimate").ok(),
                        comment: r.try_get("comment").unwrap_or_default(),
                    })
                    .collect();
                let _ = conn.close().await;
                Ok(DbTablesResponse {
                    database: current_db,
                    tables,
                })
            }
            _ => {
                let (mut conn, _tunnel) = self.connect_mysql(&loaded, override_db).await?;
                let target_db = override_db
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        let d = loaded.meta.database.trim();
                        (!d.is_empty()).then_some(d.to_string())
                    });
                let current_db = match target_db {
                    Some(d) => d,
                    None => sqlx::query_scalar::<_, Option<String>>("SELECT DATABASE()")
                        .fetch_one(&mut conn)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default(),
                };
                if current_db.is_empty() {
                    let _ = conn.close().await;
                    bail!("当前连接未指定默认数据库名，请先配置 database 或在请求中传入 database 参数");
                }
                let rows = sqlx::query(
                    "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE,
                            CAST(COALESCE(TABLE_ROWS, 0) AS SIGNED) AS ROW_EST,
                            COALESCE(TABLE_COMMENT, '') AS TABLE_COMMENT
                     FROM information_schema.TABLES
                     WHERE TABLE_SCHEMA = ?
                     ORDER BY TABLE_NAME
                     LIMIT 2000",
                )
                .bind(&current_db)
                .fetch_all(&mut conn)
                .await
                .map_err(|e| anyhow!("查询 MySQL 表列表失败：{e}"))?;
                let tables = rows
                    .into_iter()
                    .map(|r| DbTableInfo {
                        schema: mysql_get_string(&r, 0),
                        name: mysql_get_string(&r, 1),
                        table_type: mysql_get_string(&r, 2),
                        row_estimate: r.try_get::<i64, _>(3).ok(),
                        comment: mysql_get_string(&r, 4),
                    })
                    .collect();
                let _ = conn.close().await;
                Ok(DbTablesResponse {
                    database: current_db,
                    tables,
                })
            }
        }
    }

    pub async fn get_table_schema(
        &self,
        db_id: &str,
        table: &str,
        schema: Option<&str>,
    ) -> Result<DbSchemaResponse> {
        let table = table.trim();
        if table.is_empty() {
            bail!("table 不能为空");
        }
        let _permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("获取数据库执行槽位失败"))?;
        let loaded = self.load_database(db_id)?;
        match loaded.meta.db_type.as_str() {
            "postgres" => {
                let (mut conn, _tunnel) = self.connect_postgres(&loaded, None).await?;
                let target_schema = schema
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("public")
                    .to_string();
                let col_rows = sqlx::query(
                    "SELECT a.attname AS column_name,
                            pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
                            NOT a.attnotnull AS is_nullable,
                            COALESCE(pk.is_pk, false) AS is_pk,
                            pg_get_expr(ad.adbin, ad.adrelid) AS default_value,
                            COALESCE(col_description(c.oid, a.attnum), '') AS comment
                     FROM pg_class c
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                     JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                     LEFT JOIN pg_attrdef ad ON ad.adrelid = c.oid AND ad.adnum = a.attnum
                     LEFT JOIN (
                         SELECT unnest(conkey) AS attnum, true AS is_pk
                         FROM pg_constraint
                         WHERE contype = 'p'
                           AND conrelid = (
                               SELECT c2.oid FROM pg_class c2
                               JOIN pg_namespace n2 ON n2.oid = c2.relnamespace
                               WHERE n2.nspname = $1 AND c2.relname = $2
                               LIMIT 1
                           )
                     ) pk ON pk.attnum = a.attnum
                     WHERE n.nspname = $1 AND c.relname = $2
                     ORDER BY a.attnum",
                )
                .bind(&target_schema)
                .bind(table)
                .fetch_all(&mut conn)
                .await
                .map_err(|e| anyhow!("查询 PostgreSQL 表结构失败：{e}"))?;

                let columns = col_rows
                    .into_iter()
                    .map(|r| DbColumnInfo {
                        name: r.try_get("column_name").unwrap_or_default(),
                        data_type: r.try_get("data_type").unwrap_or_default(),
                        nullable: r.try_get("is_nullable").unwrap_or(true),
                        is_primary_key: r.try_get("is_pk").unwrap_or(false),
                        default_value: r.try_get("default_value").ok(),
                        comment: r.try_get("comment").unwrap_or_default(),
                    })
                    .collect();

                let idx_rows = sqlx::query(
                    "SELECT i.relname AS index_name,
                            ix.indisunique AS is_unique,
                            array_to_string(array_agg(a.attname ORDER BY x.ord), ',') AS cols
                     FROM pg_class t
                     JOIN pg_namespace n ON n.oid = t.relnamespace
                     JOIN pg_index ix ON t.oid = ix.indrelid
                     JOIN pg_class i ON i.oid = ix.indexrelid
                     JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS x(attnum, ord) ON true
                     JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = x.attnum
                     WHERE n.nspname = $1 AND t.relname = $2
                     GROUP BY i.relname, ix.indisunique
                     ORDER BY i.relname",
                )
                .bind(&target_schema)
                .bind(table)
                .fetch_all(&mut conn)
                .await
                .unwrap_or_default();

                let indexes = idx_rows
                    .into_iter()
                    .map(|r| {
                        let cols_str: String = r.try_get("cols").unwrap_or_default();
                        DbIndexInfo {
                            name: r.try_get("index_name").unwrap_or_default(),
                            unique: r.try_get("is_unique").unwrap_or(false),
                            columns: cols_str
                                .split(',')
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect(),
                        }
                    })
                    .collect();

                let _ = conn.close().await;
                Ok(DbSchemaResponse {
                    schema: target_schema,
                    table: table.to_string(),
                    columns,
                    indexes,
                })
            }
            _ => {
                let (mut conn, _tunnel) = self.connect_mysql(&loaded, schema).await?;
                let target_schema = schema
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| loaded.meta.database.clone());
                if target_schema.is_empty() {
                    let _ = conn.close().await;
                    bail!("请指定数据库名（schema）");
                }
                let col_rows = sqlx::query(
                    "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT,
                            COALESCE(COLUMN_COMMENT, '') AS COLUMN_COMMENT
                     FROM information_schema.COLUMNS
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                     ORDER BY ORDINAL_POSITION",
                )
                .bind(&target_schema)
                .bind(table)
                .fetch_all(&mut conn)
                .await
                .map_err(|e| anyhow!("查询 MySQL 表结构失败：{e}"))?;

                let columns = col_rows
                    .into_iter()
                    .map(|r| {
                        let nullable = mysql_get_string(&r, 2).eq_ignore_ascii_case("YES");
                        let key = mysql_get_string(&r, 3);
                        DbColumnInfo {
                            name: mysql_get_string(&r, 0),
                            data_type: mysql_get_string(&r, 1),
                            nullable,
                            is_primary_key: key.eq_ignore_ascii_case("PRI"),
                            default_value: mysql_get_opt_string(&r, 4),
                            comment: mysql_get_string(&r, 5),
                        }
                    })
                    .collect();

                let idx_rows = sqlx::query(
                    "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME
                     FROM information_schema.STATISTICS
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                     ORDER BY INDEX_NAME, SEQ_IN_INDEX",
                )
                .bind(&target_schema)
                .bind(table)
                .fetch_all(&mut conn)
                .await
                .unwrap_or_default();

                let mut idx_map: BTreeMap<String, (bool, Vec<String>)> = BTreeMap::new();
                for r in idx_rows {
                    let name = mysql_get_string(&r, 0);
                    let non_unique: i64 = r.try_get::<i64, _>(1).unwrap_or(1);
                    let col = mysql_get_string(&r, 2);
                    let entry = idx_map.entry(name).or_insert((non_unique == 0, Vec::new()));
                    entry.1.push(col);
                }
                let indexes = idx_map
                    .into_iter()
                    .map(|(name, (unique, columns))| DbIndexInfo {
                        name,
                        unique,
                        columns,
                    })
                    .collect();

                let _ = conn.close().await;
                Ok(DbSchemaResponse {
                    schema: target_schema,
                    table: table.to_string(),
                    columns,
                    indexes,
                })
            }
        }
    }

    // ---- SQL 执行（含安全闸门） ----

    pub async fn execute_sql(
        &self,
        db_id: &str,
        req: DbQueryRequest,
    ) -> Result<DbQueryResponse> {
        let sql = req.sql.trim();
        if sql.is_empty() {
            bail!("SQL 不能为空");
        }
        let loaded = self.load_database(db_id)?;
        let risk = classify_sql(sql);

        // 安全闸门校验
        match risk {
            SqlRiskLevel::ReadOnly => {}
            SqlRiskLevel::Write => {
                if loaded.meta.read_only {
                    bail!(
                        "数据库「{}」已开启只读保护，拒绝执行写操作（INSERT/UPDATE/DELETE）",
                        loaded.meta.name
                    );
                }
                if !req.allow_write {
                    bail!(
                        "检测到写操作 SQL，需要用户明确审批确认后传入 allow_write=true 才能执行"
                    );
                }
            }
            SqlRiskLevel::Dangerous => {
                if loaded.meta.read_only {
                    bail!(
                        "数据库「{}」已开启只读保护，严禁执行高危/DDL SQL",
                        loaded.meta.name
                    );
                }
                if !req.allow_dangerous {
                    bail!(
                        "检测到高危 SQL（无 WHERE 的 UPDATE/DELETE 或 DROP/TRUNCATE/ALTER 等），需要显式二次确认（allow_dangerous=true）"
                    );
                }
            }
        }

        let _permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("获取数据库执行槽位失败"))?;
        let max_rows = req.max_rows.clamp(1, 2000);
        let timeout_secs = req.timeout_secs.clamp(1, 120);
        let started = Instant::now();

        let fut = async {
            match loaded.meta.db_type.as_str() {
                "postgres" => {
                    let (mut conn, _tunnel) = self
                        .connect_postgres(&loaded, req.database.as_deref())
                        .await?;
                    let resp = if risk == SqlRiskLevel::ReadOnly {
                        let mut stream = sqlx::query(sql).fetch(&mut conn);
                        let mut columns: Vec<String> = Vec::new();
                        let mut rows: Vec<Vec<Value>> = Vec::new();
                        let mut truncated = false;
                        while let Some(row) = stream
                            .try_next()
                            .await
                            .map_err(|e| anyhow!("PostgreSQL 查询失败：{e}"))?
                        {
                            if columns.is_empty() {
                                columns = row
                                    .columns()
                                    .iter()
                                    .map(|c| c.name().to_string())
                                    .collect();
                            }
                            if rows.len() >= max_rows {
                                truncated = true;
                                break;
                            }
                            rows.push(pg_row_to_json(&row));
                        }
                        drop(stream);
                        DbQueryResponse {
                            risk_level: risk,
                            columns,
                            rows,
                            rows_affected: 0,
                            truncated,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        }
                    } else {
                        let res = conn
                            .execute(sql)
                            .await
                            .map_err(|e| anyhow!("PostgreSQL 执行失败：{e}"))?;
                        DbQueryResponse {
                            risk_level: risk,
                            columns: Vec::new(),
                            rows: Vec::new(),
                            rows_affected: res.rows_affected(),
                            truncated: false,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        }
                    };
                    let _ = conn.close().await;
                    Ok(resp)
                }
                _ => {
                    let (mut conn, _tunnel) = self
                        .connect_mysql(&loaded, req.database.as_deref())
                        .await?;
                    let resp = if risk == SqlRiskLevel::ReadOnly {
                        let mut stream = sqlx::query(sql).fetch(&mut conn);
                        let mut columns: Vec<String> = Vec::new();
                        let mut rows: Vec<Vec<Value>> = Vec::new();
                        let mut truncated = false;
                        while let Some(row) = stream
                            .try_next()
                            .await
                            .map_err(|e| anyhow!("MySQL 查询失败：{e}"))?
                        {
                            if columns.is_empty() {
                                columns = row
                                    .columns()
                                    .iter()
                                    .map(|c| c.name().to_string())
                                    .collect();
                            }
                            if rows.len() >= max_rows {
                                truncated = true;
                                break;
                            }
                            rows.push(mysql_row_to_json(&row));
                        }
                        drop(stream);
                        DbQueryResponse {
                            risk_level: risk,
                            columns,
                            rows,
                            rows_affected: 0,
                            truncated,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        }
                    } else {
                        let res = conn
                            .execute(sql)
                            .await
                            .map_err(|e| anyhow!("MySQL 执行失败：{e}"))?;
                        DbQueryResponse {
                            risk_level: risk,
                            columns: Vec::new(),
                            rows: Vec::new(),
                            rows_affected: res.rows_affected(),
                            truncated: false,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        }
                    };
                    let _ = conn.close().await;
                    Ok(resp)
                }
            }
        };

        tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
            .await
            .map_err(|_| anyhow!("SQL 执行超时（{timeout_secs}s）"))?
    }

    /// 供服务端 AI 摘要注入使用：返回精简的数据库清单文本。
    pub fn prompt_summary(&self) -> String {
        let Ok(list) = self.list_databases() else {
            return String::new();
        };
        if list.is_empty() {
            return String::new();
        }
        let items: Vec<String> = list
            .into_iter()
            .take(30)
            .map(|d| {
                let ro = if d.read_only { ", 只读" } else { "" };
                let via = if d.ssh_server_id.is_some() {
                    ", SSH隧道"
                } else {
                    ""
                };
                format!(
                    "[{}] {}（id={}, {}, {}:{}/{}{}{}）",
                    d.env, d.name, d.id, d.db_type, d.host, d.port, d.database, via, ro
                )
            })
            .collect();
        format!(
            "已同步的数据库（只读排查可用 `db_tables` / `db_schema` / `db_query`；写操作必须先征得用户同意）：{}\n",
            items.join("；")
        )
    }
}

pub fn normalize_db_type(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "pg" | "postgres" | "postgresql" => "postgres".into(),
        _ => "mysql".into(),
    }
}

pub fn default_port_for(db_type: &str) -> u16 {
    match db_type {
        "postgres" => 5432,
        _ => 3306,
    }
}

fn normalize_ssl_mode(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "disabled" | "disable" | "off" | "false" => "disabled".into(),
        "required" | "require" | "on" | "true" => "required".into(),
        _ => "preferred".into(),
    }
}

/// 剥离 SQL 注释与字符串字面量，并按语句分类风险等级。
pub fn classify_sql(sql: &str) -> SqlRiskLevel {
    let statements = split_sql_statements(sql);
    if statements.is_empty() {
        return SqlRiskLevel::ReadOnly;
    }
    let mut worst = SqlRiskLevel::ReadOnly;
    for stmt in statements {
        let level = classify_single_statement(&stmt);
        worst = max_risk(worst, level);
    }
    worst
}

fn max_risk(a: SqlRiskLevel, b: SqlRiskLevel) -> SqlRiskLevel {
    use SqlRiskLevel::*;
    match (a, b) {
        (Dangerous, _) | (_, Dangerous) => Dangerous,
        (Write, _) | (_, Write) => Write,
        _ => ReadOnly,
    }
}

fn classify_single_statement(stmt: &str) -> SqlRiskLevel {
    let cleaned = strip_comments_and_strings(stmt);
    let upper = cleaned.to_uppercase();
    let tokens: Vec<&str> = upper.split_whitespace().collect();
    let Some(&first) = tokens.first() else {
        return SqlRiskLevel::ReadOnly;
    };

    match first {
        "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "VALUES" => SqlRiskLevel::ReadOnly,
        "WITH" => {
            // CTE 中若包含写/删关键字则升级风险
            if tokens.iter().any(|t| matches!(*t, "DROP" | "TRUNCATE" | "ALTER")) {
                SqlRiskLevel::Dangerous
            } else if tokens
                .iter()
                .any(|t| matches!(*t, "INSERT" | "UPDATE" | "DELETE" | "MERGE"))
            {
                SqlRiskLevel::Write
            } else {
                SqlRiskLevel::ReadOnly
            }
        }
        "INSERT" | "REPLACE" | "MERGE" => SqlRiskLevel::Write,
        "UPDATE" | "DELETE" => {
            // 不带 WHERE 的 UPDATE / DELETE 归类为 Dangerous
            if tokens.iter().any(|t| *t == "WHERE") {
                SqlRiskLevel::Write
            } else {
                SqlRiskLevel::Dangerous
            }
        }
        "DROP" | "TRUNCATE" | "ALTER" | "CREATE" | "RENAME" | "GRANT" | "REVOKE" | "FLUSH"
        | "KILL" | "SHUTDOWN" | "CALL" | "DO" | "SET" => SqlRiskLevel::Dangerous,
        _ => SqlRiskLevel::Write,
    }
}

fn split_sql_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
                cur.push('\n');
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                cur.push(' ');
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if !in_single && !in_double {
            if b == b'-' && next == Some(b'-') {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if b == b'#' {
                in_line_comment = true;
                i += 1;
                continue;
            }
            if b == b'/' && next == Some(b'*') {
                in_block_comment = true;
                i += 2;
                continue;
            }
        }
        if b == b'\'' && !in_double {
            if in_single && next == Some(b'\'') {
                cur.push('\'');
                cur.push('\'');
                i += 2;
                continue;
            }
            in_single = !in_single;
            cur.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            cur.push('"');
            i += 1;
            continue;
        }
        if b == b';' && !in_single && !in_double {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            cur.clear();
            i += 1;
            continue;
        }
        if let Some(ch) = sql[i..].chars().next() {
            cur.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    out
}

fn strip_comments_and_strings(stmt: &str) -> String {
    let mut out = String::with_capacity(stmt.len());
    let mut chars = stmt.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_single = false;
                    out.push(' ');
                }
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
                out.push(' ');
            }
            continue;
        }
        if c == '\'' {
            in_single = true;
            out.push(' ');
            continue;
        }
        if c == '"' {
            in_double = true;
            out.push(' ');
            continue;
        }
        if c == '(' || c == ')' || c == ',' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn mysql_get_string(row: &MySqlRow, idx: usize) -> String {
    if let Ok(s) = row.try_get::<String, _>(idx) {
        return s;
    }
    if let Ok(bytes) = row.try_get::<Vec<u8>, _>(idx) {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    String::new()
}

fn mysql_get_opt_string(row: &MySqlRow, idx: usize) -> Option<String> {
    if row.try_get_raw(idx).map(|v| v.is_null()).unwrap_or(true) {
        return None;
    }
    Some(mysql_get_string(row, idx))
}

fn mysql_row_to_json(row: &MySqlRow) -> Vec<Value> {
    (0..row.len())
        .map(|i| {
            if row.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true) {
                return Value::Null;
            }
            let tname = row.column(i).type_info().name().to_uppercase();
            match tname.as_str() {
                "BOOLEAN" | "BOOL" => row
                    .try_get::<bool, _>(i)
                    .map(Value::Bool)
                    .unwrap_or(Value::Null),
                "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => row
                    .try_get::<i64, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED"
                | "INT UNSIGNED" | "BIGINT UNSIGNED" => row
                    .try_get::<u64, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "FLOAT" | "DOUBLE" => row
                    .try_get::<f64, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
                "DECIMAL" | "NUMERIC" => row
                    .try_get::<rust_decimal::Decimal, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "JSON" => row
                    .try_get::<Value, _>(i)
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "DATE" => row
                    .try_get::<chrono::NaiveDate, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "TIME" => row
                    .try_get::<chrono::NaiveTime, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "DATETIME" => row
                    .try_get::<chrono::NaiveDateTime, _>(i)
                    .map(|v| json!(v.format("%Y-%m-%d %H:%M:%S").to_string()))
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "TIMESTAMP" => row
                    .try_get::<chrono::DateTime<chrono::Utc>, _>(i)
                    .map(|v| json!(v.to_rfc3339()))
                    .or_else(|_| {
                        row.try_get::<chrono::NaiveDateTime, _>(i)
                            .map(|v| json!(v.format("%Y-%m-%d %H:%M:%S").to_string()))
                    })
                    .unwrap_or_else(|_| json!(mysql_get_string(row, i))),
                "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" => {
                    if let Ok(bytes) = row.try_get::<Vec<u8>, _>(i) {
                        if let Ok(s) = String::from_utf8(bytes.clone()) {
                            json!(s)
                        } else {
                            json!(format!("<blob {} bytes>", bytes.len()))
                        }
                    } else {
                        Value::Null
                    }
                }
                _ => json!(mysql_get_string(row, i)),
            }
        })
        .collect()
}

fn pg_row_to_json(row: &PgRow) -> Vec<Value> {
    (0..row.len())
        .map(|i| {
            if row.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true) {
                return Value::Null;
            }
            let tname = row.column(i).type_info().name().to_uppercase();
            match tname.as_str() {
                "BOOL" => row
                    .try_get::<bool, _>(i)
                    .map(Value::Bool)
                    .unwrap_or(Value::Null),
                "INT2" => row
                    .try_get::<i16, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
                "INT4" => row
                    .try_get::<i32, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
                "INT8" => row
                    .try_get::<i64, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
                "FLOAT4" => row
                    .try_get::<f32, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
                "FLOAT8" => row
                    .try_get::<f64, _>(i)
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
                "NUMERIC" => row
                    .try_get::<rust_decimal::Decimal, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or_else(|_| Value::Null),
                "JSON" | "JSONB" => row
                    .try_get::<Value, _>(i)
                    .unwrap_or(Value::Null),
                "UUID" => row
                    .try_get::<Uuid, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or(Value::Null),
                "DATE" => row
                    .try_get::<chrono::NaiveDate, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or(Value::Null),
                "TIME" => row
                    .try_get::<chrono::NaiveTime, _>(i)
                    .map(|v| json!(v.to_string()))
                    .unwrap_or(Value::Null),
                "TIMESTAMP" => row
                    .try_get::<chrono::NaiveDateTime, _>(i)
                    .map(|v| json!(v.format("%Y-%m-%d %H:%M:%S").to_string()))
                    .unwrap_or(Value::Null),
                "TIMESTAMPTZ" => row
                    .try_get::<chrono::DateTime<chrono::Utc>, _>(i)
                    .map(|v| json!(v.to_rfc3339()))
                    .unwrap_or(Value::Null),
                "BYTEA" => row
                    .try_get::<Vec<u8>, _>(i)
                    .map(|b| json!(format!("<bytea {} bytes>", b.len())))
                    .unwrap_or(Value::Null),
                _ => row
                    .try_get::<String, _>(i)
                    .map(|s| json!(s))
                    .unwrap_or_else(|_| json!(format!("<{tname}>"))),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_risk_classification_guards_write_and_dangerous() {
        assert_eq!(classify_sql("SELECT * FROM orders LIMIT 10"), SqlRiskLevel::ReadOnly);
        assert_eq!(
            classify_sql("-- comment\n/* block */ SHOW TABLES;"),
            SqlRiskLevel::ReadOnly
        );
        assert_eq!(
            classify_sql("WITH cte AS (SELECT id FROM t) SELECT * FROM cte"),
            SqlRiskLevel::ReadOnly
        );
        assert_eq!(
            classify_sql("UPDATE orders SET status='paid' WHERE id=42"),
            SqlRiskLevel::Write
        );
        assert_eq!(
            classify_sql("DELETE FROM sessions WHERE expired_at < NOW()"),
            SqlRiskLevel::Write
        );
        // 无 WHERE 的 UPDATE / DELETE 必须判定为 Dangerous
        assert_eq!(
            classify_sql("UPDATE orders SET status='paid'"),
            SqlRiskLevel::Dangerous
        );
        assert_eq!(
            classify_sql("DELETE FROM orders"),
            SqlRiskLevel::Dangerous
        );
        assert_eq!(
            classify_sql("DROP TABLE users"),
            SqlRiskLevel::Dangerous
        );
        // 多语句中夹带写/高危操作必须按最高风险判定
        assert_eq!(
            classify_sql("SELECT 1; DELETE FROM orders WHERE id=1"),
            SqlRiskLevel::Write
        );
        assert_eq!(
            classify_sql("SELECT 1; DROP TABLE orders"),
            SqlRiskLevel::Dangerous
        );
        // 字符串里的分号/关键字不应误判
        assert_eq!(
            classify_sql("SELECT '; DROP TABLE x' AS s FROM dual"),
            SqlRiskLevel::ReadOnly
        );
    }
}
