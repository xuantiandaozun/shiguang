package devicerelay

import (
	"encoding/json"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/go-chi/chi/v5"

	"shiguang-server/internal/httpx"
)

const (
	cmdTTL           = 1800 * time.Second
	maxActiveCmdJobs = 32
	maxSpecBytes     = 512 * 1024
	maxLiveTailBytes = 32 * 1024
	maxStreamBytes   = 512 * 1024
	maxWaitMS        = uint64(25_000)

	errInvalidCmdMsg = "命令参数无效"
)

type commandJob struct {
	owner           string
	device          string
	secret          string
	startedAt       time.Time
	expires         time.Time
	outputTail      string
	cancelRequested bool
	result          *commandReport
	notify          chan struct{}
}

func (j *commandJob) broadcastLocked() {
	close(j.notify)
	j.notify = make(chan struct{})
}

type commandReport struct {
	Status     string  `json:"status"`
	ExitCode   *int32  `json:"exit_code"`
	Stdout     string  `json:"stdout"`
	Stderr     string  `json:"stderr"`
	Truncated  bool    `json:"truncated"`
	DurationMS uint64  `json:"duration_ms"`
	Error      *string `json:"error"`
}

type outputChunkReq struct {
	Text string `json:"text"`
}

func validateCommandSpec(raw []byte) (map[string]any, int, string) {
	if len(raw) > maxSpecBytes {
		return nil, http.StatusBadRequest, "命令请求过大"
	}
	var spec map[string]any
	if err := json.Unmarshal(raw, &spec); err != nil || spec == nil {
		return nil, http.StatusBadRequest, errInvalidCmdMsg
	}

	hasCommand := false
	if s, ok := spec["command"].(string); ok && strings.TrimSpace(s) != "" {
		hasCommand = true
	}
	hasArgv := false
	if arr, ok := spec["argv"].([]any); ok && len(arr) > 0 {
		hasArgv = true
	}
	hasPython := false
	if s, ok := spec["python_code"].(string); ok && strings.TrimSpace(s) != "" {
		hasPython = true
	}
	if !hasCommand && !hasArgv && !hasPython {
		return nil, http.StatusBadRequest, "请提供 command、argv 或 python_code"
	}
	if rawTimeout, exists := spec["timeout_secs"]; exists && rawTimeout != nil {
		if f, ok := rawTimeout.(float64); ok && f >= 0 && f == float64(uint64(f)) {
			secs := uint64(f)
			if secs == 0 || secs > 600 {
				return nil, http.StatusBadRequest, "超时时间应在 1 至 600 秒之间"
			}
		}
	}
	return spec, 0, ""
}

func trimTailUTF8(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	start := len(s) - maxBytes
	for start < len(s) && !utf8.RuneStart(s[start]) {
		start++
	}
	return s[start:]
}

func (rl *Relay) authorizedCommandLocked(id string, r *http.Request) (*commandJob, bool) {
	tok := httpx.ExtractBearerToken(r)
	job, ok := rl.commands[id]
	if !ok || !job.expires.After(time.Now()) || tok == "" || tok != job.secret {
		return nil, false
	}
	return job, true
}

func (rl *Relay) handleCreateCommand(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	device := chi.URLParam(r, "id")
	defer r.Body.Close()
	rawBody, err := io.ReadAll(io.LimitReader(r.Body, maxSpecBytes+1))
	if err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidCmdMsg)
		return
	}
	spec, status, msg := validateCommandSpec(rawBody)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	if !rl.hasOnlinePeer(device) {
		httpx.WriteTextError(w, http.StatusServiceUnavailable, errOfflineMsg)
		return
	}

	jobID := uuidSimple()
	secret := uuidSimple()
	now := time.Now()

	rl.commandsMu.Lock()
	for k, j := range rl.commands {
		if !j.expires.After(now) {
			delete(rl.commands, k)
		}
	}
	if len(rl.commands) >= maxActiveCmdJobs {
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, http.StatusTooManyRequests, "命令任务过多")
		return
	}
	rl.commands[jobID] = &commandJob{
		owner:     owner,
		device:    device,
		secret:    secret,
		startedAt: now,
		expires:   now.Add(cmdTTL),
		notify:    make(chan struct{}),
	}
	rl.commandsMu.Unlock()

	resp, status, msg := rl.dispatch(r.Context(), auth, r, device, directoryRequest{
		Path: "",
		Operation: map[string]any{
			"kind":   "run_command",
			"job_id": jobID,
			"secret": secret,
			"spec":   spec,
		},
	})
	if status != 0 {
		rl.commandsMu.Lock()
		delete(rl.commands, jobID)
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, status, msg)
		return
	}
	if accepted, exists := resp["accepted"]; exists {
		if b, ok := accepted.(bool); ok && b {
			httpx.WriteJSON(w, http.StatusOK, map[string]any{
				"job_id":   jobID,
				"accepted": true,
			})
			return
		}
		rl.commandsMu.Lock()
		delete(rl.commands, jobID)
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, http.StatusTooManyRequests, "设备当前并行命令过多或拒绝执行")
		return
	}

	rl.commandsMu.Lock()
	delete(rl.commands, jobID)
	rl.commandsMu.Unlock()
	httpx.WriteTextError(w, http.StatusBadGateway, "设备端版本过旧，不支持命令执行，请更新设备端")
}

