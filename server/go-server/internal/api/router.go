package api

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/go-chi/chi/v5"
	"github.com/gorilla/websocket"

	"shiguang-server/internal/agent"
	"shiguang-server/internal/android"
	"shiguang-server/internal/climgr"
	"shiguang-server/internal/config"
	"shiguang-server/internal/crypto"
	"shiguang-server/internal/dbmgr"
	"shiguang-server/internal/devicerelay"
	"shiguang-server/internal/feishu"
	"shiguang-server/internal/httpx"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/scheduler"
	"shiguang-server/internal/sshmgr"
	"shiguang-server/internal/store"
	"shiguang-server/internal/webassets"
	"shiguang-server/internal/workspaces"
)

type Server struct {
	Config      config.ServerConfig
	Store       *store.Store
	CLI         *climgr.Manager
	SSH         *sshmgr.Manager
	DB          *dbmgr.Manager
	Agent       *agent.Runtime
	DeviceRelay *devicerelay.Relay
	Android     *android.Manager
	WsBus       *protocol.EventBus
	StartedAt   time.Time

	onlineMu      sync.Mutex
	onlineDevices map[string]struct{}

	bgCancel context.CancelFunc
	router   http.Handler
}

var _ httpx.Authenticator = (*Server)(nil)

func BuildApp(cfg config.ServerConfig, startBackground bool) (*Server, error) {
	vault := crypto.NewVault(cfg.MasterKey)
	st, err := store.Open(cfg.DataDir, vault)
	if err != nil {
		return nil, err
	}
	_ = st.MaterializeSkills()

	cli := climgr.New(cfg.DataDir)
	_ = cli.MaterializeSecrets(st)

	wsBus := protocol.NewEventBus()
	ssh := sshmgr.New(st, wsBus)
	db := dbmgr.New(st, ssh, wsBus)
	rt := agent.New(st, cli, ssh, db, wsBus, cfg.MaxConcurrentTasks)

	// Hook finished background SSH tasks back into the originating chat session.
	ssh.SetTaskFinishedHook(func(sessionID string, task protocol.RemoteExecTask, tail string) {
		shortCmd := truncateRunes(task.Command, 80)
		statusCN := task.Status
		switch task.Status {
		case "succeeded":
			statusCN = "执行成功"
		case "timeout":
			statusCN = "执行超时"
		case "failed":
			statusCN = "执行失败"
		}
		var exitAny any
		if task.ExitCode != nil {
			exitAny = *task.ExitCode
		}
		var notice strings.Builder
		fmt.Fprintf(&notice, "远程服务器「%s」后台命令%s（task_id=%s，命令：`%s`，exit=%v）",
			task.ServerName, statusCN, task.ID, shortCmd, exitAny)
		if task.Error != nil && *task.Error != "" {
			fmt.Fprintf(&notice, "\n错误：%s", *task.Error)
		}
		if strings.TrimSpace(tail) != "" {
			fmt.Fprintf(&notice, "\n输出尾部：\n```\n%s\n```", strings.TrimSpace(tail))
		}
		rt.PostBgEvent(sessionID, notice.String())
	})

	relay, err := devicerelay.Open(cfg.DataDir)
	if err != nil {
		_ = st.Close()
		return nil, err
	}
	andMgr := android.New(cfg.DataDir)

	bgCtx, bgCancel := context.WithCancel(context.Background())
	if startBackground {
		feishu.SpawnListener(bgCtx, rt)
		scheduler.Spawn(bgCtx, rt)
	}

	s := &Server{
		Config:        cfg,
		Store:         st,
		CLI:           cli,
		SSH:           ssh,
		DB:            db,
		Agent:         rt,
		DeviceRelay:   relay,
		Android:       andMgr,
		WsBus:         wsBus,
		StartedAt:     time.Now(),
		onlineDevices: make(map[string]struct{}),
		bgCancel:      bgCancel,
	}
	s.router = s.buildRouter()
	return s, nil
}

func (s *Server) Handler() http.Handler { return s.router }

func (s *Server) Close() {
	if s.bgCancel != nil {
		s.bgCancel()
	}
	if s.DeviceRelay != nil {
		_ = s.DeviceRelay.Close()
	}
	if s.Store != nil {
		_ = s.Store.Close()
	}
}

