package devicerelay

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/go-chi/chi/v5"
	"github.com/google/uuid"
	"github.com/gorilla/websocket"
	_ "modernc.org/sqlite"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/httpx"
)

const (
	waitTimeout       = 10 * time.Second
	heartbeatInterval = 15 * time.Second
	idleTimeout       = 40 * time.Second
	maxWSMessageBytes = 2 * 1024 * 1024
	maxWriteTextBytes = 256 * 1024
)

const (
	errStorageMsg = "设备存储不可用"
	errOfflineMsg = "设备离线"
	errUnknownMsg = "设备不存在"
)

type Relay struct {
	dataDir string

	dbMu sync.Mutex
	db   *sql.DB

	peersMu sync.Mutex
	peers   map[string]*peer

	transfersMu sync.Mutex
	transfers   map[string]*transferJob

	commandsMu sync.Mutex
	commands   map[string]*commandJob

	upgrader websocket.Upgrader
}

type peer struct {
	version    *string
	pending    chan struct{}
	generation string
	work       chan workItem
	closedCh   chan struct{}
	closeOnce  sync.Once
	closed     atomic.Bool
}

func (p *peer) close() {
	p.closeOnce.Do(func() {
		p.closed.Store(true)
		close(p.closedCh)
	})
}

func (p *peer) isClosed() bool {
	return p.closed.Load()
}

func (p *peer) notifyPending() {
	select {
	case p.pending <- struct{}{}:
	default:
	}
}

type workItem struct {
	ctx     context.Context
	request directoryRequest
	result  chan map[string]any
}

type directoryRequest struct {
	Path      string `json:"path"`
	Operation any    `json:"operation,omitempty"`
}

type textOperationPayload struct {
	Kind      string  `json:"kind"`
	Offset    *int    `json:"offset,omitempty"`
	MaxChars  *int    `json:"max_chars,omitempty"`
	Text      *string `json:"text,omitempty"`
	Overwrite bool    `json:"overwrite,omitempty"`
	Mode      *string `json:"mode,omitempty"`
	OldText   *string `json:"old_text,omitempty"`
	NewText   *string `json:"new_text,omitempty"`
	Content   *string `json:"content,omitempty"`
	All       bool    `json:"all,omitempty"`
}

type directoryResult struct {
	Entries   []directoryEntry `json:"entries"`
	Truncated bool             `json:"truncated"`
	Error     *string          `json:"error"`
}

type directoryEntry struct {
	Name      string `json:"name"`
	Directory bool   `json:"directory"`
	Size      uint64 `json:"size"`
}

type deviceNameReq struct {
	Name string `json:"name"`
}

func Open(dataDir string) (*Relay, error) {
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		return nil, fmt.Errorf("创建设备中继目录失败 %s: %w", dataDir, err)
	}
	dbPath := filepath.Join(dataDir, "device-relay.db")
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		return nil, fmt.Errorf("打开设备中继数据库失败 %s: %w", dbPath, err)
	}
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)

	schema := `
PRAGMA foreign_keys=ON;
PRAGMA busy_timeout=5000;
CREATE TABLE IF NOT EXISTS relay_devices (
	id TEXT PRIMARY KEY,
	owner TEXT NOT NULL,
	name TEXT NOT NULL,
	token_hash TEXT NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS relay_owner ON relay_devices(owner);
CREATE TABLE IF NOT EXISTS relay_download_tokens (
	token_hash TEXT PRIMARY KEY,
	created_by TEXT NOT NULL,
	expires_at INTEGER NOT NULL,
	created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS relay_download_expires ON relay_download_tokens(expires_at);
`
	if _, err := db.Exec(schema); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("初始化设备中继表失败: %w", err)
	}
	if err := initManagementTables(db); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("初始化设备管理表失败: %w", err)
	}

	return &Relay{
		dataDir:   dataDir,
		db:        db,
		peers:     make(map[string]*peer),
		transfers: make(map[string]*transferJob),
		commands:  make(map[string]*commandJob),
		upgrader: websocket.Upgrader{
			ReadBufferSize:  64 * 1024,
			WriteBufferSize: 64 * 1024,
			CheckOrigin:     func(r *http.Request) bool { return true },
		},
	}, nil
}

