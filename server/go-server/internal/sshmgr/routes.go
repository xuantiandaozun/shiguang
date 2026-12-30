package sshmgr

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"sync"

	"github.com/go-chi/chi/v5"
	"github.com/gorilla/websocket"
	"golang.org/x/crypto/ssh"

	"shiguang-server/internal/httpx"
	"shiguang-server/internal/protocol"
)

var wsUpgrader = websocket.Upgrader{
	CheckOrigin: func(r *http.Request) bool { return true },
}

// RegisterRoutes mounts all SSH server, async task, PTY terminal, and SFTP endpoints on r.
func (m *Manager) RegisterRoutes(r chi.Router, auth httpx.Authenticator) {
	requireAuth := func(w http.ResponseWriter, req *http.Request, queryToken string) bool {
		if auth == nil {
			return true
		}
		if _, ok := auth.Authenticate(req, queryToken); !ok {
			httpx.WriteError(w, http.StatusUnauthorized, "未授权或令牌无效")
			return false
		}
		return true
	}

	r.Get("/servers", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		list, err := m.ListServers()
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, list)
	})

	r.Post("/servers", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		var body protocol.UpsertServerRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		srv, err := m.CreateServer(body)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, srv)
	})

	r.Get("/servers/tasks", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		httpx.WriteJSON(w, http.StatusOK, m.ListTasks())
	})

	r.Get("/servers/tasks/{task_id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		taskID := chi.URLParam(req, "task_id")
		q := req.URL.Query()
		var offset *uint64
		if raw := strings.TrimSpace(q.Get("offset")); raw != "" {
			if v, err := strconv.ParseUint(raw, 10, 64); err == nil {
				offset = &v
			}
		}
		var maxBytes uint64 = 64 * 1024
		if raw := strings.TrimSpace(q.Get("max_bytes")); raw != "" {
			if v, err := strconv.ParseUint(raw, 10, 64); err == nil {
				maxBytes = v
			}
		}
		res, err := m.GetTaskOutput(taskID, offset, maxBytes)
		if err != nil {
			httpx.WriteError(w, http.StatusNotFound, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Post("/servers/tasks/{task_id}/cancel", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		taskID := chi.URLParam(req, "task_id")
		cancelled, err := m.CancelTask(taskID)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]bool{"cancelled": cancelled})
	})

	r.Get("/servers/{id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		srv, err := m.GetServer(id)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		if srv == nil {
			httpx.WriteError(w, http.StatusNotFound, "未找到指定服务器")
			return
		}
		httpx.WriteJSON(w, http.StatusOK, srv)
	})

	r.Put("/servers/{id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		var body protocol.UpsertServerRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		srv, err := m.UpdateServer(id, body)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, srv)
	})

	r.Delete("/servers/{id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		if err := m.DeleteServer(id); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
	})

	r.Post("/servers/{id}/test", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		res := m.TestConnection(req.Context(), id)
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Post("/servers/{id}/trust-host-key", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		var body protocol.TrustHostKeyRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		if err := m.TrustHostKey(id, body.Fingerprint); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		srv, err := m.GetServer(id)
		if err != nil || srv == nil {
			httpx.WriteError(w, http.StatusNotFound, "未找到指定服务器")
			return
		}
		httpx.WriteJSON(w, http.StatusOK, srv)
	})

	r.Post("/servers/{id}/exec", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		var body protocol.SshExecRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		res, err := m.ExecCommand(req.Context(), id, body, "")
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Get("/servers/{id}/terminal", func(w http.ResponseWriter, req *http.Request) {
		q := req.URL.Query()
		if !requireAuth(w, req, q.Get("token")) {
			return
		}
		id := chi.URLParam(req, "id")
		cols := uint32(80)
		if raw := strings.TrimSpace(q.Get("cols")); raw != "" {
			if v, err := strconv.ParseUint(raw, 10, 32); err == nil && v > 0 {
				cols = uint32(v)
			}
		}
		rows := uint32(24)
		if raw := strings.TrimSpace(q.Get("rows")); raw != "" {
			if v, err := strconv.ParseUint(raw, 10, 32); err == nil && v > 0 {
				rows = uint32(v)
			}
		}
		conn, err := wsUpgrader.Upgrade(w, req, nil)
		if err != nil {
			return
		}
		go m.handleTerminalSocket(conn, id, cols, rows)
	})

	r.Get("/servers/{id}/sftp/list", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		path := req.URL.Query().Get("path")
		res, err := m.SftpList(req.Context(), id, path)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Get("/servers/{id}/sftp/read", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		q := req.URL.Query()
		path := q.Get("path")
		if strings.TrimSpace(path) == "" {
			httpx.WriteError(w, http.StatusBadRequest, "path 不能为空")
			return
		}
		var maxBytes uint64
		if raw := strings.TrimSpace(q.Get("max_bytes")); raw != "" {
			if v, err := strconv.ParseUint(raw, 10, 64); err == nil {
				maxBytes = v
			}
		}
		fromTail := parseBoolQuery(q.Get("from_tail"))
		res, err := m.SftpReadText(req.Context(), id, path, maxBytes, fromTail)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Get("/servers/{id}/sftp/download", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		path := req.URL.Query().Get("path")
		if strings.TrimSpace(path) == "" {
			httpx.WriteError(w, http.StatusBadRequest, "path 不能为空")
			return
		}
		sshClient, sftpClient, file, fileSize, filename, err := m.sftpOpenDownload(req.Context(), id, path)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		defer sshClient.Close()
		defer sftpClient.Close()
		defer file.Close()

		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("Content-Length", strconv.FormatUint(fileSize, 10))
		w.Header().Set("Content-Disposition", fmt.Sprintf(`attachment; filename="%s"`, filename))
		w.WriteHeader(http.StatusOK)
		_, _ = io.Copy(w, file)
	})

	r.Post("/servers/{id}/sftp/upload", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req, "") {
			return
		}
		id := chi.URLParam(req, "id")
		q := req.URL.Query()
		path := q.Get("path")
		if strings.TrimSpace(path) == "" {
			httpx.WriteError(w, http.StatusBadRequest, "path 不能为空")
			return
		}
		overwrite := parseBoolQuery(q.Get("overwrite"))
		defer req.Body.Close()
		written, err := m.SftpUploadReader(req.Context(), id, path, overwrite, req.Body)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]any{
			"ok":    true,
			"path":  path,
			"bytes": written,
		})
	})
}