// ---- httpx.Authenticator ----

func (s *Server) BootstrapToken() string { return s.Config.BootstrapToken }
func (s *Server) PublicURL() string      { return s.Config.PublicURL }

func (s *Server) Authenticate(r *http.Request, queryToken string) (string, bool) {
	tok := httpx.ExtractBearerToken(r)
	if tok == "" {
		tok = strings.TrimSpace(queryToken)
	}
	if tok == "" {
		return "", false
	}
	if tok == s.Config.BootstrapToken {
		return "web-admin", true
	}
	if createdBy, _, ok, err := s.Store.VerifyWebLinkToken(tok); err == nil && ok {
		return "web:" + createdBy, true
	}
	if devID, ok, err := s.Store.VerifyDeviceToken(tok); err == nil && ok {
		return devID, true
	}
	return "", false
}

func (s *Server) requireAuth(w http.ResponseWriter, r *http.Request, queryToken string) (string, bool) {
	tok := httpx.ExtractBearerToken(r)
	if tok == "" {
		tok = strings.TrimSpace(queryToken)
	}
	if tok == "" {
		httpx.WriteError(w, http.StatusUnauthorized, "缺少访问凭证")
		return "", false
	}
	id, ok := s.Authenticate(r, queryToken)
	if !ok {
		httpx.WriteError(w, http.StatusUnauthorized, "访问凭证无效、已吊销或已过期")
		return "", false
	}
	return id, true
}

func corsMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Access-Control-Allow-Origin", "*")
		w.Header().Set("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS, HEAD")
		w.Header().Set("Access-Control-Allow-Headers", "*")
		if r.Method == http.MethodOptions {
			w.WriteHeader(http.StatusNoContent)
			return
		}
		next.ServeHTTP(w, r)
	})
}

func (s *Server) buildRouter() http.Handler {
	root := chi.NewRouter()
	root.Use(corsMiddleware)

	root.Route("/api/v1", func(r chi.Router) {
		r.Get("/health", s.handleHealth)
		r.Post("/auth/register", s.handleRegisterDevice)
		r.Post("/auth/web-login", s.handleWebLogin)
		r.Post("/auth/web-link-token", s.handleCreateWebLinkToken)
		r.Post("/auth/device-invite", s.handleCreateDeviceInvite)
		r.Get("/devices", s.handleListDevices)
		r.Delete("/devices/{id}", s.handleRevokeDevice)

		// Sync
		r.Get("/sync/summary", s.handleSyncSummary)
		r.Post("/sync/push", s.handleSyncPush)
		r.Get("/sync/pull", s.handleSyncPull)
		r.Post("/sync/blobs/check", s.handleBlobCheck)
		r.Put("/sync/blobs/{sha256}", s.handleBlobPut)
		r.Get("/sync/blobs/{sha256}", s.handleBlobGet)

		// Delegated tasks
		r.Get("/tasks", s.handleListTasks)
		r.Post("/tasks", s.handleCreateTask)
		r.Get("/tasks/{id}", s.handleGetTask)
		r.Post("/tasks/{id}/reply", s.handleReplyTask)
		r.Post("/tasks/{id}/cancel", s.handleCancelTask)

		// Server direct chat
		r.Get("/chat/sessions", s.handleListChatSessions)
		r.Post("/chat/sessions", s.handleCreateChatSession)
		r.Delete("/chat/sessions/{id}", s.handleDeleteChatSession)
		r.Get("/chat/sessions/{id}/messages", s.handleLoadChatMessages)
		r.Post("/chat/sessions/{id}/send", s.handleSendChatMessage)
		r.Post("/chat/sessions/{id}/submit", s.handleSubmitChatMessage)
		r.Get("/chat/sessions/{id}/state", s.handleGetChatSessionState)
		r.Get("/chat/sessions/{id}/events", s.handleStreamChatSessionEvents)
		r.Post("/chat/sessions/{id}/stop", s.handleStopChatSession)
		r.Post("/chat/sessions/{id}/detach", s.handleDetachChatSession)
		r.Get("/chat/bg-tasks", s.handleListChatBgTasks)
		r.Get("/chat/bg-tasks/{id}", s.handleGetChatBgTaskDetail)
		r.Post("/chat/bg-tasks/{id}/cancel", s.handleCancelChatBgTask)

		// CLI tools
		r.Get("/cli/tools", s.handleListCliTools)
		r.Post("/cli/tools/{id}/install", s.handleInstallCliTool)
		r.Post("/cli/tools/{id}/probe", s.handleProbeCliTool)
		r.Post("/cli/tools/{id}/exec", s.handleExecCliTool)
		r.Get("/cli/tools/{id}/accounts", s.handleListCliAccounts)
		r.Post("/cli/tools/{id}/accounts", s.handleUpsertCliAccount)
		r.Delete("/cli/tools/{id}/accounts/{account_id}", s.handleDeleteCliAccount)
		r.Post("/cli/tools/{id}/accounts/{account_id}/default", s.handleSetDefaultCliAccount)
		r.Post("/cli/tools/{id}/accounts/{account_id}/probe", s.handleProbeCliAccount)
		r.Post("/cli/tools/{id}/login/start", s.handleStartCliLogin)
		r.Get("/cli/login/{session_id}", s.handleGetCliLogin)
		r.Post("/cli/login/{session_id}/input", s.handleInputCliLogin)
		r.Post("/cli/login/{session_id}/stop", s.handleStopCliLogin)
		r.Post("/cli/status/report", s.handleReportCliStatus)

		// Schedules
		r.Get("/schedules", s.handleListSchedules)
		r.Post("/schedules/{id}/run", s.handleRunScheduleNow)
		r.Get("/schedules/runs", s.handleListJobRuns)
		r.Post("/schedules/runs", s.handleReportJobRun)

		// Workspaces
		r.Get("/workspaces", s.handleListWorkspaces)

		// WebSocket
		r.Get("/ws", s.handleWS)

		// Sub-module routes
		s.SSH.RegisterRoutes(r, s)
		s.DB.RegisterRoutes(r, s)
		s.DeviceRelay.RegisterRoutes(r, s)
		s.Android.RegisterRoutes(r, s)
	})

	root.NotFound(webassets.ServeHTTP)
	return root
}