func (rl *Relay) Close() error {
	rl.peersMu.Lock()
	for id, p := range rl.peers {
		p.close()
		delete(rl.peers, id)
	}
	rl.peersMu.Unlock()

	rl.dbMu.Lock()
	defer rl.dbMu.Unlock()
	if rl.db != nil {
		return rl.db.Close()
	}
	return nil
}

func (rl *Relay) RegisterRoutes(r chi.Router, auth httpx.Authenticator) {
	// Client download
	r.Get("/device-relay/client-info", func(w http.ResponseWriter, req *http.Request) {
		rl.handleClientInfo(w, req, auth)
	})
	r.Post("/device-relay/client-download-link", func(w http.ResponseWriter, req *http.Request) {
		rl.handleCreateDownloadLink(w, req, auth)
	})
	r.Get("/device-relay/client-download", func(w http.ResponseWriter, req *http.Request) {
		rl.handleDownloadClient(w, req, auth)
	})

	// Management
	r.Post("/device-relay/manage", func(w http.ResponseWriter, req *http.Request) {
		rl.handleManage(w, req, auth)
	})

	// Transfers & recycle & blobs
	r.Post("/device-relay/devices/{id}/transfers", func(w http.ResponseWriter, req *http.Request) {
		rl.handleCreateTransfer(w, req, auth)
	})
	r.Post("/device-relay/devices/{id}/recycle", func(w http.ResponseWriter, req *http.Request) {
		rl.handleRecycle(w, req, auth)
	})
	r.Get("/device-relay/transfers/{id}", func(w http.ResponseWriter, req *http.Request) {
		rl.handleTransferStatus(w, req, auth)
	})
	r.Post("/device-relay/transfers/{id}", func(w http.ResponseWriter, req *http.Request) {
		rl.handleStartTransfer(w, req, auth)
	})
	r.Delete("/device-relay/transfers/{id}", func(w http.ResponseWriter, req *http.Request) {
		rl.handleFinishTransfer(w, req, auth)
	})
	r.Post("/device-relay/transfers/{id}/report", rl.handleReportTransfer)
	r.Put("/device-relay/transfers/{id}/progress", rl.handleProgressTransfer)
	r.Get("/device-relay/blob/{id}", rl.handleGetBlob)
	r.Put("/device-relay/blob/{id}", rl.handlePutBlob)

	// Commands
	r.Post("/device-relay/devices/{id}/commands", func(w http.ResponseWriter, req *http.Request) {
		rl.handleCreateCommand(w, req, auth)
	})
	r.Get("/device-relay/commands/{id}", func(w http.ResponseWriter, req *http.Request) {
		rl.handleCommandStatus(w, req, auth)
	})
	r.Delete("/device-relay/commands/{id}", func(w http.ResponseWriter, req *http.Request) {
		rl.handleFinishCommand(w, req, auth)
	})
	r.Post("/device-relay/commands/{id}/output", rl.handleAppendCommandOutput)
	r.Post("/device-relay/commands/{id}/report", rl.handleReportCommand)
	r.Post("/device-relay/commands/{id}/cancel", func(w http.ResponseWriter, req *http.Request) {
		rl.handleCancelCommand(w, req, auth)
	})

	// Core device relay
	r.Post("/device-relay/register", func(w http.ResponseWriter, req *http.Request) {
		rl.handleRegister(w, req, auth)
	})
	r.Put("/device-relay/name", rl.handleRename)
	r.Get("/device-relay/devices", func(w http.ResponseWriter, req *http.Request) {
		rl.handleListDevices(w, req, auth)
	})
	r.Delete("/device-relay/devices/{id}", func(w http.ResponseWriter, req *http.Request) {
		rl.handleRevokeDevice(w, req, auth)
	})
	r.Post("/device-relay/devices/{id}/directory", func(w http.ResponseWriter, req *http.Request) {
		rl.handleDirectory(w, req, auth)
	})
	r.Post("/device-relay/devices/{id}/text", func(w http.ResponseWriter, req *http.Request) {
		rl.handleTextOperation(w, req, auth)
	})
	r.Get("/device-relay/ws", rl.handleConnectWS)
}

