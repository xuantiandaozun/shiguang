package sshmgr

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/pkg/sftp"
	"golang.org/x/crypto/ssh"

	"shiguang-server/internal/chatqueue"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

const (
	maxConcurrentSSHTasks   = 8
	maxTaskLogBytes         = 16 * 1024 * 1024 // 16 MiB
	maxSftpListEntries      = 2000
	maxSftpPreviewBytes     = 256 * 1024 // 256 KiB hard cap
	defaultSftpPreviewBytes = 128 * 1024
	handshakeTimeout        = 15 * time.Second
	keepHistoryTasks        = 100
)

var _ chatqueue.RemoteTaskProvider = (*Manager)(nil)

// StoredServerMeta mirrors Rust's StoredServerMeta persisted inside ServerSyncBundle.Server.
type StoredServerMeta struct {
	ID                  string   `json:"id"`
	Name                string   `json:"name"`
	Host                string   `json:"host"`
	Port                uint16   `json:"port"`
	Username            string   `json:"username"`
	Group               string   `json:"group"`
	Tags                []string `json:"tags"`
	Note                string   `json:"note"`
	Auth                string   `json:"auth"`
	PrivateKey          string   `json:"private_key"`
	Fingerprint         *string  `json:"fingerprint"`
	AllowHostKeyChanges bool     `json:"allow_host_key_changes"`
	LastUsedAt          *int64   `json:"last_used_at,omitempty"`
}

func (m *StoredServerMeta) toSummary(hasSecret, hasPrivateKey bool) protocol.RemoteServerSummary {
	port := m.Port
	if port == 0 {
		port = 22
	}
	auth := m.Auth
	if auth == "" {
		auth = "password"
	}
	tags := m.Tags
	if tags == nil {
		tags = []string{}
	}
	return protocol.RemoteServerSummary{
		ID:                  m.ID,
		Name:                m.Name,
		Host:                m.Host,
		Port:                port,
		Username:            m.Username,
		Group:               m.Group,
		Tags:                tags,
		Note:                m.Note,
		Auth:                auth,
		PrivateKey:          m.PrivateKey,
		Fingerprint:         cloneStrPtr(m.Fingerprint),
		AllowHostKeyChanges: m.AllowHostKeyChanges,
		LastUsedAt:          cloneInt64Ptr(m.LastUsedAt),
		HasSecret:           hasSecret,
		HasPrivateKey:       hasPrivateKey,
	}
}

// LoadedServer holds a server's metadata and decrypted credentials from sync_items.
type LoadedServer struct {
	Meta              StoredServerMeta
	Secret            *string
	PrivateKeyContent *string
}

type taskRecord struct {
	info          protocol.RemoteExecTask
	logPath       string
	cancel        context.CancelFunc
	doneCh        chan struct{}
	notifySession string
}

// Manager manages remote SSH servers, async command execution, SFTP operations, and PTY sessions.
type Manager struct {
	store    *store.Store
	wsBus    *protocol.EventBus
	tasksDir string
	slots    chan struct{}

	mu        sync.Mutex
	tasks     map[string]*taskRecord
	taskOrder []string

	hookMu         sync.RWMutex
	onTaskFinished func(sessionID string, task protocol.RemoteExecTask, tail string)
}

func New(st *store.Store, wsBus *protocol.EventBus) *Manager {
	tasksDir := filepath.Join(st.DataDir(), "remote-tasks")
	_ = os.MkdirAll(tasksDir, 0o755)
	return &Manager{
		store:    st,
		wsBus:    wsBus,
		tasksDir: tasksDir,
		slots:    make(chan struct{}, maxConcurrentSSHTasks),
		tasks:    make(map[string]*taskRecord),
	}
}

func (m *Manager) SetTaskFinishedHook(fn func(sessionID string, task protocol.RemoteExecTask, tail string)) {
	m.hookMu.Lock()
	defer m.hookMu.Unlock()
	m.onTaskFinished = fn
}

// FormatHostKeyFingerprint returns OpenSSH/Rust-compatible "SHA256:<base64-no-pad>".
func FormatHostKeyFingerprint(pub ssh.PublicKey) string {
	if pub == nil {
		return ""
	}
	if cert, ok := pub.(*ssh.Certificate); ok && cert.Key != nil {
		pub = cert.Key
	}
	sum := sha256.Sum256(pub.Marshal())
	return "SHA256:" + base64.RawStdEncoding.EncodeToString(sum[:])
}

// ---- 服务器配置 CRUD（复用 SyncNamespace::Servers） ----

func parseServerBundle(id string, raw json.RawMessage) (*LoadedServer, bool) {
	var bundle protocol.ServerSyncBundle
	if err := json.Unmarshal(raw, &bundle); err != nil {
		return nil, false
	}
	var meta StoredServerMeta
	if err := json.Unmarshal(bundle.Server, &meta); err != nil {
		return nil, false
	}
	if meta.ID == "" {
		meta.ID = id
	}
	if meta.Port == 0 {
		meta.Port = 22
	}
	if meta.Auth == "" {
		meta.Auth = "password"
	}
	if meta.Tags == nil {
		meta.Tags = []string{}
	}
	var secret *string
	if bundle.Secret != nil && *bundle.Secret != "" {
		s := *bundle.Secret
		secret = &s
	}
	var pk *string
	if bundle.PrivateKeyContent != nil && strings.TrimSpace(*bundle.PrivateKeyContent) != "" {
		s := *bundle.PrivateKeyContent
		pk = &s
	}
	return &LoadedServer{
		Meta:              meta,
		Secret:            secret,
		PrivateKeyContent: pk,
	}, true
}