// ---- Health & Auth ----

func (s *Server) handleHealth(w http.ResponseWriter, r *http.Request) {
	s.onlineMu.Lock()
	connected := len(s.onlineDevices)
	s.onlineMu.Unlock()
	httpx.WriteJSON(w, http.StatusOK, protocol.HealthResponse{
		Status:           "ok",
		ServerID:         s.Store.ServerID(),
		Version:          config.ServerVersion,
		UptimeSecs:       uint64(time.Since(s.StartedAt).Seconds()),
		MemoryRSSKB:      config.CurrentRSSKB(),
		ActiveTasks:      s.Agent.ActiveTaskCount(),
		ConnectedDevices: connected,
	})
}

func (s *Server) handleRegisterDevice(w http.ResponseWriter, r *http.Request) {
	var req protocol.RegisterDeviceRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "请求参数无效: "+err.Error())
		return
	}
	if strings.TrimSpace(req.DeviceID) == "" {
		httpx.WriteError(w, http.StatusBadRequest, "device_id 不能为空")
		return
	}
	if req.InviteToken != nil && strings.TrimSpace(*req.InviteToken) != "" {
		invite := strings.TrimSpace(*req.InviteToken)
		if strings.HasPrefix(invite, "sgweb_") {
			httpx.WriteError(w, http.StatusForbidden, "Web 免密链接仅限浏览器访问，不能用于导入新设备，请在原电脑生成「一次性设备导入链接」")
			return
		}
		resp, err := s.Store.RegisterDeviceWithInvite(&req, invite)
		if err != nil {
			httpx.WriteError(w, http.StatusInternalServerError, err.Error())
			return
		}
		if resp == nil {
			httpx.WriteError(w, http.StatusUnauthorized, "设备导入链接无效、已过期或已被使用，请在原电脑重新生成")
			return
		}
		httpx.WriteJSON(w, http.StatusOK, resp)
		return
	}
	if strings.TrimSpace(req.BootstrapToken) != s.Config.BootstrapToken {
		httpx.WriteError(w, http.StatusUnauthorized, "Bootstrap Token 不正确")
		return
	}
	resp, err := s.Store.RegisterDevice(&req)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func (s *Server) handleWebLogin(w http.ResponseWriter, r *http.Request) {
	var req protocol.WebLoginRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "请求参数无效")
		return
	}
	tok := strings.TrimSpace(req.Token)
	if _, exp, ok, err := s.Store.VerifyWebLinkToken(tok); err == nil && ok {
		httpx.WriteJSON(w, http.StatusOK, protocol.WebLoginResponse{
			SessionToken:  tok,
			ServerID:      s.Store.ServerID(),
			ServerVersion: config.ServerVersion,
			ExpiresAt:     &exp,
		})
		return
	}
	valid := tok == s.Config.BootstrapToken
	if !valid {
		_, ok, _ := s.Store.VerifyDeviceToken(tok)
		valid = ok
	}
	if !valid {
		httpx.WriteError(w, http.StatusUnauthorized, "访问凭证无效或已过期（免密链接默认 24 小时有效，请重新生成）")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, protocol.WebLoginResponse{
		SessionToken:  tok,
		ServerID:      s.Store.ServerID(),
		ServerVersion: config.ServerVersion,
		ExpiresAt:     nil,
	})
}