func uuidSimple() string {
	return strings.ReplaceAll(uuid.NewString(), "-", "")
}

func controllerAuth(auth httpx.Authenticator, r *http.Request) (string, int, string) {
	owner, ok := auth.Authenticate(r, "")
	if !ok {
		return "", http.StatusUnauthorized, "请使用主端设备凭证"
	}
	if owner == "web-admin" || strings.HasPrefix(owner, "web:") {
		return "", http.StatusForbidden, "只允许已登录的主端设备管理目标设备"
	}
	return owner, 0, ""
}

func validDeviceName(raw string) (string, bool) {
	name := strings.TrimSpace(raw)
	n := utf8.RuneCountInString(name)
	if n == 0 || n > 80 {
		return "", false
	}
	for _, r := range name {
		if unicode.IsControl(r) {
			return "", false
		}
	}
	return name, true
}

func workerHash(r *http.Request) (string, bool) {
	tok := httpx.ExtractBearerToken(r)
	if !strings.HasPrefix(tok, "sgr_") || len(tok) != 68 {
		return "", false
	}
	return crypto.SHA256Hex([]byte(tok)), true
}

func (rl *Relay) findDeviceLocked(hash string) (string, bool, error) {
	var id string
	err := rl.db.QueryRow(
		"SELECT id FROM relay_devices WHERE token_hash=? AND owner=''",
		hash,
	).Scan(&id)
	if errors.Is(err, sql.ErrNoRows) {
		return "", false, nil
	}
	if err != nil {
		return "", false, err
	}
	return id, true, nil
}

func (rl *Relay) handleRegister(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	tok := httpx.ExtractBearerToken(r)
	invite := strings.HasPrefix(tok, "sgjoin_") && len(tok) == 71
	if !invite && (tok == "" || tok != auth.BootstrapToken()) {
		httpx.WriteTextError(w, http.StatusUnauthorized, "请使用当前服务端的接入凭证")
		return
	}
	var req deviceNameReq
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
		return
	}
	name, ok := validDeviceName(req.Name)
	if !ok {
		httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
		return
	}
	id := uuidSimple()
	token := "sgr_" + uuidSimple() + uuidSimple()
	hash := crypto.SHA256Hex([]byte(token))

	rl.dbMu.Lock()
	used, err := func() (bool, error) {
		defer rl.dbMu.Unlock()
		tx, err := rl.db.Begin()
		if err != nil {
			return false, err
		}
		defer tx.Rollback()
		if invite {
			res, err := tx.Exec(`UPDATE relay_download_tokens SET expires_at=0 WHERE token_hash=? AND expires_at>?`, "invite:"+crypto.SHA256Hex([]byte(tok)), time.Now().Unix())
			if err != nil {
				return false, err
			}
			n, err := res.RowsAffected()
			if err != nil || n != 1 {
				return false, err
			}
		}
		_, err = tx.Exec("INSERT INTO relay_devices (id, owner, name, token_hash) VALUES (?, ?, ?, ?)", id, "", name, hash)
		if err != nil {
			return false, err
		}
		return true, tx.Commit()
	}()
	if err == nil && !used {
		httpx.WriteTextError(w, http.StatusUnauthorized, "邀请已使用或过期，请重新复制下载链接")
		return
	}
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"id":    id,
		"token": token,
	})
}