func (m *Manager) handleTerminalSocket(ws *websocket.Conn, serverID string, cols, rows uint32) {
	defer ws.Close()

	var writeMu sync.Mutex
	sendMsg := func(msg protocol.TerminalWsServerMsg) error {
		writeMu.Lock()
		defer writeMu.Unlock()
		return ws.WriteJSON(msg)
	}

	sshClient, summary, err := m.DialSSH(nil, serverID)
	if err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: err.Error(),
		})
		return
	}
	defer sshClient.Close()

	session, err := sshClient.NewSession()
	if err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: "打开 SSH 终端通道失败：" + err.Error(),
		})
		return
	}
	defer session.Close()

	c := clampUint32(cols, 20, 500)
	r := clampUint32(rows, 5, 200)
	modes := ssh.TerminalModes{
		ssh.ECHO:          1,
		ssh.TTY_OP_ISPEED: 14400,
		ssh.TTY_OP_OSPEED: 14400,
	}
	if err := session.RequestPty("xterm-256color", int(r), int(c), modes); err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: "申请 PTY 失败：" + err.Error(),
		})
		return
	}

	stdin, err := session.StdinPipe()
	if err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: "获取 PTY 标准输入失败：" + err.Error(),
		})
		return
	}
	stdout, err := session.StdoutPipe()
	if err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: "获取 PTY 标准输出失败：" + err.Error(),
		})
		return
	}
	stderr, err := session.StderrPipe()
	if err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: "获取 PTY 标准错误失败：" + err.Error(),
		})
		return
	}

	if err := session.Shell(); err != nil {
		_ = sendMsg(protocol.TerminalWsServerMsg{
			Type:    "error",
			Message: "启动远程 Shell 失败：" + err.Error(),
		})
		return
	}

	if err := sendMsg(protocol.TerminalWsServerMsg{
		Type:       "connected",
		ServerID:   summary.ID,
		ServerName: summary.Name,
	}); err != nil {
		return
	}

	done := make(chan struct{})
	var doneOnce sync.Once
	signalDone := func() { doneOnce.Do(func() { close(done) }) }

	var (
		exitMu       sync.Mutex
		exitCode     *int32
		exitReason   = "closed"
		sendExitOnce sync.Once
		setReason    = func(reason string) {
			exitMu.Lock()
			if exitReason == "closed" {
				exitReason = reason
			}
			exitMu.Unlock()
		}
		sendExit = func() {
			sendExitOnce.Do(func() {
				exitMu.Lock()
				code := exitCode
				reason := exitReason
				exitMu.Unlock()
				_ = sendMsg(protocol.TerminalWsServerMsg{
					Type:   "exit",
					Code:   code,
					Reason: reason,
				})
			})
		}
	)

	// Pump stdout & stderr from SSH to WebSocket
	var pumpWG sync.WaitGroup
	pump := func(reader io.Reader) {
		defer pumpWG.Done()
		buf := make([]byte, 8192)
		for {
			n, rerr := reader.Read(buf)
			if n > 0 {
				text := strings.ToValidUTF8(string(buf[:n]), "\uFFFD")
				if werr := sendMsg(protocol.TerminalWsServerMsg{
					Type: "output",
					Data: text,
				}); werr != nil {
					setReason("client_disconnected")
					signalDone()
					return
				}
			}
			if rerr != nil {
				return
			}
		}
	}
	pumpWG.Add(2)
	go pump(stdout)
	go pump(stderr)

	// Wait for remote shell exit
	go func() {
		werr := session.Wait()
		pumpWG.Wait()
		if werr != nil {
			var exitErr *ssh.ExitError
			if errors.As(werr, &exitErr) {
				code := int32(exitErr.ExitStatus())
				exitMu.Lock()
				exitCode = &code
				exitMu.Unlock()
			}
		} else {
			zero := int32(0)
			exitMu.Lock()
			exitCode = &zero
			exitMu.Unlock()
		}
		setReason("remote_closed")
		sendExit()
		signalDone()
		_ = ws.Close()
	}()

	// Pump WebSocket client messages to SSH
	for {
		msgType, payload, rerr := ws.ReadMessage()
		if rerr != nil {
			setReason("client_disconnected")
			break
		}
		switch msgType {
		case websocket.TextMessage:
			var parsed protocol.TerminalWsClientMsg
			if err := json.Unmarshal(payload, &parsed); err == nil && parsed.Type != "" {
				switch parsed.Type {
				case "input":
					var dataBytes []byte
					if parsed.Encoding != nil && *parsed.Encoding == "base64" {
						dataBytes, _ = base64.StdEncoding.DecodeString(parsed.Data)
					} else {
						dataBytes = []byte(parsed.Data)
					}
					if len(dataBytes) > 0 {
						if _, werr := stdin.Write(dataBytes); werr != nil {
							setReason("write_failed")
							goto finished
						}
					}
				case "resize":
					nc := clampUint32(parsed.Cols, 20, 500)
					nr := clampUint32(parsed.Rows, 5, 200)
					_ = session.WindowChange(int(nr), int(nc))
				case "ping":
					_ = sendMsg(protocol.TerminalWsServerMsg{Type: "pong"})
				}
			} else if len(payload) > 0 {
				// 兼容直接发纯文本输入
				if _, werr := stdin.Write(payload); werr != nil {
					setReason("write_failed")
					goto finished
				}
			}
		case websocket.BinaryMessage:
			if len(payload) > 0 {
				if _, werr := stdin.Write(payload); werr != nil {
					setReason("write_failed")
					goto finished
				}
			}
		case websocket.CloseMessage:
			setReason("client_disconnected")
			goto finished
		}
	}

finished:
	signalDone()
	sendExit()
	_ = stdin.Close()
}

func clampUint32(v, lo, hi uint32) uint32 {
	if v < lo {
		return lo
	}
	if v > hi {
		return hi
	}
	return v
}

func parseBoolQuery(raw string) bool {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "1", "true", "yes", "on":
		return true
	default:
		return false
	}
}