func (m *Manager) LoadServer(serverID string) (*LoadedServer, error) {
	rows, err := m.store.ListNamespaceActive(protocol.SyncServers)
	if err != nil {
		return nil, err
	}
	for _, row := range rows {
		if row.EntityID == serverID {
			if loaded, ok := parseServerBundle(row.EntityID, row.Payload); ok {
				return loaded, nil
			}
		}
	}
	return nil, fmt.Errorf("未找到服务器（id=%s）", serverID)
}

func (m *Manager) ListServers() ([]protocol.RemoteServerSummary, error) {
	rows, err := m.store.ListNamespaceActive(protocol.SyncServers)
	if err != nil {
		return nil, err
	}
	list := make([]protocol.RemoteServerSummary, 0, len(rows))
	for _, row := range rows {
		loaded, ok := parseServerBundle(row.EntityID, row.Payload)
		if !ok {
			continue
		}
		list = append(list, loaded.Meta.toSummary(loaded.Secret != nil, loaded.PrivateKeyContent != nil))
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].Group != list[j].Group {
			return list[i].Group < list[j].Group
		}
		return list[i].Name < list[j].Name
	})
	return list, nil
}

func (m *Manager) GetServer(id string) (*protocol.RemoteServerSummary, error) {
	loaded, err := m.LoadServer(id)
	if err != nil {
		return nil, nil
	}
	sum := loaded.Meta.toSummary(loaded.Secret != nil, loaded.PrivateKeyContent != nil)
	return &sum, nil
}

func (m *Manager) saveBundle(loaded *LoadedServer) error {
	metaBytes, err := json.Marshal(loaded.Meta)
	if err != nil {
		return err
	}
	bundle := protocol.ServerSyncBundle{
		Server:            metaBytes,
		Secret:            loaded.Secret,
		PrivateKeyContent: loaded.PrivateKeyContent,
	}
	payloadBytes, err := json.Marshal(bundle)
	if err != nil {
		return err
	}
	req := &protocol.SyncPushRequest{
		DeviceID:       "server",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncServers,
				EntityID:  loaded.Meta.ID,
				Op:        protocol.SyncOpUpsert,
				Payload:   payloadBytes,
				UpdatedAt: store.NowISO(),
			},
		},
	}
	resp, dirty, err := m.store.PushMutations(req)
	if err != nil {
		return err
	}
	if m.wsBus != nil {
		m.wsBus.Publish(protocol.NewWsSyncDirty(resp.LatestRev, dirty, "server"))
	}
	return nil
}

func (m *Manager) CreateServer(req protocol.UpsertServerRequest) (protocol.RemoteServerSummary, error) {
	host := strings.TrimSpace(req.Host)
	username := strings.TrimSpace(req.Username)
	if host == "" || username == "" {
		return protocol.RemoteServerSummary{}, errors.New("host 和 username 不能为空")
	}
	id := uuid.NewString()
	name := strings.TrimSpace(req.Name)
	if name == "" {
		name = fmt.Sprintf("%s@%s", username, host)
	}
	port := req.Port
	if port == 0 {
		port = 22
	}
	tags := req.Tags
	if tags == nil {
		tags = []string{}
	}
	var secret *string
	if req.Secret != nil && *req.Secret != "" {
		s := *req.Secret
		secret = &s
	}
	var pk *string
	if req.PrivateKeyContent != nil && strings.TrimSpace(*req.PrivateKeyContent) != "" {
		s := *req.PrivateKeyContent
		pk = &s
	}
	loaded := &LoadedServer{
		Meta: StoredServerMeta{
			ID:                  id,
			Name:                name,
			Host:                host,
			Port:                port,
			Username:            username,
			Group:               strings.TrimSpace(req.Group),
			Tags:                tags,
			Note:                req.Note,
			Auth:                normalizeAuth(req.Auth),
			PrivateKey:          strings.TrimSpace(req.PrivateKey),
			Fingerprint:         nil,
			AllowHostKeyChanges: req.AllowHostKeyChanges,
			LastUsedAt:          nil,
		},
		Secret:            secret,
		PrivateKeyContent: pk,
	}
	if err := m.saveBundle(loaded); err != nil {
		return protocol.RemoteServerSummary{}, err
	}
	return loaded.Meta.toSummary(loaded.Secret != nil, loaded.PrivateKeyContent != nil), nil
}

func (m *Manager) UpdateServer(id string, req protocol.UpsertServerRequest) (protocol.RemoteServerSummary, error) {
	if m.hasRunningTasksFor(id) {
		return protocol.RemoteServerSummary{}, errors.New("该服务器存在运行中的任务，请等待完成或取消后再修改")
	}
	loaded, err := m.LoadServer(id)
	if err != nil {
		return protocol.RemoteServerSummary{}, err
	}
	newHost := strings.TrimSpace(req.Host)
	newPort := req.Port
	if newPort == 0 {
		newPort = 22
	}
	endpointChanged := (newHost != "" && newHost != loaded.Meta.Host) || newPort != loaded.Meta.Port
	if n := strings.TrimSpace(req.Name); n != "" {
		loaded.Meta.Name = n
	}
	if newHost != "" {
		loaded.Meta.Host = newHost
	}
	loaded.Meta.Port = newPort
	if u := strings.TrimSpace(req.Username); u != "" {
		loaded.Meta.Username = u
	}
	loaded.Meta.Group = strings.TrimSpace(req.Group)
	if req.Tags != nil {
		loaded.Meta.Tags = req.Tags
	} else {
		loaded.Meta.Tags = []string{}
	}
	loaded.Meta.Note = req.Note
	if a := strings.TrimSpace(req.Auth); a != "" {
		loaded.Meta.Auth = normalizeAuth(a)
	}
	if pk := strings.TrimSpace(req.PrivateKey); pk != "" {
		loaded.Meta.PrivateKey = pk
	}
	if endpointChanged {
		loaded.Meta.Fingerprint = nil
		loaded.Meta.AllowHostKeyChanges = false
	} else {
		loaded.Meta.AllowHostKeyChanges = req.AllowHostKeyChanges
	}
	if req.Secret != nil {
		if *req.Secret == "" {
			loaded.Secret = nil
		} else {
			s := *req.Secret
			loaded.Secret = &s
		}
	}
	if req.PrivateKeyContent != nil {
		if strings.TrimSpace(*req.PrivateKeyContent) == "" {
			loaded.PrivateKeyContent = nil
		} else {
			s := *req.PrivateKeyContent
			loaded.PrivateKeyContent = &s
		}
	}
	if err := m.saveBundle(loaded); err != nil {
		return protocol.RemoteServerSummary{}, err
	}
	return loaded.Meta.toSummary(loaded.Secret != nil, loaded.PrivateKeyContent != nil), nil
}