func (rl *Relay) handleAppendCommandOutput(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	var chunk outputChunkReq
	if err := httpx.DecodeJSON(r, &chunk); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidCmdMsg)
		return
	}
	if len(chunk.Text) > 64*1024 {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidCmdMsg)
		return
	}

	rl.commandsMu.Lock()
	job, ok := rl.authorizedCommandLocked(id, r)
	if !ok {
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	if job.result != nil {
		rl.commandsMu.Unlock()
		w.WriteHeader(http.StatusNoContent)
		return
	}
	job.outputTail = trimTailUTF8(job.outputTail+chunk.Text, maxLiveTailBytes)
	job.broadcastLocked()
	rl.commandsMu.Unlock()

	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleReportCommand(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	var data commandReport
	if err := httpx.DecodeJSON(r, &data); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidCmdMsg)
		return
	}
	if len(data.Stdout) > maxStreamBytes ||
		len(data.Stderr) > maxStreamBytes ||
		(data.Error != nil && len(*data.Error) > 8192) {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidCmdMsg)
		return
	}

	rl.commandsMu.Lock()
	job, ok := rl.authorizedCommandLocked(id, r)
	if !ok {
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	if job.result != nil {
		rl.commandsMu.Unlock()
		w.WriteHeader(http.StatusNoContent)
		return
	}
	job.result = &data
	job.broadcastLocked()
	rl.commandsMu.Unlock()

	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleCommandStatus(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")

	var waitMS uint64
	if raw := strings.TrimSpace(r.URL.Query().Get("wait_ms")); raw != "" {
		if parsed, err := strconv.ParseUint(raw, 10, 64); err == nil {
			waitMS = parsed
		}
	}
	if waitMS > maxWaitMS {
		waitMS = maxWaitMS
	}
	deadline := time.Now().Add(time.Duration(waitMS) * time.Millisecond)

	for {
		rl.commandsMu.Lock()
		job, ok := rl.commands[id]
		if !ok || job.owner != owner || !job.expires.After(time.Now()) {
			rl.commandsMu.Unlock()
			httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
			return
		}
		elapsedMS := uint64(time.Since(job.startedAt).Milliseconds())
		if job.result != nil {
			res := *job.result
			tail := job.outputTail
			rl.commandsMu.Unlock()
			httpx.WriteJSON(w, http.StatusOK, map[string]any{
				"finished":    true,
				"status":      res.Status,
				"exit_code":   res.ExitCode,
				"stdout":      res.Stdout,
				"stderr":      res.Stderr,
				"truncated":   res.Truncated,
				"duration_ms": res.DurationMS,
				"error":       res.Error,
				"elapsed_ms":  elapsedMS,
				"output_tail": tail,
			})
			return
		}
		statusLabel := "running"
		if job.cancelRequested {
			statusLabel = "cancelling"
		}
		snapshot := map[string]any{
			"finished":    false,
			"status":      statusLabel,
			"elapsed_ms":  elapsedMS,
			"output_tail": job.outputTail,
		}
		deviceID := job.device
		notifyCh := job.notify
		rl.commandsMu.Unlock()

		if !rl.hasOnlinePeer(deviceID) {
			httpx.WriteTextError(w, http.StatusServiceUnavailable, errOfflineMsg)
			return
		}

		now := time.Now()
		if !now.Before(deadline) {
			httpx.WriteJSON(w, http.StatusOK, snapshot)
			return
		}
		step := deadline.Sub(now)
		if step > time.Second {
			step = time.Second
		}
		timer := time.NewTimer(step)
		select {
		case <-notifyCh:
			timer.Stop()
		case <-timer.C:
		case <-r.Context().Done():
			timer.Stop()
			return
		}
	}
}

func (rl *Relay) handleCancelCommand(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")

	rl.commandsMu.Lock()
	job, ok := rl.commands[id]
	if !ok || job.owner != owner || !job.expires.After(time.Now()) {
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	job.cancelRequested = true
	deviceID := job.device
	alreadyDone := job.result != nil
	job.broadcastLocked()
	rl.commandsMu.Unlock()

	if !alreadyDone {
		_, _, _ = rl.dispatch(r.Context(), auth, r, deviceID, directoryRequest{
			Path: "",
			Operation: map[string]any{
				"kind":   "cancel_command",
				"job_id": id,
			},
		})
	}

	rl.commandsMu.Lock()
	if j, ok := rl.commands[id]; ok {
		j.broadcastLocked()
	}
	rl.commandsMu.Unlock()

	httpx.WriteJSON(w, http.StatusOK, map[string]any{"cancelled": true})
}

func (rl *Relay) handleFinishCommand(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")

	rl.commandsMu.Lock()
	job, ok := rl.commands[id]
	if !ok || job.owner != owner {
		rl.commandsMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	delete(rl.commands, id)
	rl.commandsMu.Unlock()

	w.WriteHeader(http.StatusNoContent)
}
