package climgr

import (
	"context"
	"errors"
	"fmt"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

const (
	maxSessionOutputBytes      = 64 * 1024
	loginSessionTTL            = 300 * time.Second
	maxConcurrentLoginSessions = 6
)

var (
	ansiRe = regexp.MustCompile(`\x1b\[[0-9;?]*[a-zA-Z]|\x1b\][^\x07]*\x07`)
	urlRe  = regexp.MustCompile(`https?://[^\s"'<>)\]]+`)
	portRe = regexp.MustCompile(`https?://(?:127\.0\.0\.1|localhost):(\d{2,5})`)
	codeRe = regexp.MustCompile(`(?i)(?:one-time code|device code|user code|verification code|enter code|验证码|授权码)[:\s]+([A-Z0-9]{4,8}(?:-[A-Z0-9]{4,8})?)`)
)

type loginProcess interface {
	Write(p []byte) (int, error)
	Wait() (int, bool)
	Kill() error
}

type loginSessionState struct {
	sessionID string
	toolID    string
	accountID string
	command   string
	running   bool
	exitCode  *int
	output    string
	startedAt string
	created   time.Time
}

type loginSessionHandle struct {
	mu      sync.Mutex
	state   loginSessionState
	stdinCh chan []byte
	killCh  chan struct{}
	killOne sync.Once
	doneCh  chan struct{}
}

func (h *loginSessionHandle) signalKill() {
	h.killOne.Do(func() {
		close(h.killCh)
	})
}

func (h *loginSessionHandle) appendOutput(chunk []byte) {
	if len(chunk) == 0 {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	h.state.output += string(chunk)
	if len(h.state.output) > maxSessionOutputBytes {
		cut := len(h.state.output) - maxSessionOutputBytes
		for cut < len(h.state.output) && !utf8.RuneStart(h.state.output[cut]) {
			cut++
		}
		h.state.output = h.state.output[cut:]
	}
}

func (h *loginSessionHandle) snapshot() protocol.CliLoginSessionSnapshot {
	h.mu.Lock()
	st := h.state
	h.mu.Unlock()

	var exitCopy *int
	if st.exitCode != nil {
		v := *st.exitCode
		exitCopy = &v
	}
	clean := stripAnsi(st.output)
	urls, codes, ports := extractAuthHints(clean)
	return protocol.CliLoginSessionSnapshot{
		SessionID:     st.sessionID,
		ToolID:        st.toolID,
		AccountID:     st.accountID,
		Command:       st.command,
		Running:       st.running,
		ExitCode:      exitCopy,
		Output:        clean,
		DetectedURLs:  urls,
		DetectedCodes: codes,
		CallbackPorts: ports,
		StartedAt:     st.startedAt,
	}
}

func (m *Manager) StartLoginSession(
	ctx context.Context,
	st *store.Store,
	toolID string,
	accountID *string,
	command string,
) (protocol.CliLoginSessionSnapshot, error) {
	cmdStr := strings.TrimSpace(command)
	if cmdStr == "" {
		return protocol.CliLoginSessionSnapshot{}, errors.New("登录命令不能为空")
	}

	m.cleanupExpiredSessions()

	m.loginMu.Lock()
	active := 0
	for _, h := range m.loginSessions {
		h.mu.Lock()
		if h.state.running {
			active++
		}
		h.mu.Unlock()
	}
	m.loginMu.Unlock()
	if active >= maxConcurrentLoginSessions {
		return protocol.CliLoginSessionSnapshot{}, errors.New("当前云端并发登录会话过多，请先关闭已结束的登录窗口")
	}

	acc, err := m.resolveAccount(st, toolID, accountID)
	if err != nil {
		return protocol.CliLoginSessionSnapshot{}, err
	}
	home := m.ResolveAccountHome(toolID, acc.ID, acc.IsPrimaryHome)
	var envs map[string]string
	if acc.IsPrimaryHome {
		envs, _ = m.materializeSecretsEnv(st)
	}
	procEnv := m.buildEnvForHome(home, envs, true)

	sessionID := "clilogin-" + shortUUID(12)
	handle := &loginSessionHandle{
		state: loginSessionState{
			sessionID: sessionID,
			toolID:    toolID,
			accountID: acc.ID,
			command:   cmdStr,
			running:   true,
			exitCode:  nil,
			output:    "",
			startedAt: store.NowISO(),
			created:   time.Now(),
		},
		stdinCh: make(chan []byte, 64),
		killCh:  make(chan struct{}),
		doneCh:  make(chan struct{}),
	}

	proc, err := startInteractiveProcess(cmdStr, procEnv, handle.appendOutput)
	if err != nil {
		return protocol.CliLoginSessionSnapshot{}, fmt.Errorf("启动云端登录会话失败: %w", err)
	}

	m.loginMu.Lock()
	m.loginSessions[sessionID] = handle
	m.loginMu.Unlock()

	// Stdin writer goroutine
	go func() {
		for {
			select {
			case data := <-handle.stdinCh:
				if _, werr := proc.Write(data); werr != nil {
					return
				}
			case <-handle.doneCh:
				return
			}
		}
	}()

	// Waiter & TTL supervisor goroutine
	go func() {
		defer close(handle.doneCh)
		waitCh := make(chan struct {
			code int
			ok   bool
		}, 1)
		go func() {
			code, ok := proc.Wait()
			waitCh <- struct {
				code int
				ok   bool
			}{code: code, ok: ok}
		}()

		timer := time.NewTimer(loginSessionTTL)
		defer timer.Stop()

		var exitCode *int
		select {
		case res := <-waitCh:
			if res.ok {
				c := res.code
				exitCode = &c
			}
		case <-handle.killCh:
			_ = proc.Kill()
			<-waitCh
		case <-timer.C:
			_ = proc.Kill()
			handle.appendOutput([]byte("\n[shiguang] login session timed out\n"))
			<-waitCh
		}

		handle.mu.Lock()
		handle.state.running = false
		handle.state.exitCode = exitCode
		handle.mu.Unlock()
	}()

	select {
	case <-time.After(600 * time.Millisecond):
	case <-handle.doneCh:
	case <-ctx.Done():
	}

	return handle.snapshot(), nil
}

func (m *Manager) ReadLoginSession(sessionID string) (protocol.CliLoginSessionSnapshot, error) {
	m.cleanupExpiredSessions()
	m.loginMu.Lock()
	handle := m.loginSessions[sessionID]
	m.loginMu.Unlock()
	if handle == nil {
		return protocol.CliLoginSessionSnapshot{}, fmt.Errorf("登录会话不存在或已过期: %s", sessionID)
	}
	return handle.snapshot(), nil
}

func (m *Manager) SendLoginInput(
	ctx context.Context,
	sessionID string,
	req protocol.CliLoginSessionInputRequest,
) (protocol.CliLoginSessionSnapshot, error) {
	m.loginMu.Lock()
	handle := m.loginSessions[sessionID]
	m.loginMu.Unlock()
	if handle == nil {
		return protocol.CliLoginSessionSnapshot{}, fmt.Errorf("登录会话不存在或已过期: %s", sessionID)
	}

	payload := []byte(req.Input)
	if req.AppendNewline {
		payload = append(payload, '\n')
	}

	select {
	case <-handle.doneCh:
		return protocol.CliLoginSessionSnapshot{}, errors.New("登录会话已结束，无法继续输入")
	default:
	}

	select {
	case handle.stdinCh <- payload:
	case <-handle.doneCh:
		return protocol.CliLoginSessionSnapshot{}, errors.New("登录会话已结束，无法继续输入")
	case <-ctx.Done():
		return protocol.CliLoginSessionSnapshot{}, ctx.Err()
	}

	select {
	case <-time.After(500 * time.Millisecond):
	case <-handle.doneCh:
	case <-ctx.Done():
	}

	return handle.snapshot(), nil
}

func (m *Manager) StopLoginSession(sessionID string) bool {
	m.loginMu.Lock()
	handle := m.loginSessions[sessionID]
	delete(m.loginSessions, sessionID)
	m.loginMu.Unlock()

	if handle == nil {
		return false
	}
	handle.signalKill()
	handle.mu.Lock()
	handle.state.running = false
	handle.mu.Unlock()
	return true
}

func (m *Manager) cleanupExpiredSessions() {
	m.loginMu.Lock()
	defer m.loginMu.Unlock()
	now := time.Now()
	for id, h := range m.loginSessions {
		h.mu.Lock()
		age := now.Sub(h.state.created)
		running := h.state.running
		h.mu.Unlock()

		keep := false
		if running {
			keep = age < loginSessionTTL+30*time.Second
		} else {
			keep = age < 180*time.Second
		}
		if !keep {
			h.signalKill()
			delete(m.loginSessions, id)
		}
	}
}

func stripAnsi(s string) string {
	return ansiRe.ReplaceAllString(s, "")
}

func extractAuthHints(cleanOutput string) ([]string, []string, []uint16) {
	externalURLs := make([]string, 0)
	localURLs := make([]string, 0)
	codes := make([]string, 0)
	ports := make([]uint16, 0)

	for _, raw := range urlRe.FindAllString(cleanOutput, -1) {
		u := strings.TrimRight(raw, ".,;:")
		if strings.Contains(u, "abc123xyz") || strings.Contains(u, "example-state") {
			continue
		}
		isLocal := strings.HasPrefix(u, "http://127.0.0.1") ||
			strings.HasPrefix(u, "http://localhost") ||
			strings.HasPrefix(u, "https://127.0.0.1") ||
			strings.HasPrefix(u, "https://localhost")
		if isLocal {
			if !containsStr(localURLs, u) {
				localURLs = append(localURLs, u)
			}
		} else if !containsStr(externalURLs, u) {
			externalURLs = append(externalURLs, u)
		}
	}

	for _, cap := range portRe.FindAllStringSubmatch(cleanOutput, -1) {
		if len(cap) < 2 {
			continue
		}
		p, err := strconv.ParseUint(cap[1], 10, 16)
		if err != nil {
			continue
		}
		port := uint16(p)
		if port >= 1024 && !containsUint16(ports, port) {
			ports = append(ports, port)
		}
	}

	for _, cap := range codeRe.FindAllStringSubmatch(cleanOutput, -1) {
		if len(cap) < 2 {
			continue
		}
		c := strings.TrimSpace(cap[1])
		if c != "" && !containsStr(codes, c) {
			codes = append(codes, c)
		}
	}

	externalURLs = append(externalURLs, localURLs...)
	return externalURLs, codes, ports
}

func containsStr(slice []string, target string) bool {
	for _, s := range slice {
		if s == target {
			return true
		}
	}
	return false
}

func containsUint16(slice []uint16, target uint16) bool {
	for _, v := range slice {
		if v == target {
			return true
		}
	}
	return false
}
