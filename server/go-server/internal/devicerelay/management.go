package devicerelay

import (
	"database/sql"
	"encoding/json"
	"net/http"
	"time"

	"github.com/google/uuid"

	"shiguang-server/internal/httpx"
)

func initManagementTables(db *sql.DB) error {
	_, err := db.Exec(`
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS relay_groups(
	id TEXT PRIMARY KEY,
	name TEXT UNIQUE NOT NULL
);
CREATE TABLE IF NOT EXISTS relay_management(
	device TEXT PRIMARY KEY REFERENCES relay_devices(id) ON DELETE CASCADE,
	group_id TEXT REFERENCES relay_groups(id) ON DELETE SET NULL,
	stopped INTEGER NOT NULL DEFAULT 0,
	version TEXT,
	autostart INTEGER
);
CREATE TABLE IF NOT EXISTS relay_tasks(
	device TEXT REFERENCES relay_devices(id) ON DELETE CASCADE,
	kind TEXT,
	ticket TEXT NOT NULL,
	payload TEXT NOT NULL,
	status TEXT NOT NULL,
	PRIMARY KEY(device, kind)
);`)
	return err
}

func queryGroupsLocked(db *sql.DB) ([]map[string]any, error) {
	rows, err := db.Query("SELECT id, name FROM relay_groups ORDER BY name")
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]map[string]any, 0)
	for rows.Next() {
		var id, name string
		if err := rows.Scan(&id, &name); err != nil {
			return nil, err
		}
		out = append(out, map[string]any{"id": id, "name": name})
	}
	return out, rows.Err()
}

func queryTasksLocked(db *sql.DB, deviceID string) ([]map[string]any, error) {
	rows, err := db.Query(
		"SELECT kind, ticket, status, payload FROM relay_tasks WHERE device=? ORDER BY kind",
		deviceID,
	)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]map[string]any, 0)
	for rows.Next() {
		var kind, ticket, status, payload string
		if err := rows.Scan(&kind, &ticket, &status, &payload); err != nil {
			return nil, err
		}
		var parsed map[string]any
		_ = json.Unmarshal([]byte(payload), &parsed)
		var enabledVal any
		var versionVal any
		if parsed != nil {
			enabledVal = parsed["enabled"]
			versionVal = parsed["version"]
		}
		out = append(out, map[string]any{
			"kind":    kind,
			"ticket":  ticket,
			"status":  status,
			"enabled": enabledVal,
			"version": versionVal,
		})
	}
	return out, rows.Err()
}

type manageActionReq struct {
	Kind      string  `json:"kind"`
	ID        *string `json:"id"`
	Name      *string `json:"name"`
	Group     *string `json:"group"`
	Enabled   *bool   `json:"enabled"`
	Ticket    *string `json:"ticket"`
	Object    *string `json:"object"`
	Manifest  *string `json:"manifest"`
	Signature *string `json:"signature"`
}

func isASCIIHex(s string) bool {
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')) {
			return false
		}
	}
	return true
}