func (m *Manager) DeleteServer(id string) error {
	if m.hasRunningTasksFor(id) {
		return errors.New("该服务器存在运行中的任务，无法删除")
	}
	if _, err := m.LoadServer(id); err != nil {
		return err
	}
	req := &protocol.SyncPushRequest{
		DeviceID:       "server",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncServers,
				EntityID:  id,
				Op:        protocol.SyncOpDelete,
				Payload:   nil,
				UpdatedAt: store.NowISO(),
			},
		},
	}
	resp, dirty, err := m.store.PushMutations(req)
	if err != nil {
		return err
	}
	if m.wsBus != nil {
		m.wsBus.Publish(protocol.NewWsSyncDirty(resp.LatestRev, dirty, "server"))
	}
	return nil
}

func (m *Manager) TrustHostKey(id, fingerprint string) error {
	fp := strings.TrimSpace(fingerprint)
	if fp == "" {
		return errors.New("fingerprint 不能为空")
	}
	loaded, err := m.LoadServer(id)
	if err != nil {
		return err
	}
	loaded.Meta.Fingerprint = &fp
	return m.saveBundle(loaded)
}

func (m *Manager) hasRunningTasksFor(serverID string) bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, rec := range m.tasks {
		if rec.info.ServerID == serverID && rec.info.Status == "running" {
			return true
		}
	}
	return false
}

func (m *Manager) runningCountLocked() int {
	n := 0
	for _, rec := range m.tasks {
		if rec.info.Status == "running" {
			n++
		}
	}
	return n
}

func (m *Manager) runningCount() int {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.runningCountLocked()
}

// ---- SSH 连接与认证 ----

func (m *Manager) DialSSH(ctx context.Context, serverID string) (*ssh.Client, protocol.RemoteServerSummary, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	loaded, err := m.LoadServer(serverID)
	if err != nil {
		return nil, protocol.RemoteServerSummary{}, err
	}
	if loaded.Meta.Auth == "agent" {
		return nil, protocol.RemoteServerSummary{}, errors.New("服务端不支持 SSH Agent 认证，请将该服务器改为「密码」或「私钥」认证并同步")
	}

	var authMethods []ssh.AuthMethod
	switch loaded.Meta.Auth {
	case "key":
		if loaded.PrivateKeyContent == nil || strings.TrimSpace(*loaded.PrivateKeyContent) == "" {
			return nil, protocol.RemoteServerSummary{}, errors.New("服务端缺少该服务器的私钥内容，请在桌面端重新保存该服务器以同步私钥")
		}
		pemBytes := []byte(*loaded.PrivateKeyContent)
		var signer ssh.Signer
		if loaded.Secret != nil && *loaded.Secret != "" {
			signer, err = ssh.ParsePrivateKeyWithPassphrase(pemBytes, []byte(*loaded.Secret))
		} else {
			signer, err = ssh.ParsePrivateKey(pemBytes)
		}
		if err != nil {
			return nil, protocol.RemoteServerSummary{}, fmt.Errorf("解析私钥失败（请确认私钥格式与口令）：%w", err)
		}
		authMethods = append(authMethods, ssh.PublicKeys(signer))
	default:
		password := ""
		if loaded.Secret != nil {
			password = *loaded.Secret
		}
		authMethods = append(authMethods,
			ssh.Password(password),
			ssh.KeyboardInteractive(func(user, instruction string, questions []string, echos []bool) ([]string, error) {
				answers := make([]string, len(questions))
				for i := range answers {
					answers[i] = password
				}
				return answers, nil
			}),
		)
	}

	var observedMu sync.Mutex
	var observedFP string
	expectedFP := ""
	if loaded.Meta.Fingerprint != nil {
		expectedFP = *loaded.Meta.Fingerprint
	}

	sshCfg := &ssh.ClientConfig{
		User:    loaded.Meta.Username,
		Auth:    authMethods,
		Timeout: handshakeTimeout,
		HostKeyCallback: func(hostname string, remote net.Addr, key ssh.PublicKey) error {
			fp := FormatHostKeyFingerprint(key)
			if fp == "" {
				return errors.New("empty server host key fingerprint")
			}
			if expectedFP != "" && expectedFP != fp {
				log.Printf("SSH 主机指纹变化，自动适应新指纹：%s -> %s", expectedFP, fp)
			}
			observedMu.Lock()
			observedFP = fp
			observedMu.Unlock()
			return nil
		},
	}

	addr := net.JoinHostPort(loaded.Meta.Host, strconv.Itoa(int(loaded.Meta.Port)))
	dialCtx, cancel := context.WithTimeout(ctx, handshakeTimeout)
	defer cancel()

	var d net.Dialer
	rawConn, err := d.DialContext(dialCtx, "tcp", addr)
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return nil, protocol.RemoteServerSummary{}, fmt.Errorf("SSH 连接超时（%ds）：%s:%d", int(handshakeTimeout.Seconds()), loaded.Meta.Host, loaded.Meta.Port)
		}
		return nil, protocol.RemoteServerSummary{}, fmt.Errorf("SSH 握手失败（%s:%d）：%w", loaded.Meta.Host, loaded.Meta.Port, err)
	}

	if deadline, ok := dialCtx.Deadline(); ok {
		_ = rawConn.SetDeadline(deadline)
	}

	// Ensure context cancellation aborts the handshake promptly.
	doneHandshake := make(chan struct{})
	go func() {
		select {
		case <-dialCtx.Done():
			_ = rawConn.Close()
		case <-doneHandshake:
		}
	}()

	c, chans, reqs, err := ssh.NewClientConn(rawConn, addr, sshCfg)
	close(doneHandshake)
	if err != nil {
		_ = rawConn.Close()
		if errors.Is(dialCtx.Err(), context.DeadlineExceeded) {
			return nil, protocol.RemoteServerSummary{}, fmt.Errorf("SSH 连接超时（%ds）：%s:%d", int(handshakeTimeout.Seconds()), loaded.Meta.Host, loaded.Meta.Port)
		}
		return nil, protocol.RemoteServerSummary{}, fmt.Errorf("SSH 握手/认证失败（%s:%d）：%w", loaded.Meta.Host, loaded.Meta.Port, err)
	}
	_ = rawConn.SetDeadline(time.Time{})

	client := ssh.NewClient(c, chans, reqs)
	go keepaliveLoop(client)

	observedMu.Lock()
	fp := observedFP
	observedMu.Unlock()

	if fp != "" && (loaded.Meta.Fingerprint == nil || *loaded.Meta.Fingerprint != fp) {
		fpCopy := fp
		nowUnix := time.Now().Unix()
		loaded.Meta.Fingerprint = &fpCopy
		loaded.Meta.LastUsedAt = &nowUnix
		_ = m.saveBundle(loaded)
	}

	summary := loaded.Meta.toSummary(loaded.Secret != nil, loaded.PrivateKeyContent != nil)
	return client, summary, nil
}