func (s *Server) handleCreateWebLinkToken(w http.ResponseWriter, r *http.Request) {
	creator, ok := s.requireAuth(w, r, "")
	if !ok {
		return
	}
	req := protocol.CreateWebLinkTokenRequest{TTLHours: 24}
	_ = httpx.DecodeJSON(r, &req)
	if req.TTLHours == 0 {
		req.TTLHours = 24
	}
	resp, err := s.Store.CreateWebLinkToken(creator, req.TTLHours)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func (s *Server) handleCreateDeviceInvite(w http.ResponseWriter, r *http.Request) {
	creator, ok := s.requireAuth(w, r, "")
	if !ok {
		return
	}
	if strings.HasPrefix(creator, "web:") {
		httpx.WriteError(w, http.StatusForbidden, "Web 免密会话不能签发新设备导入链接，请在已绑定的桌面端拾光中生成")
		return
	}
	req := protocol.CreateDeviceInviteRequest{TTLMinutes: 60}
	_ = httpx.DecodeJSON(r, &req)
	if req.TTLMinutes == 0 {
		req.TTLMinutes = 60
	}
	resp, err := s.Store.CreateDeviceInvite(creator, req.TTLMinutes)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func (s *Server) handleListDevices(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	s.onlineMu.Lock()
	online := make(map[string]struct{}, len(s.onlineDevices))
	for k := range s.onlineDevices {
		online[k] = struct{}{}
	}
	s.onlineMu.Unlock()
	list, err := s.Store.ListDevices(online)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, list)
}

func (s *Server) handleRevokeDevice(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	ok, err := s.Store.RevokeDevice(chi.URLParam(r, "id"))
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"revoked": ok})
}

// ---- Sync ----

func (s *Server) handleSyncSummary(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	sum, err := s.Store.SyncSummary()
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, sum)
}

func (s *Server) handleSyncPush(w http.ResponseWriter, r *http.Request) {
	devID, ok := s.requireAuth(w, r, "")
	if !ok {
		return
	}
	var req protocol.SyncPushRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "同步请求无效: "+err.Error())
		return
	}
	if strings.TrimSpace(req.DeviceID) == "" {
		req.DeviceID = devID
	}
	resp, dirty, err := s.Store.PushMutations(&req)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if slices.Contains(dirty, protocol.SyncSkills) {
		_ = s.Store.MaterializeSkills()
	}
	if slices.Contains(dirty, protocol.SyncCliSecrets) || slices.Contains(dirty, protocol.SyncCliTools) {
		_ = s.CLI.MaterializeSecrets(s.Store)
	}
	if len(dirty) > 0 {
		s.WsBus.Publish(protocol.NewWsSyncDirty(resp.LatestRev, dirty, req.DeviceID))
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func (s *Server) handleSyncPull(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	q := r.URL.Query()
	sinceRev, _ := strconv.ParseInt(q.Get("since_rev"), 10, 64)
	limit := 200
	if raw := q.Get("limit"); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil && n > 0 {
			limit = n
		}
	}
	var nsFilter *protocol.SyncNamespace
	if rawNS := q.Get("namespace"); rawNS != "" {
		if ns, ok := protocol.ParseSyncNamespace(rawNS); ok {
			nsFilter = &ns
		}
	}
	resp, err := s.Store.PullSince(sinceRev, limit, nsFilter)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func (s *Server) handleBlobCheck(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.BlobCheckRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, protocol.BlobCheckResponse{
		Missing: s.Store.CheckMissingBlobs(req.Hashes),
	})
}

