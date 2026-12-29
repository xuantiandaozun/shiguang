//! 桌面端数据库管理模块：本地 SQLite 持久化 + MySQL/PostgreSQL 直连/SSH 隧道 + 安全闸门。
use crate::servers::ServerHub;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::TryStreamExt;
use rusqlite::{params, Connection as SqliteConn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shiguang_protocol::*;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow, PgSslMode};
use sqlx::{Column, Connection, Executor, Row, TypeInfo, ValueRef};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener as StdTcpListener;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};
use uuid::Uuid;

const CONNECT_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LocalDbProfile {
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

impl LocalDbProfile {
    pub fn to_summary(&self, has_password: bool) -> DatabaseProfileSummary {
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

pub struct DatabaseHub {
    conn: Arc<Mutex<SqliteConn>>,
}

impl DatabaseHub {
    pub fn new(dir: &Path) -> Result<Self> {
        let _ = std::fs::create_dir_all(dir);
        let db_path = dir.join("databases.db");
        let conn = SqliteConn::open(&db_path)
            .with_context(|| format!("打开本地数据库配置库失败：{}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS databases (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 db_type TEXT NOT NULL DEFAULT 'mysql',
                 env TEXT NOT NULL DEFAULT 'dev',
                 grp TEXT NOT NULL DEFAULT '',
                 host TEXT NOT NULL,
                 port INTEGER NOT NULL DEFAULT 3306,
                 database_name TEXT NOT NULL DEFAULT '',
                 username TEXT NOT NULL,
                 ssl_mode TEXT NOT NULL DEFAULT 'preferred',
                 ssh_server_id TEXT,
                 read_only INTEGER NOT NULL DEFAULT 0,
                 note TEXT NOT NULL DEFAULT '',
                 last_used_at INTEGER,
                 updated_at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS database_secrets (
                 db_id TEXT PRIMARY KEY,
                 password TEXT NOT NULL
             );",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn list(&self) -> Result<Vec<DatabaseProfileSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT d.id, d.name, d.db_type, d.env, d.grp, d.host, d.port, d.database_name,
                    d.username, d.ssl_mode, d.ssh_server_id, d.read_only, d.note, d.last_used_at,
                    CASE WHEN s.password IS NOT NULL AND s.password != '' THEN 1 ELSE 0 END AS has_pw
             FROM databases d
             LEFT JOIN database_secrets s ON s.db_id = d.id
             ORDER BY d.env ASC, d.grp ASC, d.name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let p = LocalDbProfile {
                id: r.get(0)?,
                name: r.get(1)?,
                db_type: r.get(2)?,
                env: r.get(3)?,
                group: r.get(4)?,
                host: r.get(5)?,
                port: r.get::<_, i64>(6)? as u16,
                database: r.get(7)?,
                username: r.get(8)?,
                ssl_mode: r.get(9)?,
                ssh_server_id: r.get(10)?,
                read_only: r.get::<_, i64>(11)? != 0,
                note: r.get(12)?,
                last_used_at: r.get(13)?,
            };
            let has_pw = r.get::<_, i64>(14)? != 0;
            Ok(p.to_summary(has_pw))
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn get_with_secret(&self, id: &str) -> Result<(LocalDbProfile, Option<String>)> {
        let conn = self.conn.lock().unwrap();
        let profile = conn
            .query_row(
                "SELECT id, name, db_type, env, grp, host, port, database_name,
                        username, ssl_mode, ssh_server_id, read_only, note, last_used_at
                 FROM databases WHERE id = ?1",
                params![id],
                |r| {
                    Ok(LocalDbProfile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        db_type: r.get(2)?,
                        env: r.get(3)?,
                        group: r.get(4)?,
                        host: r.get(5)?,
                        port: r.get::<_, i64>(6)? as u16,
                        database: r.get(7)?,
                        username: r.get(8)?,
                        ssl_mode: r.get(9)?,
                        ssh_server_id: r.get(10)?,
                        read_only: r.get::<_, i64>(11)? != 0,
                        note: r.get(12)?,
                        last_used_at: r.get(13)?,
                    })
                },
            )
            .with_context(|| format!("未找到数据库连接（id={id}）"))?;
        let pw: Option<String> = conn
            .query_row(
                "SELECT password FROM database_secrets WHERE db_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .ok()
            .filter(|s: &String| !s.is_empty());
        Ok((profile, pw))
    }

    pub fn create(&self, req: UpsertDatabaseRequest) -> Result<DatabaseProfileSummary> {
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
                format!("{} ({host})", req.database.trim())
            }
        } else {
            req.name.trim().to_string()
        };
        let profile = LocalDbProfile {
            id: id.clone(),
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
        };
        let pw = req.password.filter(|s| !s.is_empty());
        self.upsert_raw(&profile, pw.as_deref())?;
        Ok(profile.to_summary(pw.is_some()))
    }

    pub fn update(&self, id: &str, req: UpsertDatabaseRequest) -> Result<DatabaseProfileSummary> {
        let (mut profile, mut pw) = self.get_with_secret(id)?;
        if !req.name.trim().is_empty() {
            profile.name = req.name.trim().to_string();
        }
        if !req.db_type.trim().is_empty() {
            profile.db_type = normalize_db_type(&req.db_type);
        }
        if !req.env.trim().is_empty() {
            profile.env = req.env.trim().to_string();
        }
        profile.group = req.group.trim().to_string();
        if !req.host.trim().is_empty() {
            profile.host = req.host.trim().to_string();
        }
        if req.port > 0 {
            profile.port = req.port;
        }
        profile.database = req.database.trim().to_string();
        if !req.username.trim().is_empty() {
            profile.username = req.username.trim().to_string();
        }
        if !req.ssl_mode.trim().is_empty() {
            profile.ssl_mode = normalize_ssl_mode(&req.ssl_mode);
        }
        profile.ssh_server_id = req.ssh_server_id.filter(|s| !s.trim().is_empty());
        profile.read_only = req.read_only;
        profile.note = req.note;
        if let Some(new_pw) = req.password {
            pw = if new_pw.is_empty() {
                None
            } else {
                Some(new_pw)
            };
        }
        self.upsert_raw(&profile, pw.as_deref())?;
        Ok(profile.to_summary(pw.is_some()))
    }

    pub fn upsert_raw(&self, profile: &LocalDbProfile, password: Option<&str>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO databases(id, name, db_type, env, grp, host, port, database_name,
                                   username, ssl_mode, ssh_server_id, read_only, note, last_used_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
               name=excluded.name,
               db_type=excluded.db_type,
               env=excluded.env,
               grp=excluded.grp,
               host=excluded.host,
               port=excluded.port,
               database_name=excluded.database_name,
               username=excluded.username,
               ssl_mode=excluded.ssl_mode,
               ssh_server_id=excluded.ssh_server_id,
               read_only=excluded.read_only,
               note=excluded.note,
               last_used_at=COALESCE(excluded.last_used_at, databases.last_used_at),
               updated_at=excluded.updated_at",
            params![
                profile.id,
                profile.name,
                normalize_db_type(&profile.db_type),
                profile.env,
                profile.group,
                profile.host,
                profile.port as i64,
                profile.database,
                profile.username,
                normalize_ssl_mode(&profile.ssl_mode),
                profile.ssh_server_id,
                if profile.read_only { 1 } else { 0 },
                profile.note,
                profile.last_used_at,
                now
            ],
        )?;
        match password {
            Some(pw) if !pw.is_empty() => {
                conn.execute(
                    "INSERT INTO database_secrets(db_id, password) VALUES(?1, ?2)
                     ON CONFLICT(db_id) DO UPDATE SET password=excluded.password",
                    params![profile.id, pw],
                )?;
            }
            _ => {
                let _ = conn.execute(
                    "DELETE FROM database_secrets WHERE db_id = ?1",
                    params![profile.id],
                );
            }
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM database_secrets WHERE db_id = ?1", params![id])?;
        conn.execute("DELETE FROM databases WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn touch_usage(&self, id: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE databases SET last_used_at = ?1 WHERE id = ?2",
            params![chrono::Utc::now().timestamp(), id],
        );
    }

    pub fn export_for_sync(&self) -> Result<Vec<(LocalDbProfile, Option<String>)>> {
        let list = self.list()?;
        let mut out = Vec::with_capacity(list.len());
        for s in list {
            if let Ok(pair) = self.get_with_secret(&s.id) {
                out.push(pair);
            }
        }
        Ok(out)
    }
}

/// 桌面端本机临时 SSH 隧道（基于 ssh2，Drop 时自动停止）。
struct LocalSshTunnel {
    local_port: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for LocalSshTunnel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn open_local_ssh_tunnel(
    servers: &ServerHub,
    ssh_server_id: &str,
    target_host: &str,
    target_port: u16,
) -> Result<LocalSshTunnel> {
    let session = servers
        .connect_ssh_session(ssh_server_id)
        .with_context(|| format!("建立本机 SSH 隧道失败（server_id={ssh_server_id}）"))?;
    let listener = StdTcpListener::bind("127.0.0.1:0").context("绑定本机临时端口失败")?;
    listener.set_nonblocking(true)?;
    let local_port = listener.local_addr()?.port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let dst_host = target_host.to_string();

    std::thread::spawn(move || {
        // 等待客户端连入本地临时端口并桥接到 SSH direct-tcpip 通道
        let deadline = Instant::now() + Duration::from_secs(CONNECT_TIMEOUT_SECS);
        let mut client_stream = None;
        while !stop_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    client_stream = Some(stream);
                    break;
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        let Some(mut tcp) = client_stream else {
            return;
        };
        let Ok(mut channel) = session.channel_direct_tcpip(&dst_host, target_port, None) else {
            return;
        };
        let _ = tcp.set_nonblocking(true);
        session.set_blocking(false);

        let mut buf_tcp = [0u8; 16 * 1024];
        let mut buf_ssh = [0u8; 16 * 1024];
        while !stop_bg.load(Ordering::SeqCst) {
            let mut active = false;
            match tcp.read(&mut buf_tcp) {
                Ok(0) => break,
                Ok(n) => {
                    active = true;
                    let mut off = 0;
                    while off < n && !stop_bg.load(Ordering::SeqCst) {
                        match channel.write(&buf_tcp[off..n]) {
                            Ok(w) if w > 0 => off += w,
                            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            _ => return,
                        }
                    }
                    let _ = channel.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            match channel.read(&mut buf_ssh) {
                Ok(0) => {
                    if channel.eof() {
                        break;
                    }
                }
                Ok(n) => {
                    active = true;
                    let mut off = 0;
                    while off < n && !stop_bg.load(Ordering::SeqCst) {
                        match tcp.write(&buf_ssh[off..n]) {
                            Ok(w) if w > 0 => off += w,
                            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            _ => return,
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            if !active {
                std::thread::sleep(Duration::from_millis(3));
            }
        }
        let _ = channel.send_eof();
        let _ = channel.close();
    });

    Ok(LocalSshTunnel { local_port, stop })
}

async fn resolve_endpoint(
    servers: &ServerHub,
    profile: &LocalDbProfile,
) -> Result<(String, u16, Option<LocalSshTunnel>)> {
    if let Some(ref ssh_id) = profile.ssh_server_id {
        if !ssh_id.trim().is_empty() {
            let guard = open_local_ssh_tunnel(servers, ssh_id, &profile.host, profile.port)?;
            let port = guard.local_port;
            return Ok(("127.0.0.1".into(), port, Some(guard)));
        }
    }
    Ok((profile.host.clone(), profile.port, None))
}

async fn connect_mysql(
    servers: &ServerHub,
    profile: &LocalDbProfile,
    password: Option<&str>,
    override_db: Option<&str>,
) -> Result<(MySqlConnection, Option<LocalSshTunnel>)> {
    let (host, port, tunnel) = resolve_endpoint(servers, profile).await?;
    let mut opts = MySqlConnectOptions::new()
        .host(&host)
        .port(port)
        .username(&profile.username);
    if let Some(pw) = password.filter(|s| !s.is_empty()) {
        opts = opts.password(pw);
    }
    let db_name = override_db
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let d = profile.database.trim();
            (!d.is_empty()).then_some(d)
        });
    if let Some(db) = db_name {
        opts = opts.database(db);
    }
    opts = opts.ssl_mode(match normalize_ssl_mode(&profile.ssl_mode).as_str() {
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
    servers: &ServerHub,
    profile: &LocalDbProfile,
    password: Option<&str>,
    override_db: Option<&str>,
) -> Result<(PgConnection, Option<LocalSshTunnel>)> {
    let (host, port, tunnel) = resolve_endpoint(servers, profile).await?;
    let mut opts = PgConnectOptions::new()
        .host(&host)
        .port(port)
        .username(&profile.username);
    if let Some(pw) = password.filter(|s| !s.is_empty()) {
        opts = opts.password(pw);
    }
    let db_name = override_db
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let d = profile.database.trim();
            (!d.is_empty()).then_some(d)
        });
    if let Some(db) = db_name {
        opts = opts.database(db);
    }
    opts = opts.ssl_mode(match normalize_ssl_mode(&profile.ssl_mode).as_str() {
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

// ---- Tauri IPC 命令 ----

#[tauri::command]
pub fn list_databases(app: tauri::AppHandle) -> Result<Vec<DatabaseProfileSummary>, String> {
    let state = app.state::<crate::AppState>();
    state.databases.list().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_database_password(app: tauri::AppHandle, id: String) -> Result<String, String> {
    let state = app.state::<crate::AppState>();
    let (_, pw) = state
        .databases
        .get_with_secret(&id)
        .map_err(|e| e.to_string())?;
    Ok(pw.unwrap_or_default())
}

#[tauri::command]
pub fn create_database(
    app: tauri::AppHandle,
    req: UpsertDatabaseRequest,
) -> Result<DatabaseProfileSummary, String> {
    let state = app.state::<crate::AppState>();
    let created = state.databases.create(req).map_err(|e| e.to_string())?;
    crate::cloud::sync::enqueue_database_upsert(&app, &created.id);
    let _ = app.emit("databases-changed", ());
    Ok(created)
}

#[tauri::command]
pub fn update_database(
    app: tauri::AppHandle,
    id: String,
    req: UpsertDatabaseRequest,
) -> Result<DatabaseProfileSummary, String> {
    let state = app.state::<crate::AppState>();
    let updated = state.databases.update(&id, req).map_err(|e| e.to_string())?;
    crate::cloud::sync::enqueue_database_upsert(&app, &updated.id);
    let _ = app.emit("databases-changed", ());
    Ok(updated)
}

#[tauri::command]
pub fn delete_database(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    state.databases.delete(&id).map_err(|e| e.to_string())?;
    crate::cloud::sync::enqueue_database_delete(&app, &id);
    let _ = app.emit("databases-changed", ());
    Ok(())
}

#[tauri::command]
pub async fn test_database_connection(
    app: tauri::AppHandle,
    id: String,
) -> Result<TestDatabaseResponse, String> {
    let state = app.state::<crate::AppState>();
    let started = Instant::now();
    let (profile, pw) = match state.databases.get_with_secret(&id) {
        Ok(v) => v,
        Err(e) => {
            return Ok(TestDatabaseResponse {
                ok: false,
                version: String::new(),
                latency_ms: 0,
                via_ssh_tunnel: false,
                message: e.to_string(),
            })
        }
    };
    let via_tunnel = profile
        .ssh_server_id
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let res: Result<String> = match normalize_db_type(&profile.db_type).as_str() {
        "postgres" => match connect_postgres(&state.servers, &profile, pw.as_deref(), None).await {
            Ok((mut conn, _t)) => {
                let v: Result<String, _> =
                    sqlx::query_scalar("SELECT version()").fetch_one(&mut conn).await;
                let _ = conn.close().await;
                v.map_err(|e| anyhow!("探活失败：{e}"))
            }
            Err(e) => Err(e),
        },
        _ => match connect_mysql(&state.servers, &profile, pw.as_deref(), None).await {
            Ok((mut conn, _t)) => {
                let v: Result<String, _> =
                    sqlx::query_scalar("SELECT VERSION()").fetch_one(&mut conn).await;
                let _ = conn.close().await;
                v.map_err(|e| anyhow!("探活失败：{e}"))
            }
            Err(e) => Err(e),
        },
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    match res {
        Ok(version) => {
            state.databases.touch_usage(&id);
            Ok(TestDatabaseResponse {
                ok: true,
                version: version.chars().take(120).collect(),
                latency_ms,
                via_ssh_tunnel: via_tunnel,
                message: format!(
                    "连接成功（{}{}，耗时 {}ms）",
                    profile.db_type,
                    if via_tunnel { "，经 SSH 隧道" } else { "" },
                    latency_ms
                ),
            })
        }
        Err(e) => Ok(TestDatabaseResponse {
            ok: false,
            version: String::new(),
            latency_ms,
            via_ssh_tunnel: via_tunnel,
            message: e.to_string(),
        }),
    }
}

#[tauri::command]
pub async fn list_database_tables(
    app: tauri::AppHandle,
    id: String,
    database: Option<String>,
) -> Result<DbTablesResponse, String> {
    let state = app.state::<crate::AppState>();
    let (profile, pw) = state
        .databases
        .get_with_secret(&id)
        .map_err(|e| e.to_string())?;
    let override_db = database.as_deref();
    let result: Result<DbTablesResponse> = match normalize_db_type(&profile.db_type).as_str() {
        "postgres" => {
            let (mut conn, _t) =
                connect_postgres(&state.servers, &profile, pw.as_deref(), override_db)
                    .await
                    .map_err(|e| e.to_string())?;
            let current_db: String = sqlx::query_scalar("SELECT current_database()")
                .fetch_one(&mut conn)
                .await
                .unwrap_or_else(|_| profile.database.clone());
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
            .map_err(|e| format!("查询表列表失败：{e}"))?;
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
            let (mut conn, _t) =
                connect_mysql(&state.servers, &profile, pw.as_deref(), override_db)
                    .await
                    .map_err(|e| e.to_string())?;
            let current_db = override_db
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    let d = profile.database.trim();
                    (!d.is_empty()).then_some(d.to_string())
                })
                .unwrap_or_default();
            if current_db.is_empty() {
                let _ = conn.close().await;
                return Err("请先在连接配置中填写默认数据库名".into());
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
            .map_err(|e| format!("查询 MySQL 表列表失败：{e}"))?;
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
    };
    state.databases.touch_usage(&id);
    result.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_database_table_schema(
    app: tauri::AppHandle,
    id: String,
    table: String,
    schema: Option<String>,
) -> Result<DbSchemaResponse, String> {
    let state = app.state::<crate::AppState>();
    let (profile, pw) = state
        .databases
        .get_with_secret(&id)
        .map_err(|e| e.to_string())?;
    let table = table.trim();
    if table.is_empty() {
        return Err("table 不能为空".into());
    }
    let res: Result<DbSchemaResponse> = match normalize_db_type(&profile.db_type).as_str() {
        "postgres" => {
            let (mut conn, _t) = connect_postgres(&state.servers, &profile, pw.as_deref(), None)
                .await
                .map_err(|e| e.to_string())?;
            let target_schema = schema
                .as_deref()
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
            .map_err(|e| format!("查询表结构失败：{e}"))?;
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
            let (mut conn, _t) =
                connect_mysql(&state.servers, &profile, pw.as_deref(), schema.as_deref())
                    .await
                    .map_err(|e| e.to_string())?;
            let target_schema = schema
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| profile.database.clone());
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
            .map_err(|e| format!("查询表结构失败：{e}"))?;
            let columns = col_rows
                .into_iter()
                .map(|r| DbColumnInfo {
                    name: mysql_get_string(&r, 0),
                    data_type: mysql_get_string(&r, 1),
                    nullable: mysql_get_string(&r, 2).eq_ignore_ascii_case("YES"),
                    is_primary_key: mysql_get_string(&r, 3).eq_ignore_ascii_case("PRI"),
                    default_value: mysql_get_opt_string(&r, 4),
                    comment: mysql_get_string(&r, 5),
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
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn browse_database_table(
    app: tauri::AppHandle,
    id: String,
    table: String,
    schema: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<DbQueryResponse, String> {
    let state = app.state::<crate::AppState>();
    let (profile, _) = state
        .databases
        .get_with_secret(&id)
        .map_err(|e| e.to_string())?;
    let lim = limit.unwrap_or(100).clamp(1, 500);
    let off = offset.unwrap_or(0);
    let sql = match normalize_db_type(&profile.db_type).as_str() {
        "postgres" => {
            let s = schema
                .as_deref()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .unwrap_or("public");
            format!(
                "SELECT * FROM \"{}\".\"{}\" LIMIT {} OFFSET {}",
                s.replace('"', "\"\""),
                table.trim().replace('"', "\"\""),
                lim,
                off
            )
        }
        _ => {
            let q_table = format!("`{}`", table.trim().replace('`', "``"));
            if let Some(s) = schema.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                format!(
                    "SELECT * FROM `{}`.{} LIMIT {} OFFSET {}",
                    s.replace('`', "``"),
                    q_table,
                    lim,
                    off
                )
            } else {
                format!("SELECT * FROM {q_table} LIMIT {lim} OFFSET {off}")
            }
        }
    };
    execute_database_sql(
        app,
        id,
        DbQueryRequest {
            sql,
            database: None,
            max_rows: lim,
            timeout_secs: 20,
            allow_write: false,
            allow_dangerous: false,
        },
    )
    .await
}

#[tauri::command]
pub async fn execute_database_sql(
    app: tauri::AppHandle,
    id: String,
    req: DbQueryRequest,
) -> Result<DbQueryResponse, String> {
    let state = app.state::<crate::AppState>();
    let sql = req.sql.trim();
    if sql.is_empty() {
        return Err("SQL 不能为空".into());
    }
    let (profile, pw) = state
        .databases
        .get_with_secret(&id)
        .map_err(|e| e.to_string())?;
    let risk = classify_sql(sql);
    match risk {
        SqlRiskLevel::ReadOnly => {}
        SqlRiskLevel::Write => {
            if profile.read_only {
                return Err(format!(
                    "数据库「{}」已开启只读保护，禁止执行写操作 SQL",
                    profile.name
                ));
            }
            if !req.allow_write {
                return Err("WRITE_CONFIRM_REQUIRED: 检测到写操作 SQL，请确认后再执行".into());
            }
        }
        SqlRiskLevel::Dangerous => {
            if profile.read_only {
                return Err(format!(
                    "数据库「{}」已开启只读保护，严禁执行高危/DDL SQL",
                    profile.name
                ));
            }
            if !req.allow_dangerous {
                return Err(
                    "DANGEROUS_CONFIRM_REQUIRED: 检测到高危 SQL（无 WHERE 的 UPDATE/DELETE 或 DROP/TRUNCATE/ALTER），请二次确认后再执行"
                        .into(),
                );
            }
        }
    }

    let max_rows = req.max_rows.clamp(1, 2000);
    let timeout_secs = req.timeout_secs.clamp(1, 120);
    let started = Instant::now();

    let fut = async {
        match normalize_db_type(&profile.db_type).as_str() {
            "postgres" => {
                let (mut conn, _t) = connect_postgres(
                    &state.servers,
                    &profile,
                    pw.as_deref(),
                    req.database.as_deref(),
                )
                .await?;
                let resp = if risk == SqlRiskLevel::ReadOnly {
                    let mut stream = sqlx::query(sql).fetch(&mut conn);
                    let mut columns = Vec::new();
                    let mut rows = Vec::new();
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
                Ok::<_, anyhow::Error>(resp)
            }
            _ => {
                let (mut conn, _t) = connect_mysql(
                    &state.servers,
                    &profile,
                    pw.as_deref(),
                    req.database.as_deref(),
                )
                .await?;
                let resp = if risk == SqlRiskLevel::ReadOnly {
                    let mut stream = sqlx::query(sql).fetch(&mut conn);
                    let mut columns = Vec::new();
                    let mut rows = Vec::new();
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
                Ok::<_, anyhow::Error>(resp)
            }
        }
    };

    state.databases.touch_usage(&id);
    tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| format!("SQL 执行超时（{timeout_secs}s）"))?
        .map_err(|e| e.to_string())
}

// ---- SQL 分类与类型解码辅助 ----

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

pub fn classify_sql(sql: &str) -> SqlRiskLevel {
    let mut worst = SqlRiskLevel::ReadOnly;
    for stmt in split_sql_statements(sql) {
        let cleaned = strip_strings(&stmt).to_uppercase();
        let tokens: Vec<&str> = cleaned.split_whitespace().collect();
        let level = match tokens.first().copied() {
            None | Some("SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "VALUES") => {
                SqlRiskLevel::ReadOnly
            }
            Some("WITH") => {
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
            Some("INSERT" | "REPLACE" | "MERGE") => SqlRiskLevel::Write,
            Some("UPDATE" | "DELETE") => {
                if tokens.iter().any(|t| *t == "WHERE") {
                    SqlRiskLevel::Write
                } else {
                    SqlRiskLevel::Dangerous
                }
            }
            Some(
                "DROP" | "TRUNCATE" | "ALTER" | "CREATE" | "RENAME" | "GRANT" | "REVOKE"
                | "FLUSH" | "KILL" | "SHUTDOWN" | "CALL" | "DO" | "SET",
            ) => SqlRiskLevel::Dangerous,
            _ => SqlRiskLevel::Write,
        };
        worst = match (worst, level) {
            (SqlRiskLevel::Dangerous, _) | (_, SqlRiskLevel::Dangerous) => SqlRiskLevel::Dangerous,
            (SqlRiskLevel::Write, _) | (_, SqlRiskLevel::Write) => SqlRiskLevel::Write,
            _ => SqlRiskLevel::ReadOnly,
        };
    }
    worst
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

fn strip_strings(stmt: &str) -> String {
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
        } else if c == '"' {
            in_double = true;
            out.push(' ');
        } else if matches!(c, '(' | ')' | ',') {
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
                    .unwrap_or(Value::Null),
                "JSON" | "JSONB" => row.try_get::<Value, _>(i).unwrap_or(Value::Null),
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