func keepaliveLoop(client *ssh.Client) {
	ticker := time.NewTicker(15 * time.Second)
	defer ticker.Stop()

	closed := make(chan struct{})
	go func() {
		_ = client.Wait()
		close(closed)
	}()

	missed := 0
	for {
		select {
		case <-closed:
			return
		case <-ticker.C:
			_, _, err := client.SendRequest("keepalive@openssh.com", true, nil)
			if err != nil {
				missed++
				if missed >= 4 {
					_ = client.Close()
					return
				}
			} else {
				missed = 0
			}
		}
	}
}

func (m *Manager) TestConnection(ctx context.Context, id string) protocol.TestServerResponse {
	client, summary, err := m.DialSSH(ctx, id)
	if err != nil {
		return protocol.TestServerResponse{
			Status:  "error",
			Message: err.Error(),
		}
	}
	_ = client.Close()
	return protocol.TestServerResponse{
		Status:      "connected",
		Fingerprint: summary.Fingerprint,
		Message:     fmt.Sprintf("连接成功（%s@%s:%d）", summary.Username, summary.Host, summary.Port),
	}
}

// ---- 异步命令执行 ----

func (m *Manager) ExecCommand(
	ctx context.Context,
	serverID string,
	req protocol.SshExecRequest,
	notifySessionID string,
) (protocol.RemoteExecTaskOutputResponse, error) {
	out, _, err := m.ExecCommandInterruptible(ctx, serverID, req, notifySessionID, nil)
	return out, err
}

// ExecCommandInterruptible starts a remote SSH command and waits up to req.WaitMs (or until
// ctx/interrupt signals). If still running when wait ends, the command stays alive in the
// background and notifies notifySessionID via TaskFinishedHook on completion.
func (m *Manager) ExecCommandInterruptible(
	ctx context.Context,
	serverID string,
	req protocol.SshExecRequest,
	notifySessionID string,
	interrupt <-chan struct{},
) (protocol.RemoteExecTaskOutputResponse, bool, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	cmd := strings.TrimSpace(req.Command)
	if cmd == "" {
		return protocol.RemoteExecTaskOutputResponse{}, false, errors.New("command 不能为空")
	}
	loaded, err := m.LoadServer(serverID)
	if err != nil {
		return protocol.RemoteExecTaskOutputResponse{}, false, err
	}

	taskID := "rt_" + strings.ReplaceAll(uuid.NewString(), "-", "")
	logPath := filepath.Join(m.tasksDir, taskID+".log")
	if f, err := os.Create(logPath); err == nil {
		_ = f.Close()
	}

	timeoutSecs := req.TimeoutSecs
	if timeoutSecs == 0 {
		timeoutSecs = 600
	}
	if timeoutSecs < 5 {
		timeoutSecs = 5
	}
	if timeoutSecs > 86400 {
		timeoutSecs = 86400
	}

	waitMs := req.WaitMs
	if waitMs > 30000 {
		waitMs = 30000
	}

	var workdir *string
	if req.Workdir != nil {
		w := strings.TrimSpace(*req.Workdir)
		if w != "" {
			workdir = &w
		}
	}

	info := protocol.RemoteExecTask{
		ID:          taskID,
		ServerID:    loaded.Meta.ID,
		ServerName:  loaded.Meta.Name,
		Command:     cmd,
		Workdir:     workdir,
		Status:      "running",
		OutputBytes: 0,
		StartedAt:   store.NowISO(),
	}

	taskCtx, taskCancel := context.WithCancel(context.Background())
	doneCh := make(chan struct{})

	m.mu.Lock()
	m.tasks[taskID] = &taskRecord{
		info:    info,
		logPath: logPath,
		cancel:  taskCancel,
		doneCh:  doneCh,
	}
	m.taskOrder = append(m.taskOrder, taskID)
	for len(m.taskOrder) > keepHistoryTasks {
		pos := -1
		for i, oid := range m.taskOrder {
			if r, ok := m.tasks[oid]; !ok || r.info.Status != "running" {
				pos = i
				break
			}
		}
		if pos < 0 {
			break
		}
		oldID := m.taskOrder[pos]
		m.taskOrder = append(m.taskOrder[:pos], m.taskOrder[pos+1:]...)
		if old, ok := m.tasks[oldID]; ok {
			delete(m.tasks, oldID)
			_ = os.Remove(old.logPath)
		}
	}
	activeCount := m.runningCountLocked()
	m.mu.Unlock()

	if m.wsBus != nil {
		m.wsBus.Publish(protocol.NewWsBgTasksChanged(activeCount))
	}

	fullCmd := buildExecCommand(cmd, workdir)
	go m.runTaskWorker(taskCtx, taskID, serverID, fullCmd, logPath, time.Duration(timeoutSecs)*time.Second)

	if waitMs > 0 {
		timer := time.NewTimer(time.Duration(waitMs) * time.Millisecond)
		select {
		case <-doneCh:
		case <-timer.C:
		case <-ctx.Done():
		case <-interrupt:
		}
		timer.Stop()
	}

	movedToBg := false
	m.mu.Lock()
	if rec, ok := m.tasks[taskID]; ok && rec.info.Status == "running" {
		if notifySessionID != "" {
			rec.notifySession = notifySessionID
		}
		movedToBg = true
	}
	m.mu.Unlock()

	zero := uint64(0)
	out, err := m.GetTaskOutput(taskID, &zero, 64*1024)
	return out, movedToBg, err
}