func (s *Server) handleBlobPut(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	sha := chi.URLParam(r, "sha256")
	body, err := io.ReadAll(io.LimitReader(r.Body, 64*1024*1024))
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := s.Store.PutBlob(sha, body); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{"ok": true, "sha256": sha})
}

func (s *Server) handleBlobGet(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	data, found, err := s.Store.GetBlob(chi.URLParam(r, "sha256"))
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if !found {
		w.WriteHeader(http.StatusNotFound)
		return
	}
	w.Header().Set("Content-Type", "application/octet-stream")
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(data)
}

// ---- Delegated Tasks ----

func (s *Server) handleListTasks(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	list, err := s.Store.ListTasks(50)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, list)
}

func (s *Server) handleCreateTask(w http.ResponseWriter, r *http.Request) {
	devID, ok := s.requireAuth(w, r, "")
	if !ok {
		return
	}
	var req protocol.CreateServerTaskRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	origin := devID
	if req.ContextSnapshot != nil && strings.TrimSpace(req.ContextSnapshot.OriginDeviceID) != "" {
		origin = req.ContextSnapshot.OriginDeviceID
	}
	task, err := s.Store.CreateTask(&req, origin)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	s.Agent.SpawnDelegatedTask(task.ID)
	httpx.WriteJSON(w, http.StatusCreated, task)
}

func (s *Server) handleGetTask(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	detail, err := s.Store.GetTaskDetail(chi.URLParam(r, "id"))
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if detail == nil {
		httpx.WriteError(w, http.StatusNotFound, "任务不存在")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, detail)
}

func (s *Server) handleReplyTask(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.ReplyServerTaskRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := s.Agent.ResumeDelegatedTask(chi.URLParam(r, "id"), &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleCancelTask(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{
		"cancelled": s.Agent.CancelTask(chi.URLParam(r, "id")),
	})
}

// ---- Server Direct Chat ----

func (s *Server) handleListChatSessions(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	list, err := s.Store.ListChatSessions()
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, list)
}

func (s *Server) handleCreateChatSession(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.CreateServerChatRequest
	_ = httpx.DecodeJSON(r, &req)
	sess, err := s.Store.CreateChatSession(req.Title)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusCreated, sess)
}

func (s *Server) handleDeleteChatSession(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	if err := s.Store.DeleteChatSession(chi.URLParam(r, "id")); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleLoadChatMessages(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	list, err := s.Store.LoadChatMessages(chi.URLParam(r, "id"), 100)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, list)
}

func (s *Server) handleSendChatMessage(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.SendServerChatRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	flusher, ok := w.(http.Flusher)
	if !ok {
		httpx.WriteError(w, http.StatusInternalServerError, "streaming unsupported")
		return
	}
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.WriteHeader(http.StatusOK)
	flusher.Flush()

	id := chi.URLParam(r, "id")
	modelOV := ""
	if req.ModelOverride != nil {
		modelOV = *req.ModelOverride
	}
	writeSSE := func(ev map[string]any) {
		b, err := json.Marshal(ev)
		if err != nil {
			return
		}
		_, _ = fmt.Fprintf(w, "data: %s\n\n", b)
		flusher.Flush()
	}
	if _, err := s.Agent.RunDirectChat(r.Context(), id, req.Content, modelOV, writeSSE); err != nil {
		log.Printf("[api] send_chat_message 失败(%s): %v", id, err)
		writeSSE(map[string]any{"type": "error", "message": err.Error()})
	}
}