func (rl *Relay) handleRename(w http.ResponseWriter, r *http.Request) {
	hash, ok := workerHash(r)
	if !ok {
		httpx.WriteTextError(w, http.StatusUnauthorized, "缺少设备凭证")
		return
	}
	var req deviceNameReq
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
		return
	}
	name, ok := validDeviceName(req.Name)
	if !ok {
		httpx.WriteTextError(w, http.StatusBadRequest, "设备名称应为 1 至 80 个字符")
		return
	}

	rl.dbMu.Lock()
	res, err := rl.db.Exec(
		`UPDATE relay_devices SET name=CASE WHEN EXISTS(
			SELECT 1 FROM relay_tasks WHERE device=relay_devices.id AND kind='rename' AND status<>'已完成'
		) THEN name ELSE ? END WHERE token_hash=? AND owner=''`,
		name, hash,
	)
	rl.dbMu.Unlock()
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}
	aff, _ := res.RowsAffected()
	if aff == 0 {
		httpx.WriteTextError(w, http.StatusUnauthorized, "设备凭证无效")
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleListDevices(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if _, status, msg := controllerAuth(auth, r); status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}

	rl.dbMu.Lock()
	defer rl.dbMu.Unlock()

	rows, err := rl.db.Query(
		`SELECT d.id, d.name, m.group_id, m.stopped, m.version, m.autostart
		 FROM relay_devices d
		 LEFT JOIN relay_management m ON m.device=d.id
		 WHERE d.owner=?
		 ORDER BY d.name, d.id`,
		"",
	)
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}

	type rawDev struct {
		id        string
		name      string
		groupID   sql.NullString
		stopped   sql.NullInt64
		version   sql.NullString
		autostart sql.NullInt64
	}
	var rawDevs []rawDev
	for rows.Next() {
		var rd rawDev
		if err := rows.Scan(&rd.id, &rd.name, &rd.groupID, &rd.stopped, &rd.version, &rd.autostart); err != nil {
			_ = rows.Close()
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		rawDevs = append(rawDevs, rd)
	}
	if err := rows.Err(); err != nil {
		_ = rows.Close()
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}
	_ = rows.Close()

	rl.peersMu.Lock()
	onlineMap := make(map[string]bool, len(rawDevs))
	for _, rd := range rawDevs {
		if p, ok := rl.peers[rd.id]; ok && !p.isClosed() {
			onlineMap[rd.id] = true
		}
	}
	rl.peersMu.Unlock()

	items := make([]map[string]any, 0, len(rawDevs))
	for _, rd := range rawDevs {
		tasks, err := queryTasksLocked(rl.db, rd.id)
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		var groupID any
		if rd.groupID.Valid {
			groupID = rd.groupID.String
		}
		stopped := rd.stopped.Valid && rd.stopped.Int64 != 0
		var version any
		if rd.version.Valid {
			version = rd.version.String
		}
		var autostart any
		if rd.autostart.Valid {
			autostart = rd.autostart.Int64 != 0
		}
		items = append(items, map[string]any{
			"id":        rd.id,
			"name":      rd.name,
			"online":    onlineMap[rd.id],
			"group_id":  groupID,
			"stopped":   stopped,
			"tasks":     tasks,
			"version":   version,
			"autostart": autostart,
		})
	}

	groups, err := queryGroupsLocked(rl.db)
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"devices": items,
		"groups":  groups,
	})
}

func (rl *Relay) handleRevokeDevice(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if _, status, msg := controllerAuth(auth, r); status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")

	rl.dbMu.Lock()
	res, err := rl.db.Exec("DELETE FROM relay_devices WHERE id=? AND owner=?", id, "")
	rl.dbMu.Unlock()
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}
	if aff, _ := res.RowsAffected(); aff == 0 {
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}

	rl.peersMu.Lock()
	if p, ok := rl.peers[id]; ok {
		p.close()
		delete(rl.peers, id)
	}
	rl.peersMu.Unlock()

	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleDirectory(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	id := chi.URLParam(r, "id")
	var req directoryRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, "路径不正确")
		return
	}
	result, status, msg := rl.dispatch(r.Context(), auth, r, id, directoryRequest{
		Path:      req.Path,
		Operation: nil,
	})
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	// Validate DirectoryResult shape (must contain entries array and truncated bool).
	if _, ok := result["entries"].([]any); !ok {
		httpx.WriteTextError(w, http.StatusBadGateway, "设备返回了无效目录")
		return
	}
	if _, ok := result["truncated"].(bool); !ok {
		httpx.WriteTextError(w, http.StatusBadGateway, "设备返回了无效目录")
		return
	}
	raw, err := json.Marshal(result)
	if err != nil {
		httpx.WriteTextError(w, http.StatusBadGateway, "设备返回了无效目录")
		return
	}
	var dirRes directoryResult
	if err := json.Unmarshal(raw, &dirRes); err != nil {
		httpx.WriteTextError(w, http.StatusBadGateway, "设备返回了无效目录")
		return
	}
	if dirRes.Entries == nil {
		dirRes.Entries = []directoryEntry{}
	}
	httpx.WriteJSON(w, http.StatusOK, dirRes)
}