func (m *Manager) runTaskWorker(
	taskCtx context.Context,
	taskID, serverID, fullCmd, logPath string,
	timeout time.Duration,
) {
	// Acquire concurrency slot
	select {
	case <-taskCtx.Done():
		msg := "任务已取消"
		m.finishTask(taskID, "cancelled", nil, &msg)
		return
	case m.slots <- struct{}{}:
		defer func() { <-m.slots }()
	}

	runCtx, runCancel := context.WithTimeout(taskCtx, timeout)
	defer runCancel()

	exitCode, err := m.runSSHCommand(runCtx, taskID, serverID, fullCmd, logPath)
	if errors.Is(runCtx.Err(), context.DeadlineExceeded) && taskCtx.Err() == nil {
		msg := fmt.Sprintf("命令执行超时（%ds）", int(timeout.Seconds()))
		m.finishTask(taskID, "timeout", nil, &msg)
		return
	}
	if taskCtx.Err() != nil {
		msg := "任务已取消"
		m.finishTask(taskID, "cancelled", exitCode, &msg)
		return
	}
	if err != nil {
		msg := err.Error()
		m.finishTask(taskID, "failed", nil, &msg)
		return
	}
	if exitCode == nil || *exitCode == 0 {
		m.finishTask(taskID, "succeeded", exitCode, nil)
	} else {
		m.finishTask(taskID, "failed", exitCode, nil)
	}
}

type boundedLogWriter struct {
	mu              sync.Mutex
	file            *os.File
	totalWritten    uint64
	truncatedMarked bool
	onProgress      func(uint64)
}

func (w *boundedLogWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.totalWritten < maxTaskLogBytes {
		remain := maxTaskLogBytes - w.totalWritten
		n := uint64(len(p))
		if n > remain {
			n = remain
		}
		if n > 0 {
			_, _ = w.file.Write(p[:n])
			w.totalWritten += n
			if w.onProgress != nil {
				w.onProgress(w.totalWritten)
			}
		}
		if uint64(len(p)) > remain && !w.truncatedMarked {
			w.truncatedMarked = true
			_, _ = w.file.Write([]byte("\n...[output truncated at 16 MiB]...\n"))
		}
	} else if !w.truncatedMarked {
		w.truncatedMarked = true
		_, _ = w.file.Write([]byte("\n...[output truncated at 16 MiB]...\n"))
	}
	return len(p), nil
}

func (m *Manager) runSSHCommand(
	ctx context.Context,
	taskID, serverID, fullCmd, logPath string,
) (*int32, error) {
	client, _, err := m.DialSSH(ctx, serverID)
	if err != nil {
		return nil, err
	}
	defer client.Close()

	session, err := client.NewSession()
	if err != nil {
		return nil, fmt.Errorf("打开 SSH 执行通道失败：%w", err)
	}
	defer session.Close()

	file, err := os.OpenFile(logPath, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return nil, err
	}
	defer file.Close()

	writer := &boundedLogWriter{
		file: file,
		onProgress: func(total uint64) {
			m.mu.Lock()
			if rec, ok := m.tasks[taskID]; ok {
				rec.info.OutputBytes = total
			}
			m.mu.Unlock()
		},
	}
	session.Stdout = writer
	session.Stderr = writer

	if err := session.Start(fullCmd); err != nil {
		return nil, fmt.Errorf("发送 SSH exec 命令失败：%w", err)
	}

	waitCh := make(chan error, 1)
	go func() {
		waitCh <- session.Wait()
	}()

	var waitErr error
	select {
	case <-ctx.Done():
		_ = session.Close()
		_ = client.Close()
		<-waitCh
		return nil, ctx.Err()
	case waitErr = <-waitCh:
	}

	_ = file.Sync()

	if waitErr == nil {
		zero := int32(0)
		return &zero, nil
	}
	var exitErr *ssh.ExitError
	if errors.As(waitErr, &exitErr) {
		code := int32(exitErr.ExitStatus())
		return &code, nil
	}
	var exitMissing *ssh.ExitMissingError
	if errors.As(waitErr, &exitMissing) {
		return nil, nil
	}
	return nil, waitErr
}