func (s *Server) handleSubmitChatMessage(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.SendServerChatRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	content := strings.TrimSpace(req.Content)
	if content == "" {
		httpx.WriteError(w, http.StatusBadRequest, "消息内容不能为空")
		return
	}
	modelOV := ""
	if req.ModelOverride != nil {
		modelOV = *req.ModelOverride
	}
	val, err := s.Agent.SubmitDirectChat(chi.URLParam(r, "id"), content, modelOV)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, val)
}

func (s *Server) handleGetChatSessionState(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, s.Agent.ChatQueue.Snapshot(chi.URLParam(r, "id"), s.SSH))
}

func (s *Server) handleStreamChatSessionEvents(w http.ResponseWriter, r *http.Request) {
	q := r.URL.Query()
	if _, ok := s.requireAuth(w, r, q.Get("token")); !ok {
		return
	}
	flusher, ok := w.(http.Flusher)
	if !ok {
		httpx.WriteError(w, http.StatusInternalServerError, "streaming unsupported")
		return
	}
	afterSeq, _ := strconv.ParseUint(q.Get("after_seq"), 10, 64)
	id := chi.URLParam(r, "id")
	backlog, ch, unsub := s.Agent.ChatQueue.Subscribe(id, afterSeq)
	defer unsub()

	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.WriteHeader(http.StatusOK)
	flusher.Flush()

	lastSent := afterSeq
	sendEnv := func(env any, seq uint64) {
		if seq <= lastSent {
			return
		}
		lastSent = seq
		if b, err := json.Marshal(env); err == nil {
			_, _ = fmt.Fprintf(w, "id: %d\ndata: %s\n\n", seq, b)
			flusher.Flush()
		}
	}
	for _, env := range backlog {
		sendEnv(env, env.Seq)
	}
	keepalive := time.NewTicker(15 * time.Second)
	defer keepalive.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case <-keepalive.C:
			_, _ = fmt.Fprint(w, ": keep-alive\n\n")
			flusher.Flush()
		case env, ok := <-ch:
			if !ok {
				return
			}
			sendEnv(env, env.Seq)
		}
	}
}

func (s *Server) handleStopChatSession(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{
		"stopped": s.Agent.ChatQueue.StopSession(chi.URLParam(r, "id")),
	})
}

func (s *Server) handleDetachChatSession(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{
		"detached": s.Agent.ChatQueue.RequestDetach(chi.URLParam(r, "id")),
	})
}

func (s *Server) handleListChatBgTasks(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, s.Agent.ChatQueue.ListBgTasks(s.SSH, r.URL.Query().Get("session_id")))
}

func (s *Server) handleGetChatBgTaskDetail(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	detail := s.Agent.ChatQueue.GetBgTaskDetail(chi.URLParam(r, "id"), s.SSH)
	if detail == nil {
		httpx.WriteError(w, http.StatusNotFound, "后台任务不存在或已过期")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, detail)
}

func (s *Server) handleCancelChatBgTask(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{
		"cancelled": s.Agent.ChatQueue.CancelBgTask(chi.URLParam(r, "id"), s.SSH),
	})
}

// ---- CLI Tools ----

func (s *Server) handleListCliTools(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	specs := s.CLI.LoadSpecs(s.Store)
	accounts := s.CLI.ListAllAccountsHydrated(r.Context(), s.Store)
	statuses, _ := s.Store.ListCliStatus()
	if statuses == nil {
		statuses = []protocol.CliRuntimeStatus{}
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"specs":    specs,
		"statuses": statuses,
		"accounts": accounts,
	})
}

func (s *Server) handleInstallCliTool(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	res, err := s.CLI.InstallTool(r.Context(), s.Store, chi.URLParam(r, "id"))
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	s.WsBus.Publish(protocol.NewWsCliStatusUpdated(res.Status))
	httpx.WriteJSON(w, http.StatusOK, res)
}

