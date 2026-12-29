use super::*;

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("PRAGMA foreign_keys=ON;
      CREATE TABLE IF NOT EXISTS relay_groups(id TEXT PRIMARY KEY,name TEXT UNIQUE NOT NULL);
      CREATE TABLE IF NOT EXISTS relay_management(
        device TEXT PRIMARY KEY REFERENCES relay_devices(id) ON DELETE CASCADE,
        group_id TEXT REFERENCES relay_groups(id) ON DELETE SET NULL,
        stopped INTEGER NOT NULL DEFAULT 0, version TEXT, autostart INTEGER);
      CREATE TABLE IF NOT EXISTS relay_tasks(device TEXT REFERENCES relay_devices(id) ON DELETE CASCADE,kind TEXT, ticket TEXT NOT NULL,payload TEXT NOT NULL,status TEXT NOT NULL,PRIMARY KEY(device,kind));")
}
pub(super) fn groups(db: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare("SELECT id,name FROM relay_groups ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok(json!({"id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?}))
    })?;
    rows.collect()
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Action {
    Group {
        id: Option<String>,
        name: String,
    },
    DeleteGroup {
        id: String,
    },
    Move {
        id: String,
        group: Option<String>,
    },
    Rename {
        id: String,
        name: String,
    },
    Autostart {
        id: String,
        enabled: bool,
    },
    Stop {
        id: String,
    },
    Retry {
        id: String,
        ticket: String,
    },
    Cancel {
        id: String,
        ticket: String,
    },
    Upload,
    Update {
        id: String,
        object: String,
        manifest: String,
        signature: String,
    },
}