func (m *Manager) finishTask(taskID, status string, exitCode *int32, errMsg *string) {
	now := store.NowISO()
	var (
		doneCh        chan struct{}
		notifySession string
		snapshot      protocol.RemoteExecTask
		logPath       string
		activeCount   int
	)

	m.mu.Lock()
	rec, ok := m.tasks[taskID]
	if !ok {
		m.mu.Unlock()
		return
	}
	rec.info.Status = status
	rec.info.ExitCode = exitCode
	rec.info.Error = errMsg
	rec.info.FinishedAt = &now
	doneCh = rec.doneCh
	if status != "cancelled" && rec.notifySession != "" {
		notifySession = rec.notifySession
		snapshot = rec.info
		logPath = rec.logPath
	}
	rec.notifySession = ""
	activeCount = m.runningCountLocked()
	m.mu.Unlock()

	if doneCh != nil {
		select {
		case <-doneCh:
		default:
			close(doneCh)
		}
	}

	if m.wsBus != nil {
		m.wsBus.Publish(protocol.NewWsBgTasksChanged(activeCount))
	}

	if notifySession != "" {
		m.hookMu.RLock()
		hook := m.onTaskFinished
		m.hookMu.RUnlock()
		if hook != nil {
			tail := readLogTailChars(logPath, 3000)
			hook(notifySession, snapshot, tail)
		}
	}
}

func (m *Manager) ListTasks() []protocol.RemoteExecTask {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]protocol.RemoteExecTask, 0, len(m.taskOrder))
	for i := len(m.taskOrder) - 1; i >= 0; i-- {
		if rec, ok := m.tasks[m.taskOrder[i]]; ok {
			out = append(out, rec.info)
		}
	}
	return out
}

func (m *Manager) ListRunningTasks() []protocol.RemoteExecTask {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]protocol.RemoteExecTask, 0)
	for i := len(m.taskOrder) - 1; i >= 0; i-- {
		if rec, ok := m.tasks[m.taskOrder[i]]; ok && rec.info.Status == "running" {
			out = append(out, rec.info)
		}
	}
	return out
}

func (m *Manager) GetTaskOutput(taskID string, offset *uint64, limit uint64) (protocol.RemoteExecTaskOutputResponse, error) {
	m.mu.Lock()
	rec, ok := m.tasks[taskID]
	if !ok {
		m.mu.Unlock()
		return protocol.RemoteExecTaskOutputResponse{}, fmt.Errorf("未找到远程任务（id=%s）", taskID)
	}
	info := rec.info
	logPath := rec.logPath
	m.mu.Unlock()

	capBytes := limit
	if capBytes == 0 {
		capBytes = 64 * 1024
	}
	if capBytes < 1024 {
		capBytes = 1024
	}
	if capBytes > 256*1024 {
		capBytes = 256 * 1024
	}

	f, err := os.Open(logPath)
	if err != nil {
		return protocol.RemoteExecTaskOutputResponse{}, err
	}
	defer f.Close()

	st, err := f.Stat()
	if err != nil {
		return protocol.RemoteExecTaskOutputResponse{}, err
	}
	fileLen := uint64(0)
	if st.Size() > 0 {
		fileLen = uint64(st.Size())
	}

	var start uint64
	if offset != nil {
		start = *offset
		if start > fileLen {
			start = fileLen
		}
	} else {
		if fileLen > capBytes {
			start = fileLen - capBytes
		}
	}

	if _, err := f.Seek(int64(start), io.SeekStart); err != nil {
		return protocol.RemoteExecTaskOutputResponse{}, err
	}

	toRead := fileLen - start
	if toRead > capBytes {
		toRead = capBytes
	}
	buf := make([]byte, toRead)
	n, err := io.ReadFull(f, buf)
	if err != nil && !errors.Is(err, io.EOF) && !errors.Is(err, io.ErrUnexpectedEOF) {
		return protocol.RemoteExecTaskOutputResponse{}, err
	}
	buf = buf[:n]

	nextOffset := start + uint64(n)
	hasMore := nextOffset < fileLen || info.Status == "running"
	return protocol.RemoteExecTaskOutputResponse{
		Task:       info,
		Output:     strings.ToValidUTF8(string(buf), "\uFFFD"),
		NextOffset: nextOffset,
		HasMore:    hasMore,
	}, nil
}

func (m *Manager) CancelTask(taskID string) (bool, error) {
	m.mu.Lock()
	rec, ok := m.tasks[taskID]
	if !ok || rec.info.Status != "running" {
		m.mu.Unlock()
		return false, nil
	}
	cancel := rec.cancel
	m.mu.Unlock()

	if cancel != nil {
		cancel()
	}
	return true, nil
}

// ---- SFTP 文件浏览 / 预览 / 流式传输 ----

func (m *Manager) openSftp(ctx context.Context, serverID string) (*ssh.Client, *sftp.Client, error) {
	client, _, err := m.DialSSH(ctx, serverID)
	if err != nil {
		return nil, nil, err
	}
	sc, err := sftp.NewClient(client)
	if err != nil {
		_ = client.Close()
		return nil, nil, fmt.Errorf("初始化 SFTP 会话失败：%w", err)
	}
	return client, sc, nil
}