func (s *Server) handleProbeCliTool(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	id := chi.URLParam(r, "id")
	var found *protocol.CliToolSpec
	for _, sp := range s.CLI.LoadSpecs(s.Store) {
		if sp.ID == id {
			c := sp
			found = &c
			break
		}
	}
	if found == nil {
		httpx.WriteError(w, http.StatusNotFound, "CLI 配方不存在")
		return
	}
	status := s.CLI.ProbeTool(r.Context(), s.Store, *found)
	s.WsBus.Publish(protocol.NewWsCliStatusUpdated(status))
	httpx.WriteJSON(w, http.StatusOK, status)
}

func (s *Server) handleReportCliStatus(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var st protocol.CliRuntimeStatus
	if err := httpx.DecodeJSON(r, &st); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := s.Store.SaveCliStatus(&st); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleExecCliTool(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.CliExecRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	res, err := s.CLI.ExecTool(r.Context(), s.Store, chi.URLParam(r, "id"), req)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, res)
}

func (s *Server) handleListCliAccounts(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	id := chi.URLParam(r, "id")
	list, err := s.CLI.ListAccounts(s.Store, &id)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, list)
}

func (s *Server) handleUpsertCliAccount(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.CliAccountUpsertRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	acc, err := s.CLI.UpsertAccount(s.Store, chi.URLParam(r, "id"), req)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, acc)
}

func (s *Server) handleSetDefaultCliAccount(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	ok, err := s.CLI.SetDefaultAccount(s.Store, chi.URLParam(r, "id"), chi.URLParam(r, "account_id"))
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if !ok {
		httpx.WriteError(w, http.StatusNotFound, "账户不存在")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (s *Server) handleDeleteCliAccount(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	id := chi.URLParam(r, "id")
	accID := chi.URLParam(r, "account_id")
	ok, err := s.CLI.DeleteAccount(s.Store, id, accID)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if !ok {
		httpx.WriteError(w, http.StatusNotFound, "账户不存在或不可删除")
		return
	}
	for _, sp := range s.CLI.LoadSpecs(s.Store) {
		if sp.ID == id {
			st := s.CLI.ProbeTool(r.Context(), s.Store, sp)
			s.WsBus.Publish(protocol.NewWsCliStatusUpdated(st))
			break
		}
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"deleted": true})
}

func (s *Server) handleProbeCliAccount(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	id := chi.URLParam(r, "id")
	accID := chi.URLParam(r, "account_id")
	var found *protocol.CliToolSpec
	for _, sp := range s.CLI.LoadSpecs(s.Store) {
		if sp.ID == id {
			c := sp
			found = &c
			break
		}
	}
	if found == nil {
		httpx.WriteError(w, http.StatusNotFound, "CLI 配方不存在")
		return
	}
	acc, err := s.CLI.ProbeAccount(r.Context(), s.Store, *found, accID)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	st := s.CLI.ProbeTool(r.Context(), s.Store, *found)
	s.WsBus.Publish(protocol.NewWsCliStatusUpdated(st))
	httpx.WriteJSON(w, http.StatusOK, acc)
}

func (s *Server) handleStartCliLogin(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.CliLoginSessionStartRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	snap, err := s.CLI.StartLoginSession(r.Context(), s.Store, chi.URLParam(r, "id"), req.AccountID, req.Command)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, snap)
}

func (s *Server) handleGetCliLogin(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	snap, err := s.CLI.ReadLoginSession(chi.URLParam(r, "session_id"))
	if err != nil {
		httpx.WriteError(w, http.StatusNotFound, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, snap)
}

func (s *Server) handleInputCliLogin(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var req protocol.CliLoginSessionInputRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	snap, err := s.CLI.SendLoginInput(r.Context(), chi.URLParam(r, "session_id"), req)
	if err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, snap)
}

func (s *Server) handleStopCliLogin(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{
		"stopped": s.CLI.StopLoginSession(chi.URLParam(r, "session_id")),
	})
}

// ---- Schedules ----

func (s *Server) handleListSchedules(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	rows, _ := s.Store.ListNamespaceActive(protocol.SyncScheduledJobs)
	jobs := make([]protocol.ScheduledJob, 0, len(rows))
	for _, row := range rows {
		var j protocol.ScheduledJob
		if json.Unmarshal(row.Payload, &j) == nil {
			jobs = append(jobs, j)
		}
	}
	httpx.WriteJSON(w, http.StatusOK, jobs)
}