func (rl *Relay) handleManage(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if _, status, msg := controllerAuth(auth, r); status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	var req manageActionReq
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
		return
	}

	var deviceID string
	var action map[string]any

	switch req.Kind {
	case "group":
		if req.Name == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
			return
		}
		name, ok := validDeviceName(*req.Name)
		if !ok {
			httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
			return
		}
		var idArg any
		if req.ID != nil {
			idArg = *req.ID
		}
		rl.dbMu.Lock()
		var cnt int64
		err := rl.db.QueryRow(
			"SELECT count(*) FROM relay_groups WHERE name=? AND id<>coalesce(?,'')",
			name, idArg,
		).Scan(&cnt)
		if err != nil {
			rl.dbMu.Unlock()
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		if cnt > 0 {
			rl.dbMu.Unlock()
			httpx.WriteTextError(w, http.StatusConflict, "分组名称已存在")
			return
		}
		if req.ID != nil {
			res, err := rl.db.Exec("UPDATE relay_groups SET name=? WHERE id=?", name, *req.ID)
			rl.dbMu.Unlock()
			if err != nil {
				httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
				return
			}
			if aff, _ := res.RowsAffected(); aff == 0 {
				httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
				return
			}
		} else {
			_, err := rl.db.Exec("INSERT INTO relay_groups VALUES(?, ?)", uuidSimple(), name)
			rl.dbMu.Unlock()
			if err != nil {
				httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
				return
			}
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true})
		return

	case "delete_group":
		if req.ID == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
			return
		}
		rl.dbMu.Lock()
		res, err := rl.db.Exec("DELETE FROM relay_groups WHERE id=?", *req.ID)
		rl.dbMu.Unlock()
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		if aff, _ := res.RowsAffected(); aff == 0 {
			httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true})
		return

	case "move":
		if req.ID == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
			return
		}
		var groupArg any
		if req.Group != nil {
			groupArg = *req.Group
		}
		rl.dbMu.Lock()
		res, err := rl.db.Exec(
			`INSERT INTO relay_management(device, group_id)
			 SELECT id, ? FROM relay_devices
			 WHERE id=? AND owner='' AND (? IS NULL OR EXISTS(SELECT 1 FROM relay_groups WHERE id=?))
			 ON CONFLICT(device) DO UPDATE SET group_id=excluded.group_id`,
			groupArg, *req.ID, groupArg, groupArg,
		)
		rl.dbMu.Unlock()
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		if aff, _ := res.RowsAffected(); aff == 0 {
			httpx.WriteTextError(w, http.StatusConflict, "设备或分组已不存在")
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true})
		return

	case "rename":
		if req.ID == nil || req.Name == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
			return
		}
		name, ok := validDeviceName(*req.Name)
		if !ok {
			httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
			return
		}
		deviceID = *req.ID
		action = map[string]any{"kind": "rename", "name": name}

	case "autostart":
		if req.ID == nil || req.Enabled == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
			return
		}
		deviceID = *req.ID
		action = map[string]any{"kind": "autostart", "enabled": *req.Enabled}

	case "stop":
		if req.ID == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
			return
		}
		deviceID = *req.ID
		action = map[string]any{"kind": "stop"}

	case "retry":
		if req.ID == nil || req.Ticket == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
			return
		}
		rl.dbMu.Lock()
		res, err := rl.db.Exec(
			`UPDATE relay_tasks SET status='待执行', ticket=?
			 WHERE device=? AND ticket=? AND status NOT IN ('执行中','已完成','等待重启','待执行')`,
			uuid.NewString(), *req.ID, *req.Ticket,
		)
		rl.dbMu.Unlock()
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		if aff, _ := res.RowsAffected(); aff == 0 {
			httpx.WriteTextError(w, http.StatusConflict, "任务已执行或已变更")
			return
		}
		rl.notifyPeerIfManaged(*req.ID)
		httpx.WriteJSON(w, http.StatusOK, map[string]any{"pending": true})
		return

	case "cancel":
		if req.ID == nil || req.Ticket == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
			return
		}
		rl.dbMu.Lock()
		res, err := rl.db.Exec(
			`DELETE FROM relay_tasks
			 WHERE device=? AND ticket=? AND kind<>'rename' AND status NOT IN ('执行中','等待重启','已完成')`,
			*req.ID, *req.Ticket,
		)
		rl.dbMu.Unlock()
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		if aff, _ := res.RowsAffected(); aff == 0 {
			httpx.WriteTextError(w, http.StatusConflict, "任务已执行或已变更")
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true})
		return

	case "upload":
		object := uuidSimple()
		signedURL, status, msg := signObject("PUT", "device-updates", object)
		if status != 0 {
			httpx.WriteTextError(w, status, msg)
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]any{
			"object": object,
			"url":    signedURL,
		})
		return

	case "update":
		if req.ID == nil || req.Object == nil || req.Manifest == nil || req.Signature == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "更新包信息无效")
			return
		}
		object := *req.Object
		manifest := *req.Manifest
		signature := *req.Signature
		if len(object) != 32 || !isASCIIHex(object) || len(manifest) > 1024 || len(signature) > 2048 {
			httpx.WriteTextError(w, http.StatusBadRequest, "更新包信息无效")
			return
		}
		meta, err := VerifyRelease(manifest, signature)
		if err != nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "更新清单签名无效")
			return
		}
		deviceID = *req.ID
		action = map[string]any{
			"kind":      "update",
			"object":    object,
			"version":   meta.Version,
			"manifest":  manifest,
			"signature": signature,
		}

	default:
		httpx.WriteTextError(w, http.StatusBadRequest, "请求参数无效")
		return
	}

	kind, _ := action["kind"].(string)
	if kind != "stop" {
		payloadBytes, err := json.Marshal(action)
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		ticket := uuid.NewString()

		rl.dbMu.Lock()
		tx, err := rl.db.Begin()
		if err != nil {
			rl.dbMu.Unlock()
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		res, err := tx.Exec(
			`INSERT INTO relay_tasks
			 SELECT id, ?, ?, ?, '待执行' FROM relay_devices WHERE id=? AND owner=''
			 ON CONFLICT(device, kind) DO UPDATE SET
			   ticket=excluded.ticket,
			   payload=excluded.payload,
			   status='待执行'
			 WHERE relay_tasks.status NOT IN ('执行中','等待重启')`,
			kind, ticket, string(payloadBytes), deviceID,
		)
		if err != nil {
			_ = tx.Rollback()
			rl.dbMu.Unlock()
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		aff, _ := res.RowsAffected()
		if aff == 0 {
			_ = tx.Rollback()
			rl.dbMu.Unlock()
			httpx.WriteTextError(w, http.StatusConflict, "设备不存在或任务正在执行")
			return
		}
		if kind == "rename" {
			if _, err := tx.Exec(
				"UPDATE relay_devices SET name=? WHERE id=? AND owner=''",
				action["name"], deviceID,
			); err != nil {
				_ = tx.Rollback()
				rl.dbMu.Unlock()
				httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
				return
			}
		}
		if err := tx.Commit(); err != nil {
			rl.dbMu.Unlock()
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		rl.dbMu.Unlock()

		rl.notifyPeerIfManaged(deviceID)
		httpx.WriteJSON(w, http.StatusOK, map[string]any{
			"pending": true,
			"ticket":  ticket,
		})
		return
	}

	// kind == "stop"
	rl.peersMu.Lock()
	p, ok := rl.peers[deviceID]
	if !ok || p.isClosed() {
		rl.peersMu.Unlock()
		httpx.WriteTextError(w, http.StatusServiceUnavailable, errOfflineMsg)
		return
	}
	hasVersion := p.version != nil
	rl.peersMu.Unlock()
	if !hasVersion {
		httpx.WriteTextError(w, http.StatusConflict, "请先在目标电脑安装支持管理的设备端")
		return
	}

	result, status, msg := rl.dispatch(r.Context(), auth, r, deviceID, directoryRequest{
		Path: "",
		Operation: map[string]any{
			"kind":   "manage",
			"action": action,
		},
	})
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, result)
}

func (rl *Relay) notifyPeerIfManaged(deviceID string) {
	rl.peersMu.Lock()
	p, ok := rl.peers[deviceID]
	if ok && !p.isClosed() && p.version != nil {
		p.notifyPending()
	}
	rl.peersMu.Unlock()
}

func managementConnectedLocked(db *sql.DB, id, version string) {
	_, _ = db.Exec(
		`UPDATE relay_tasks
		 SET status=CASE
		   WHEN kind='update' AND json_extract(payload,'$.version')=? THEN '已完成'
		   WHEN status='等待重启' THEN '版本未生效'
		   ELSE '待执行'
		 END
		 WHERE device=? AND status IN ('执行中','等待重启','待执行')`,
		version, id,
	)
	_, _ = db.Exec(
		`INSERT OR IGNORE INTO relay_tasks
		 SELECT id, 'rename', ?, json_object('kind','rename','name',name), '待执行'
		 FROM relay_devices WHERE id=?`,
		uuid.NewString(), id,
	)
}

func (rl *Relay) claimTask(id, generation string) (string, map[string]any, bool) {
	rl.dbMu.Lock()
	defer rl.dbMu.Unlock()
	if !rl.isCurrentPeer(id, generation) {
		return "", nil, false
	}
	var ticket, data string
	err := rl.db.QueryRow(
		"SELECT ticket, payload FROM relay_tasks WHERE device=? AND status='待执行' ORDER BY kind LIMIT 1",
		id,
	).Scan(&ticket, &data)
	if err != nil {
		return "", nil, false
	}
	var action map[string]any
	if err := json.Unmarshal([]byte(data), &action); err != nil {
		return "", nil, false
	}
	if action["kind"] == "rename" {
		var name string
		if err := rl.db.QueryRow("SELECT name FROM relay_devices WHERE id=?", id).Scan(&name); err != nil {
			return "", nil, false
		}
		action["name"] = name
	}
	if _, err := rl.db.Exec("UPDATE relay_tasks SET status='执行中' WHERE ticket=?", ticket); err != nil {
		return "", nil, false
	}
	return ticket, action, true
}

func (rl *Relay) deliverTasks(id, generation string, sess *wsSession) bool {
	for {
		ticket, action, ok := rl.claimTask(id, generation)
		if !ok {
			return true
		}
		isUpdate := action["kind"] == "update"
		var response map[string]any
		var hasResult bool

		if isUpdate {
			obj, _ := action["object"].(string)
			signedURL, status, _ := signObject("GET", "device-updates", obj)
			if status != 0 {
				response = map[string]any{"error": "无法生成下载链接"}
				hasResult = true
			} else {
				action["url"] = signedURL
			}
		}

		if !hasResult {
			req := directoryRequest{
				Path: "",
				Operation: map[string]any{
					"kind":   "manage",
					"action": action,
				},
			}
			timeout := 10 * time.Second
			if isUpdate {
				timeout = 180 * time.Second
			}
			resp, exchanged := sess.exchange(req, timeout)
			if exchanged {
				response = resp
				hasResult = true
			}
		}

		if response == nil {
			response = map[string]any{}
		}
		managed, _ := response["managed"].(bool)
		var statusStr string
		if !hasResult {
			statusStr = "待执行"
		} else if !managed {
			if errStr, ok := response["error"].(string); ok && errStr != "" {
				statusStr = errStr
			} else {
				statusStr = "未确认"
			}
		} else if isUpdate {
			statusStr = "等待重启"
		} else {
			statusStr = "已完成"
		}

		rl.recordManagement(id, generation, response)

		rl.dbMu.Lock()
		if !rl.isCurrentPeer(id, generation) {
			rl.dbMu.Unlock()
			return false
		}
		_, _ = rl.db.Exec("UPDATE relay_tasks SET status=? WHERE ticket=?", statusStr, ticket)
		rl.dbMu.Unlock()

		if !hasResult || statusStr == "等待重启" {
			return false
		}
	}
}

func (rl *Relay) recordManagement(id, generation string, result map[string]any) {
	rl.dbMu.Lock()
	defer rl.dbMu.Unlock()
	if !rl.isCurrentPeer(id, generation) {
		return
	}
	stopped := 0
	if b, ok := result["stopped"].(bool); ok && b {
		stopped = 1
	}
	var autostart any
	if b, ok := result["autostart"].(bool); ok {
		if b {
			autostart = 1
		} else {
			autostart = 0
		}
	}
	_, _ = rl.db.Exec(
		"UPDATE relay_management SET stopped=?, autostart=coalesce(?, autostart) WHERE device=?",
		stopped, autostart, id,
	)
}