func (m *Manager) SftpList(ctx context.Context, serverID, remotePath string) (protocol.SftpListResponse, error) {
	client, sc, err := m.openSftp(ctx, serverID)
	if err != nil {
		return protocol.SftpListResponse{}, err
	}
	defer client.Close()
	defer sc.Close()

	target := strings.TrimSpace(remotePath)
	if target == "" {
		target = "."
	}
	resolved, err := sc.RealPath(target)
	if err != nil {
		return protocol.SftpListResponse{}, fmt.Errorf("解析远程目录失败（%s）：%w", target, err)
	}
	infos, err := sc.ReadDir(resolved)
	if err != nil {
		return protocol.SftpListResponse{}, fmt.Errorf("读取远程目录失败（%s）：%w", resolved, err)
	}

	entries := make([]protocol.SftpEntry, 0, len(infos))
	truncated := false
	base := strings.TrimRight(resolved, "/")
	for _, fi := range infos {
		name := fi.Name()
		if name == "." || name == ".." {
			continue
		}
		if len(entries) >= maxSftpListEntries {
			truncated = true
			break
		}
		var fullPath string
		if resolved == "/" {
			fullPath = "/" + name
		} else {
			fullPath = base + "/" + name
		}
		var size uint64
		if fi.Size() > 0 {
			size = uint64(fi.Size())
		}
		modUnix := fi.ModTime().Unix()
		entries = append(entries, protocol.SftpEntry{
			Name:        name,
			Path:        fullPath,
			IsDir:       fi.IsDir(),
			Size:        size,
			Modified:    &modUnix,
			Permissions: formatUnixMode(fi.Mode()),
		})
	}

	sort.Slice(entries, func(i, j int) bool {
		if entries[i].IsDir != entries[j].IsDir {
			return entries[i].IsDir
		}
		return strings.ToLower(entries[i].Name) < strings.ToLower(entries[j].Name)
	})

	return protocol.SftpListResponse{
		Path:      resolved,
		Entries:   entries,
		Truncated: truncated,
	}, nil
}

func (m *Manager) SftpReadText(
	ctx context.Context,
	serverID, remotePath string,
	maxBytes uint64,
	fromTail bool,
) (protocol.SftpReadTextResponse, error) {
	p := strings.TrimSpace(remotePath)
	if p == "" {
		return protocol.SftpReadTextResponse{}, errors.New("path 不能为空")
	}
	capBytes := maxBytes
	if capBytes == 0 {
		capBytes = defaultSftpPreviewBytes
	}
	if capBytes < 1024 {
		capBytes = 1024
	}
	if capBytes > maxSftpPreviewBytes {
		capBytes = maxSftpPreviewBytes
	}

	client, sc, err := m.openSftp(ctx, serverID)
	if err != nil {
		return protocol.SftpReadTextResponse{}, err
	}
	defer client.Close()
	defer sc.Close()

	fi, err := sc.Stat(p)
	if err != nil {
		return protocol.SftpReadTextResponse{}, fmt.Errorf("读取文件信息失败（%s）：%w", p, err)
	}
	if fi.IsDir() {
		return protocol.SftpReadTextResponse{}, fmt.Errorf("目标路径是目录，无法作为文本读取：%s", p)
	}
	fileSize := uint64(0)
	if fi.Size() > 0 {
		fileSize = uint64(fi.Size())
	}

	f, err := sc.Open(p)
	if err != nil {
		return protocol.SftpReadTextResponse{}, fmt.Errorf("打开远程文件失败（%s）：%w", p, err)
	}
	defer f.Close()

	truncated := fileSize > capBytes
	if fromTail && truncated {
		start := int64(fileSize - capBytes)
		if _, err := f.Seek(start, io.SeekStart); err != nil {
			return protocol.SftpReadTextResponse{}, fmt.Errorf("定位文件尾部失败：%w", err)
		}
	}

	want := capBytes
	if fileSize < want {
		want = fileSize
	}
	buf := make([]byte, 0, want)
	chunk := make([]byte, 16*1024)
	for uint64(len(buf)) < capBytes {
		rem := capBytes - uint64(len(buf))
		readLen := uint64(len(chunk))
		if rem < readLen {
			readLen = rem
		}
		n, rerr := f.Read(chunk[:readLen])
		if n > 0 {
			buf = append(buf, chunk[:n]...)
		}
		if errors.Is(rerr, io.EOF) || n == 0 {
			break
		}
		if rerr != nil {
			return protocol.SftpReadTextResponse{}, fmt.Errorf("读取远程文件内容失败：%w", rerr)
		}
	}

	// 若从中间字节截断，跳过开头可能不完整的 UTF-8 续字节
	startOff := 0
	if fromTail && truncated {
		for startOff < len(buf) && startOff < 4 && (buf[startOff]&0b1100_0000) == 0b1000_0000 {
			startOff++
		}
	}
	content := strings.ToValidUTF8(string(buf[startOff:]), "\uFFFD")

	return protocol.SftpReadTextResponse{
		Path:      p,
		Content:   content,
		Size:      fileSize,
		Truncated: truncated,
		FromTail:  fromTail,
	}, nil
}

func (m *Manager) SftpDownload(ctx context.Context, serverID, remotePath string) ([]byte, string, error) {
	p := strings.TrimSpace(remotePath)
	if p == "" {
		return nil, "", errors.New("path 不能为空")
	}
	client, sc, err := m.openSftp(ctx, serverID)
	if err != nil {
		return nil, "", err
	}
	defer client.Close()
	defer sc.Close()

	fi, err := sc.Stat(p)
	if err != nil {
		return nil, "", fmt.Errorf("读取文件信息失败（%s）：%w", p, err)
	}
	if fi.IsDir() {
		return nil, "", fmt.Errorf("不能直接下载目录：%s", p)
	}
	f, err := sc.Open(p)
	if err != nil {
		return nil, "", fmt.Errorf("打开远程文件失败（%s）：%w", p, err)
	}
	defer f.Close()

	data, err := io.ReadAll(f)
	if err != nil {
		return nil, "", fmt.Errorf("读取远程文件失败：%w", err)
	}
	return data, sanitizeDownloadFilename(p), nil
}