func (s *Server) handleRunScheduleNow(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	raw, found, err := s.Store.GetSyncItem(protocol.SyncScheduledJobs, chi.URLParam(r, "id"))
	if err != nil || !found {
		httpx.WriteError(w, http.StatusNotFound, "定时任务不存在")
		return
	}
	var job protocol.ScheduledJob
	if err := json.Unmarshal(raw, &job); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, "任务格式异常")
		return
	}
	if job.ExecutionTarget != protocol.TargetServer {
		httpx.WriteError(w, http.StatusBadRequest, "该定时任务归属指定本机设备，无法在服务端直接触发")
		return
	}
	runID := scheduler.TriggerNow(context.Background(), s.Agent, job)
	httpx.WriteJSON(w, http.StatusOK, map[string]string{"run_id": runID})
}

func (s *Server) handleListJobRuns(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	q := r.URL.Query()
	var jobID *string
	if jid := q.Get("job_id"); jid != "" {
		jobID = &jid
	}
	limit := 50
	if raw := q.Get("limit"); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil && n > 0 {
			limit = n
		}
	}
	runs, err := s.Store.ListJobRuns(jobID, limit)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	httpx.WriteJSON(w, http.StatusOK, runs)
}

func (s *Server) handleReportJobRun(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	var run protocol.JobRunRecord
	if err := httpx.DecodeJSON(r, &run); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := s.Store.RecordJobRun(&run); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	s.WsBus.Publish(protocol.NewWsJobRunReported(run))
	httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

// ---- Workspaces ----

func (s *Server) handleListWorkspaces(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.requireAuth(w, r, ""); !ok {
		return
	}
	srvs, _ := s.SSH.ListServers()
	dbs, _ := s.DB.ListDatabases()
	httpx.WriteJSON(w, http.StatusOK, workspaces.BuildOverviews(s.Store, srvs, dbs))
}

// ---- Global Event WebSocket ----

var wsUpgrader = websocket.Upgrader{
	CheckOrigin: func(r *http.Request) bool { return true },
}

func (s *Server) handleWS(w http.ResponseWriter, r *http.Request) {
	devID, ok := s.requireAuth(w, r, r.URL.Query().Get("token"))
	if !ok {
		return
	}
	conn, err := wsUpgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	defer conn.Close()

	s.onlineMu.Lock()
	s.onlineDevices[devID] = struct{}{}
	s.onlineMu.Unlock()
	defer func() {
		s.onlineMu.Lock()
		delete(s.onlineDevices, devID)
		s.onlineMu.Unlock()
	}()

	var writeMu sync.Mutex
	writeEvent := func(ev protocol.WsServerEvent) error {
		b, err := json.Marshal(ev)
		if err != nil {
			return err
		}
		writeMu.Lock()
		defer writeMu.Unlock()
		_ = conn.SetWriteDeadline(time.Now().Add(10 * time.Second))
		return conn.WriteMessage(websocket.TextMessage, b)
	}

	latestRev, _ := s.Store.LatestRev()
	if err := writeEvent(protocol.NewWsHello(s.Store.ServerID(), latestRev)); err != nil {
		return
	}

	subCh, unsub := s.WsBus.Subscribe()
	defer unsub()

	done := make(chan struct{})
	go func() {
		defer close(done)
		for ev := range subCh {
			if err := writeEvent(ev); err != nil {
				return
			}
		}
	}()

	for {
		mt, data, err := conn.ReadMessage()
		if err != nil {
			break
		}
		if mt == websocket.TextMessage {
			var cev protocol.WsClientEvent
			if json.Unmarshal(data, &cev) == nil && cev.Type == "ping" {
				_ = writeEvent(protocol.NewWsPong())
			}
		}
	}
	unsub()
	<-done
}

func truncateRunes(s string, maxChars int) string {
	if utf8.RuneCountInString(s) <= maxChars {
		return s
	}
	var b strings.Builder
	n := 0
	for _, r := range s {
		if n >= maxChars {
			break
		}
		b.WriteRune(r)
		n++
	}
	return b.String()
}