func (rl *Relay) handleTextOperation(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	id := chi.URLParam(r, "id")
	var rawReq struct {
		Path      string                `json:"path"`
		Operation *textOperationPayload `json:"operation"`
	}
	if err := httpx.DecodeJSON(r, &rawReq); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
		return
	}
	if rawReq.Operation == nil || rawReq.Path == "" {
		httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
		return
	}

	var op map[string]any
	switch rawReq.Operation.Kind {
	case "read_text":
		op = map[string]any{"kind": "read_text"}
		if rawReq.Operation.Offset != nil {
			if *rawReq.Operation.Offset < 0 {
				httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
				return
			}
			op["offset"] = *rawReq.Operation.Offset
		}
		if rawReq.Operation.MaxChars != nil {
			if *rawReq.Operation.MaxChars < 0 {
				httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
				return
			}
			op["max_chars"] = *rawReq.Operation.MaxChars
		}
	case "create_text":
		if rawReq.Operation.Text == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
			return
		}
		if len(*rawReq.Operation.Text) > maxWriteTextBytes {
			httpx.WriteTextError(w, http.StatusBadRequest, "文本不能超过 256 KiB")
			return
		}
		op = map[string]any{
			"kind":      "create_text",
			"text":      *rawReq.Operation.Text,
			"overwrite": rawReq.Operation.Overwrite,
		}
	case "edit_text":
		if rawReq.Operation.Mode == nil {
			httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
			return
		}
		totalLen := 0
		if rawReq.Operation.OldText != nil {
			totalLen += len(*rawReq.Operation.OldText)
		}
		if rawReq.Operation.NewText != nil {
			totalLen += len(*rawReq.Operation.NewText)
		}
		if rawReq.Operation.Content != nil {
			totalLen += len(*rawReq.Operation.Content)
		}
		if totalLen > maxWriteTextBytes {
			httpx.WriteTextError(w, http.StatusBadRequest, "编辑内容不能超过 256 KiB")
			return
		}
		op = map[string]any{
			"kind": "edit_text",
			"mode": *rawReq.Operation.Mode,
			"all":  rawReq.Operation.All,
		}
		if rawReq.Operation.OldText != nil {
			op["old_text"] = *rawReq.Operation.OldText
		}
		if rawReq.Operation.NewText != nil {
			op["new_text"] = *rawReq.Operation.NewText
		}
		if rawReq.Operation.Content != nil {
			op["content"] = *rawReq.Operation.Content
		}
	default:
		httpx.WriteTextError(w, http.StatusBadRequest, "缺少文件操作或路径")
		return
	}

	result, status, msg := rl.dispatch(r.Context(), auth, r, id, directoryRequest{
		Path:      rawReq.Path,
		Operation: op,
	})
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	if _, hasOp := result["operation"]; !hasOp {
		httpx.WriteTextError(w, http.StatusBadGateway, "设备端版本过旧，请更新后重试")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, result)
}