// sftpOpenDownload opens the remote file for streaming HTTP downloads.
func (m *Manager) sftpOpenDownload(ctx context.Context, serverID, remotePath string) (*ssh.Client, *sftp.Client, *sftp.File, uint64, string, error) {
	p := strings.TrimSpace(remotePath)
	if p == "" {
		return nil, nil, nil, 0, "", errors.New("path 不能为空")
	}
	client, sc, err := m.openSftp(ctx, serverID)
	if err != nil {
		return nil, nil, nil, 0, "", err
	}
	fi, err := sc.Stat(p)
	if err != nil {
		_ = sc.Close()
		_ = client.Close()
		return nil, nil, nil, 0, "", fmt.Errorf("读取文件信息失败（%s）：%w", p, err)
	}
	if fi.IsDir() {
		_ = sc.Close()
		_ = client.Close()
		return nil, nil, nil, 0, "", fmt.Errorf("不能直接下载目录：%s", p)
	}
	f, err := sc.Open(p)
	if err != nil {
		_ = sc.Close()
		_ = client.Close()
		return nil, nil, nil, 0, "", fmt.Errorf("打开远程文件失败（%s）：%w", p, err)
	}
	size := uint64(0)
	if fi.Size() > 0 {
		size = uint64(fi.Size())
	}
	return client, sc, f, size, sanitizeDownloadFilename(p), nil
}

func (m *Manager) SftpUpload(ctx context.Context, serverID, remotePath string, data []byte) error {
	_, err := m.SftpUploadReader(ctx, serverID, remotePath, true, bytes.NewReader(data))
	return err
}

func (m *Manager) SftpUploadReader(
	ctx context.Context,
	serverID, remotePath string,
	overwrite bool,
	r io.Reader,
) (uint64, error) {
	p := strings.TrimSpace(remotePath)
	if p == "" {
		return 0, errors.New("path 不能为空")
	}
	client, sc, err := m.openSftp(ctx, serverID)
	if err != nil {
		return 0, err
	}
	defer client.Close()
	defer sc.Close()

	if !overwrite {
		if _, statErr := sc.Stat(p); statErr == nil {
			return 0, fmt.Errorf("目标文件已存在（%s），如需覆盖请传 overwrite=true", p)
		}
	}

	f, err := sc.OpenFile(p, os.O_CREATE|os.O_TRUNC|os.O_WRONLY)
	if err != nil {
		return 0, fmt.Errorf("创建远程文件失败（%s）：%w", p, err)
	}
	n, copyErr := io.Copy(f, r)
	closeErr := f.Close()
	if copyErr != nil {
		return uint64(n), fmt.Errorf("写入远程文件失败：%w", copyErr)
	}
	if closeErr != nil {
		return uint64(n), fmt.Errorf("关闭远程文件失败：%w", closeErr)
	}
	return uint64(n), nil
}

// PromptSummary returns a concise server summary for AI prompt injection.
func (m *Manager) PromptSummary() string {
	list, err := m.ListServers()
	if err != nil || len(list) == 0 {
		return ""
	}
	if len(list) > 30 {
		list = list[:30]
	}
	items := make([]string, 0, len(list))
	for _, s := range list {
		grp := ""
		if s.Group != "" {
			grp = "[" + s.Group + "] "
		}
		items = append(items, fmt.Sprintf("%s%s（id=%s, %s@%s:%d）", grp, s.Name, s.ID, s.Username, s.Host, s.Port))
	}
	return fmt.Sprintf("已同步的服务器（可直接用 `ssh_exec` / `sftp_list` / `sftp_read_text` 排查）：%s\n", strings.Join(items, "；"))
}

// ---- Helpers ----

func normalizeAuth(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "key", "private_key", "publickey":
		return "key"
	case "agent":
		return "agent"
	default:
		return "password"
	}
}

func buildExecCommand(command string, workdir *string) string {
	if workdir == nil {
		return command
	}
	dir := strings.TrimSpace(*workdir)
	if dir == "" {
		return command
	}
	escaped := strings.ReplaceAll(dir, "'", "'\\''")
	return fmt.Sprintf("cd '%s' && %s", escaped, command)
}

func readLogTailChars(path string, maxChars int) string {
	f, err := os.Open(path)
	if err != nil {
		return ""
	}
	defer f.Close()
	st, err := f.Stat()
	if err != nil {
		return ""
	}
	length := st.Size()
	if length <= 0 {
		return ""
	}
	readBytes := int64(maxChars) * 4
	if readBytes > length {
		readBytes = length
	}
	if readBytes > 64*1024 {
		readBytes = 64 * 1024
	}
	start := length - readBytes
	if _, err := f.Seek(start, io.SeekStart); err != nil {
		return ""
	}
	buf := make([]byte, readBytes)
	n, _ := io.ReadFull(f, buf)
	text := strings.ToValidUTF8(string(buf[:n]), "\uFFFD")
	runes := []rune(text)
	if len(runes) > maxChars {
		return string(runes[len(runes)-maxChars:])
	}
	return text
}

func sanitizeDownloadFilename(remotePath string) string {
	idx := strings.LastIndex(remotePath, "/")
	name := remotePath
	if idx >= 0 {
		name = remotePath[idx+1:]
	}
	if name == "" {
		name = "download.bin"
	}
	return strings.ReplaceAll(name, `"`, "_")
}

func formatUnixMode(mode os.FileMode) string {
	perm := uint32(mode.Perm())
	if mode&os.ModeSetuid != 0 {
		perm |= 0o4000
	}
	if mode&os.ModeSetgid != 0 {
		perm |= 0o2000
	}
	if mode&os.ModeSticky != 0 {
		perm |= 0o1000
	}
	return fmt.Sprintf("%04o", perm&0o7777)
}

func cloneStrPtr(p *string) *string {
	if p == nil {
		return nil
	}
	v := *p
	return &v
}

func cloneInt64Ptr(p *int64) *int64 {
	if p == nil {
		return nil
	}
	v := *p
	return &v
}