pub(super) async fn manage(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Api<Json<Value>> {
    controller(&state, &headers)?;
    let relay = &state.device_relay;
    let done = Ok(Json(json!({"ok":true})));
    let (id, action) = match action {
        Action::Group { id, name } => {
            let req = DeviceName { name };
            let name = valid_name(&req)?;
            let db = relay.db.lock().unwrap();
            if db
                .query_row(
                    "SELECT count(*) FROM relay_groups WHERE name=?1 AND id<>coalesce(?2,'')",
                    params![name, id],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(|_| STORAGE)?
                > 0
            {
                return Err((StatusCode::CONFLICT, "分组名称已存在"));
            }
            if let Some(id) = id {
                if db
                    .execute(
                        "UPDATE relay_groups SET name=?1 WHERE id=?2",
                        params![name, id],
                    )
                    .map_err(|_| STORAGE)?
                    == 0
                {
                    return Err(UNKNOWN);
                }
            } else {
                db.execute(
                    "INSERT INTO relay_groups VALUES(?1,?2)",
                    params![Uuid::new_v4().simple().to_string(), name],
                )
                .map_err(|_| STORAGE)?;
            }
            return done;
        }
        Action::DeleteGroup { id } => {
            if relay
                .db
                .lock()
                .unwrap()
                .execute("DELETE FROM relay_groups WHERE id=?1", [id])
                .map_err(|_| STORAGE)?
                == 0
            {
                return Err(UNKNOWN);
            }
            return done;
        }
        Action::Move { id, group } => {
            let db = relay.db.lock().unwrap();
            if db.execute("INSERT INTO relay_management(device,group_id) SELECT id,?2 FROM relay_devices WHERE id=?1 AND owner='' AND (?2 IS NULL OR EXISTS(SELECT 1 FROM relay_groups WHERE id=?2)) ON CONFLICT(device) DO UPDATE SET group_id=excluded.group_id",params![id,group]).map_err(|_|STORAGE)?==0{return Err((StatusCode::CONFLICT,"设备或分组已不存在"));}
            return done;
        }
        Action::Rename { id, name } => {
            let req = DeviceName { name };
            let name = valid_name(&req)?;
            // Commit the name and its synchronization task in one transaction.
            (id, json!({"kind":"rename","name":name}))
        }
        Action::Autostart { id, enabled } => (id, json!({"kind":"autostart","enabled":enabled})),
        Action::Stop { id } => (id, json!({"kind":"stop"})),
        Action::Retry { id, ticket } => {
            let db = relay.db.lock().unwrap();
            if db.execute("UPDATE relay_tasks SET status='待执行',ticket=?3 WHERE device=?1 AND ticket=?2 AND status NOT IN ('执行中','已完成','等待重启','待执行')",params![id,ticket,Uuid::new_v4().to_string()]).map_err(|_|STORAGE)?==0{return Err((StatusCode::CONFLICT,"任务已执行或已变更"));}
            if let Some(peer) = relay
                .peers
                .lock()
                .unwrap()
                .get(&id)
                .filter(|p| p.version.is_some())
            {
                peer.pending.notify_one();
            }
            return Ok(Json(json!({"pending":true})));
        }
        Action::Cancel { id, ticket } => {
            if relay.db.lock().unwrap().execute("DELETE FROM relay_tasks WHERE device=?1 AND ticket=?2 AND kind<>'rename' AND status NOT IN ('执行中','等待重启','已完成')",params![id,ticket]).map_err(|_|STORAGE)?==0{return Err((StatusCode::CONFLICT,"任务已执行或已变更"));}
            return done;
        }
        Action::Upload => {
            let object = Uuid::new_v4().simple().to_string();
            let url = transfers::sign_object("PUT", "device-updates", &object).await?;
            return Ok(Json(json!({"object":object,"url":url})));
        }
        Action::Update {
            id,
            object,
            manifest,
            signature,
        } => {
            if object.len() != 32
                || !object.bytes().all(|b| b.is_ascii_hexdigit())
                || manifest.len() > 1024
                || signature.len() > 2048
            {
                return Err((StatusCode::BAD_REQUEST, "更新包信息无效"));
            }
            let meta = crate::device_release::verify(&manifest, &signature)
                .map_err(|_| (StatusCode::BAD_REQUEST, "更新清单签名无效"))?;
            (
                id,
                json!({"kind":"update","object":object,"version":meta.version,"manifest":manifest,"signature":signature}),
            )
        }
    };
    if action["kind"] != "stop" {
        let mut conn = relay.db.lock().unwrap();
        let db = conn.transaction().map_err(|_| STORAGE)?;
        let kind = action["kind"].as_str().unwrap();
        let ticket = Uuid::new_v4().to_string();
        let changed=db.execute("INSERT INTO relay_tasks SELECT id,?2,?3,?4,'待执行' FROM relay_devices WHERE id=?1 AND owner='' ON CONFLICT(device,kind) DO UPDATE SET ticket=excluded.ticket,payload=excluded.payload,status='待执行' WHERE relay_tasks.status NOT IN ('执行中','等待重启')",params![id,kind,ticket,action.to_string()]).map_err(|_|STORAGE)?;
        if changed == 0 {
            return Err((StatusCode::CONFLICT, "设备不存在或任务正在执行"));
        }
        if kind == "rename" {
            db.execute(
                "UPDATE relay_devices SET name=?1 WHERE id=?2 AND owner=''",
                params![action["name"].as_str(), id],
            )
            .map_err(|_| STORAGE)?;
        }
        db.commit().map_err(|_| STORAGE)?;
        if let Some(peer) = relay
            .peers
            .lock()
            .unwrap()
            .get(&id)
            .filter(|p| p.version.is_some())
        {
            peer.pending.notify_one();
        }
        return Ok(Json(json!({"pending":true,"ticket":ticket})));
    }
    if relay
        .peers
        .lock()
        .unwrap()
        .get(&id)
        .ok_or(OFFLINE)?
        .version
        .is_none()
    {
        return Err((StatusCode::CONFLICT, "请先在目标电脑安装支持管理的设备端"));
    }
    let result = dispatch(
        &state,
        &headers,
        &id,
        DirectoryRequest {
            path: String::new(),
            operation: Some(FileOperation::Manage { action }),
        },
    )
    .await?;
    Ok(Json(result))
}

pub(super) fn tasks(db: &Connection, id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare_cached(
        "SELECT kind,ticket,status,payload FROM relay_tasks WHERE device=?1 ORDER BY kind",
    )?;
    let rows=stmt.query_map([id],|r|{let a:Value=serde_json::from_str(&r.get::<_,String>(3)?).unwrap_or_default();Ok(json!({"kind":r.get::<_,String>(0)?,"ticket":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,"enabled":a["enabled"],"version":a["version"]}))})?;
    rows.collect()
}

pub(super) fn connected(db: &Connection, id: &str, version: &str) {
    let _=db.execute("UPDATE relay_tasks SET status=CASE WHEN kind='update' AND json_extract(payload,'$.version')=?2 THEN '已完成' WHEN status='等待重启' THEN '版本未生效' ELSE '待执行' END WHERE device=?1 AND status IN ('执行中','等待重启','待执行')",params![id,version]);
    let _=db.execute("INSERT OR IGNORE INTO relay_tasks SELECT id,'rename',?2,json_object('kind','rename','name',name),'待执行' FROM relay_devices WHERE id=?1",params![id,Uuid::new_v4().to_string()]);
}

fn claim(state: &ServerState, id: &str, generation: Uuid) -> Option<(String, Value)> {
    let db = state.device_relay.db.lock().unwrap();
    let peers = state.device_relay.peers.lock().unwrap();
    if peers.get(id)?.generation != generation {
        return None;
    }
    let (ticket,data):(String,String)=db.query_row("SELECT ticket,payload FROM relay_tasks WHERE device=?1 AND status='待执行' ORDER BY kind LIMIT 1",[id],|r|Ok((r.get(0)?,r.get(1)?))).ok()?;
    let mut action: Value = serde_json::from_str(&data).ok()?;
    if action["kind"] == "rename" {
        action["name"] = Value::String(
            db.query_row("SELECT name FROM relay_devices WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .ok()?,
        );
    }
    db.execute(
        "UPDATE relay_tasks SET status='执行中' WHERE ticket=?1",
        [&ticket],
    )
    .ok()?;
    Some((ticket, action))
}

pub(super) async fn deliver(
    state: &ServerState,
    id: &str,
    generation: Uuid,
    socket: &mut WebSocket,
) -> bool {
    while let Some((ticket, mut action)) = claim(state, id, generation) {
        let update = action["kind"] == "update";
        let result = async {
            if update {
                let Ok(url) =
                    transfers::sign_object("GET", "device-updates", action["object"].as_str()?)
                        .await
                else {
                    return Some(json!({"error":"无法生成下载链接"}));
                };
                action["url"] = Value::String(url);
            }
            let req = DirectoryRequest {
                path: String::new(),
                operation: Some(FileOperation::Manage { action }),
            };
            timeout(
                Duration::from_secs(if update { 180 } else { 10 }),
                exchange(socket, &req),
            )
            .await
            .ok()
            .flatten()
        }
        .await;
        let response = result.as_ref().cloned().unwrap_or_default();
        let status = if result.is_none() {
            "待执行"
        } else if response["managed"] != true {
            response["error"].as_str().unwrap_or("未确认")
        } else if update {
            "等待重启"
        } else {
            "已完成"
        };
        record(state, id, generation, &response);
        let db = state.device_relay.db.lock().unwrap();
        if !state
            .device_relay
            .peers
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|p| p.generation == generation)
        {
            return false;
        }
        let _ = db.execute(
            "UPDATE relay_tasks SET status=?1 WHERE ticket=?2",
            params![status, ticket],
        );
        if result.is_none() || status == "等待重启" {
            return false;
        }
    }
    true
}

pub(super) fn record(state: &ServerState, id: &str, generation: Uuid, result: &Value) {
    let db = state.device_relay.db.lock().unwrap();
    let peers = state.device_relay.peers.lock().unwrap();
    if !peers.get(id).is_some_and(|p| p.generation == generation) {
        return;
    }
    let _ = db.execute(
        "UPDATE relay_management SET stopped=?1,autostart=coalesce(?2,autostart) WHERE device=?3",
        params![result["stopped"] == true, result["autostart"].as_bool(), id],
    );
}