func (rl *Relay) dispatch(
	ctx context.Context,
	auth httpx.Authenticator,
	r *http.Request,
	id string,
	req directoryRequest,
) (map[string]any, int, string) {
	if _, status, msg := controllerAuth(auth, r); status != 0 {
		return nil, status, msg
	}
	if len(req.Path) > 8192 || strings.ContainsRune(req.Path, 0) {
		return nil, http.StatusBadRequest, "路径不正确"
	}

	resCh := make(chan map[string]any, 1)

	rl.dbMu.Lock()
	var dummy int
	err := rl.db.QueryRow("SELECT 1 FROM relay_devices WHERE id=? AND owner=?", id, "").Scan(&dummy)
	rl.dbMu.Unlock()
	if errors.Is(err, sql.ErrNoRows) {
		return nil, http.StatusNotFound, errUnknownMsg
	}
	if err != nil {
		return nil, http.StatusInternalServerError, errStorageMsg
	}

	rl.peersMu.Lock()
	p, ok := rl.peers[id]
	if !ok || p.isClosed() {
		rl.peersMu.Unlock()
		return nil, http.StatusServiceUnavailable, errOfflineMsg
	}
	workCtx, cancelWork := context.WithTimeout(ctx, waitTimeout)
	defer cancelWork()

	item := workItem{
		ctx:     workCtx,
		request: req,
		result:  resCh,
	}
	var sent bool
	var closed bool
	select {
	case <-p.closedCh:
		closed = true
	default:
		select {
		case <-p.closedCh:
			closed = true
		case p.work <- item:
			sent = true
		default:
		}
	}
	rl.peersMu.Unlock()

	if closed {
		return nil, http.StatusServiceUnavailable, errOfflineMsg
	}
	if !sent {
		return nil, http.StatusTooManyRequests, "设备正在处理其他请求"
	}

	select {
	case resp, ok := <-resCh:
		if !ok {
			return nil, http.StatusServiceUnavailable, errOfflineMsg
		}
		return resp, 0, ""
	case <-p.closedCh:
		// Check if response arrived right before close.
		select {
		case resp, ok := <-resCh:
			if ok {
				return resp, 0, ""
			}
		default:
		}
		return nil, http.StatusServiceUnavailable, errOfflineMsg
	case <-workCtx.Done():
		if errors.Is(workCtx.Err(), context.DeadlineExceeded) {
			return nil, http.StatusGatewayTimeout, "等待设备响应超时"
		}
		return nil, http.StatusServiceUnavailable, errOfflineMsg
	}
}

func (rl *Relay) handleConnectWS(w http.ResponseWriter, r *http.Request) {
	hash, ok := workerHash(r)
	if !ok {
		httpx.WriteTextError(w, http.StatusUnauthorized, "缺少设备凭证")
		return
	}
	rl.dbMu.Lock()
	_, found, err := rl.findDeviceLocked(hash)
	rl.dbMu.Unlock()
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}
	if !found {
		httpx.WriteTextError(w, http.StatusUnauthorized, "设备凭证无效")
		return
	}

	conn, err := rl.upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	conn.SetReadLimit(maxWSMessageBytes)
	go rl.servePeer(conn, hash, r.Header.Clone())
}

type wsSession struct {
	conn     *websocket.Conn
	writeMu  sync.Mutex
	textCh   chan []byte
	errCh    chan struct{}
	lastSeen atomic.Int64
}

func (s *wsSession) touch() {
	s.lastSeen.Store(time.Now().UnixNano())
}

func (s *wsSession) sinceLastSeen() time.Duration {
	return time.Since(time.Unix(0, s.lastSeen.Load()))
}

func (s *wsSession) writePing(timeout time.Duration) error {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	_ = s.conn.SetWriteDeadline(time.Now().Add(timeout))
	return s.conn.WriteMessage(websocket.PingMessage, nil)
}

func (s *wsSession) writeText(data []byte, timeout time.Duration) error {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	_ = s.conn.SetWriteDeadline(time.Now().Add(timeout))
	return s.conn.WriteMessage(websocket.TextMessage, data)
}

func (s *wsSession) exchange(req directoryRequest, timeout time.Duration) (map[string]any, bool) {
	raw, err := json.Marshal(req)
	if err != nil {
		return nil, false
	}
	if err := s.writeText(raw, timeout); err != nil {
		return nil, false
	}
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	select {
	case msg, ok := <-s.textCh:
		if !ok {
			return nil, false
		}
		var resp map[string]any
		if err := json.Unmarshal(msg, &resp); err != nil {
			return nil, false
		}
		return resp, true
	case <-s.errCh:
		return nil, false
	case <-timer.C:
		return nil, false
	}
}

func (rl *Relay) servePeer(conn *websocket.Conn, hash string, headers http.Header) {
	defer conn.Close()

	generation := uuid.NewString()
	p := &peer{
		pending:    make(chan struct{}, 1),
		generation: generation,
		work:       make(chan workItem, 4),
		closedCh:   make(chan struct{}),
	}

	var id string
	rl.dbMu.Lock()
	foundID, found, err := rl.findDeviceLocked(hash)
	if err != nil || !found {
		rl.dbMu.Unlock()
		return
	}
	id = foundID

	var version *string
	if v := headers.Get("X-Device-Version"); len(v) > 0 && len(v) <= 32 {
		vCopy := v
		version = &vCopy
	}
	var autostart *bool
	if raw := headers.Get("X-Device-Autostart"); raw == "true" || raw == "false" {
		b := raw == "true"
		autostart = &b
	}
	var versionArg any
	if version != nil {
		versionArg = *version
	}
	var autostartArg any
	if autostart != nil {
		if *autostart {
			autostartArg = 1
		} else {
			autostartArg = 0
		}
	}
	_, err = rl.db.Exec(
		`INSERT INTO relay_management(device, version, autostart) VALUES (?, ?, ?)
		 ON CONFLICT(device) DO UPDATE SET stopped=0, version=excluded.version, autostart=excluded.autostart`,
		id, versionArg, autostartArg,
	)
	if err != nil {
		rl.dbMu.Unlock()
		return
	}
	if version != nil {
		managementConnectedLocked(rl.db, id, *version)
		p.notifyPending()
	}
	p.version = version

	rl.peersMu.Lock()
	if old, exists := rl.peers[id]; exists {
		old.close()
	}
	rl.peers[id] = p
	rl.peersMu.Unlock()
	rl.dbMu.Unlock()

	defer func() {
		p.close()
		rl.peersMu.Lock()
		if cur, ok := rl.peers[id]; ok && cur.generation == generation {
			delete(rl.peers, id)
		}
		rl.peersMu.Unlock()
	}()

	sess := &wsSession{
		conn:   conn,
		textCh: make(chan []byte, 1),
		errCh:  make(chan struct{}),
	}
	sess.touch()

	conn.SetPingHandler(func(appData string) error {
		sess.touch()
		sess.writeMu.Lock()
		defer sess.writeMu.Unlock()
		_ = conn.SetWriteDeadline(time.Now().Add(waitTimeout))
		return conn.WriteControl(websocket.PongMessage, []byte(appData), time.Now().Add(waitTimeout))
	})
	conn.SetPongHandler(func(appData string) error {
		sess.touch()
		if appData == "auto:1" || appData == "auto:0" {
			rl.recordManagement(id, generation, map[string]any{"autostart": appData == "auto:1"})
		}
		return nil
	})

	// Dedicated reader goroutine.
	go func() {
		defer close(sess.errCh)
		for {
			msgType, payload, err := conn.ReadMessage()
			if err != nil {
				return
			}
			if msgType == websocket.TextMessage {
				select {
				case sess.textCh <- payload:
				case <-p.closedCh:
					return
				}
			} else {
				return
			}
		}
	}()

	ticker := time.NewTicker(heartbeatInterval)
	defer ticker.Stop()

	for {
		select {
		case <-p.closedCh:
			return
		case <-sess.errCh:
			return
		case <-sess.textCh:
			// Unsolicited text message while idle closes the session (matches Rust serve).
			return
		case <-ticker.C:
			if sess.sinceLastSeen() >= idleTimeout {
				return
			}
			if err := sess.writePing(waitTimeout); err != nil {
				return
			}
		case <-p.pending:
			if !rl.deliverTasks(id, generation, sess) {
				return
			}
			sess.touch()
		case work := <-p.work:
			if work.ctx.Err() != nil {
				continue
			}
			if !rl.isCurrentPeer(id, generation) {
				return
			}
			resp, ok := sess.exchange(work.request, waitTimeout)
			if !ok {
				close(work.result)
				return
			}
			sess.touch()
			stopped, _ := resp["stopped"].(bool)
			if managed, _ := resp["managed"].(bool); managed {
				rl.recordManagement(id, generation, resp)
			}
			select {
			case work.result <- resp:
			default:
			}
			if stopped {
				return
			}
		}
	}
}

func (rl *Relay) isCurrentPeer(id, generation string) bool {
	rl.peersMu.Lock()
	defer rl.peersMu.Unlock()
	p, ok := rl.peers[id]
	return ok && p.generation == generation
}

func (rl *Relay) hasOnlinePeer(id string) bool {
	rl.peersMu.Lock()
	defer rl.peersMu.Unlock()
	p, ok := rl.peers[id]
	return ok && !p.isClosed()
}
