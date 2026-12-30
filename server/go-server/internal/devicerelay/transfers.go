package devicerelay

import (
	"io"
	"net/http"
	"sync"
	"time"

	"github.com/go-chi/chi/v5"

	"shiguang-server/internal/httpx"
	"shiguang-server/internal/oss"
	"shiguang-server/internal/protocol"
)

const (
	directTransferThreshold uint64 = 1024 * 1024
	maxTransferSize         uint64 = 5 * 1024 * 1024 * 1024
	transferTTL                    = 7200 * time.Second
	maxActiveTransfers             = 32
	ossSignTTL                     = 3900 * time.Second

	errInvalidTransferMsg = "文件传输任务无效"
	errOSSMsg             = "OSS 中转未配置或签名失败"
)

type transferJob struct {
	owner    string
	device   string
	path     string
	size     uint64
	download bool
	secret   string
	blob     []byte
	started  bool
	result   *transferReport
	expires  time.Time
	progress uint64
}

type createTransferReq struct {
	Path     string `json:"path"`
	Size     uint64 `json:"size"`
	Download bool   `json:"download"`
}

type startTransferReq struct {
	Hash *string `json:"hash"`
}

type transferReport struct {
	Hash  *string `json:"hash"`
	Error *string `json:"error"`
}

func signObject(method, prefix, id string) (string, int, string) {
	cred, ok := oss.LoadFromEnv()
	if !ok {
		return "", http.StatusBadGateway, errOSSMsg
	}
	u, err := oss.PresignV4(cred, method, prefix+"/"+id, ossSignTTL, time.Now())
	if err != nil {
		return "", http.StatusBadGateway, errOSSMsg
	}
	return u, 0, ""
}

func signedTransferObject(method, id string) (string, int, string) {
	return signObject(method, "transfers", id)
}

func makeTransferTicket(id string, size uint64, secret, method string) (map[string]any, int, string) {
	urls := make([]string, 0)
	if size >= directTransferThreshold {
		partCount := (size + protocol.RelayPartSize - 1) / protocol.RelayPartSize
		for part := uint64(0); part < partCount; part++ {
			u, status, msg := signedTransferObject(method, protocol.RelayObject(id, part))
			if status != 0 {
				return nil, status, msg
			}
			urls = append(urls, u)
		}
	}
	// Older builds must reject multi-object jobs instead of accepting only the first part.
	var singleURL *string
	if len(urls) == 1 {
		u := urls[0]
		singleURL = &u
		urls = []string{}
	}
	return map[string]any{
		"id":     id,
		"size":   size,
		"secret": secret,
		"url":    singleURL,
		"parts":  urls,
	}, 0, ""
}

func (rl *Relay) authorizedTransferLocked(id string, r *http.Request) (*transferJob, bool) {
	tok := httpx.ExtractBearerToken(r)
	job, ok := rl.transfers[id]
	if !ok || !job.expires.After(time.Now()) || tok == "" || tok != job.secret {
		return nil, false
	}
	return job, true
}

func (rl *Relay) handleCreateTransfer(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	device := chi.URLParam(r, "id")
	var req createTransferReq
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	if req.Size > maxTransferSize || req.Path == "" || len(req.Path) > 8192 {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	if !rl.hasOnlinePeer(device) {
		httpx.WriteTextError(w, http.StatusServiceUnavailable, errOfflineMsg)
		return
	}

	id := uuidSimple()
	secret := uuidSimple()
	method := "PUT"
	if req.Download {
		method = "GET"
	}
	data, status, msg := makeTransferTicket(id, req.Size, secret, method)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}

	now := time.Now()
	rl.transfersMu.Lock()
	for k, j := range rl.transfers {
		if !j.expires.After(now) {
			delete(rl.transfers, k)
		}
	}
	if len(rl.transfers) >= maxActiveTransfers {
		rl.transfersMu.Unlock()
		httpx.WriteTextError(w, http.StatusTooManyRequests, "传输任务过多")
		return
	}
	rl.transfers[id] = &transferJob{
		owner:    owner,
		device:   device,
		path:     req.Path,
		size:     req.Size,
		download: req.Download,
		secret:   secret,
		expires:  now.Add(transferTTL),
	}
	rl.transfersMu.Unlock()

	httpx.WriteJSON(w, http.StatusOK, data)
}

func (rl *Relay) handlePutBlob(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	defer r.Body.Close()
	body, err := io.ReadAll(io.LimitReader(r.Body, int64(directTransferThreshold)+1))
	if err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}

	rl.transfersMu.Lock()
	defer rl.transfersMu.Unlock()
	job, ok := rl.authorizedTransferLocked(id, r)
	if !ok {
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	if job.size >= directTransferThreshold || job.size != uint64(len(body)) || job.blob != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	job.blob = body
	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleGetBlob(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	rl.transfersMu.Lock()
	job, ok := rl.authorizedTransferLocked(id, r)
	if !ok || job.blob == nil {
		rl.transfersMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	blob := job.blob
	rl.transfersMu.Unlock()

	w.Header().Set("Content-Type", "application/octet-stream")
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(blob)
}

func (rl *Relay) handleStartTransfer(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")
	var req startTransferReq
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}

	rl.transfersMu.Lock()
	job, ok := rl.transfers[id]
	if !ok || job.owner != owner || job.started || !job.expires.After(time.Now()) {
		rl.transfersMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	if !job.download && (req.Hash == nil || len(*req.Hash) != 64) {
		rl.transfersMu.Unlock()
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	job.started = true
	device := job.device
	path := job.path
	size := job.size
	download := job.download
	secret := job.secret
	rl.transfersMu.Unlock()

	method := "GET"
	if download {
		method = "PUT"
	}
	tkt, status, msg := makeTransferTicket(id, size, secret, method)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}

	resp, status, msg := rl.dispatch(r.Context(), auth, r, device, directoryRequest{
		Path: path,
		Operation: map[string]any{
			"kind":     "transfer",
			"ticket":   tkt,
			"download": download,
			"hash":     req.Hash,
		},
	})
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	if accepted, _ := resp["accepted"].(bool); !accepted {
		httpx.WriteTextError(w, http.StatusBadGateway, "设备未接受传输")
		return
	}
	httpx.WriteJSON(w, http.StatusOK, resp)
}

func (rl *Relay) handleProgressTransfer(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	var done uint64
	if err := httpx.DecodeJSON(r, &done); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	rl.transfersMu.Lock()
	defer rl.transfersMu.Unlock()
	job, ok := rl.authorizedTransferLocked(id, r)
	if !ok {
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	if !job.started || done > job.size {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	if done > job.progress {
		job.progress = done
	}
	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleReportTransfer(w http.ResponseWriter, r *http.Request) {
	id := chi.URLParam(r, "id")
	var data transferReport
	if err := httpx.DecodeJSON(r, &data); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	rl.transfersMu.Lock()
	defer rl.transfersMu.Unlock()
	job, ok := rl.authorizedTransferLocked(id, r)
	if !ok {
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	if !job.started ||
		job.result != nil ||
		(data.Error != nil && len(*data.Error) > 4096) ||
		(data.Hash != nil && len(*data.Hash) != 64) {
		httpx.WriteTextError(w, http.StatusBadRequest, errInvalidTransferMsg)
		return
	}
	job.result = &data
	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleTransferStatus(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")

	rl.transfersMu.Lock()
	job, ok := rl.transfers[id]
	if !ok || job.owner != owner || !job.expires.After(time.Now()) {
		rl.transfersMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	result := job.result
	progress := job.progress
	device := job.device
	rl.transfersMu.Unlock()

	if result == nil && !rl.hasOnlinePeer(device) {
		httpx.WriteTextError(w, http.StatusServiceUnavailable, errOfflineMsg)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"result":   result,
		"progress": progress,
	})
}

func (rl *Relay) handleFinishTransfer(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	id := chi.URLParam(r, "id")

	rl.transfersMu.Lock()
	job, ok := rl.transfers[id]
	if !ok || job.owner != owner {
		rl.transfersMu.Unlock()
		httpx.WriteTextError(w, http.StatusNotFound, errUnknownMsg)
		return
	}
	delete(rl.transfers, id)
	rl.transfersMu.Unlock()

	if job.size >= directTransferThreshold {
		partCount := (job.size + protocol.RelayPartSize - 1) / protocol.RelayPartSize
		client := &http.Client{Timeout: 8 * time.Second}
		sem := make(chan struct{}, 12)
		var wg sync.WaitGroup
		var errMu sync.Mutex
		var hadErr bool

		for part := uint64(0); part < partCount; part++ {
			wg.Add(1)
			sem <- struct{}{}
			go func(p uint64) {
				defer wg.Done()
				defer func() { <-sem }()
				u, st, _ := signedTransferObject("DELETE", protocol.RelayObject(id, p))
				if st != 0 {
					errMu.Lock()
					hadErr = true
					errMu.Unlock()
					return
				}
				delReq, err := http.NewRequest(http.MethodDelete, u, nil)
				if err != nil {
					errMu.Lock()
					hadErr = true
					errMu.Unlock()
					return
				}
				resp, err := client.Do(delReq)
				if err != nil {
					errMu.Lock()
					hadErr = true
					errMu.Unlock()
					return
				}
				_ = resp.Body.Close()
				if resp.StatusCode < 200 || resp.StatusCode >= 300 {
					errMu.Lock()
					hadErr = true
					errMu.Unlock()
				}
			}(part)
		}
		wg.Wait()
		if hadErr {
			httpx.WriteTextError(w, http.StatusBadGateway, errOSSMsg)
			return
		}
	}

	w.WriteHeader(http.StatusNoContent)
}

func (rl *Relay) handleRecycle(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	id := chi.URLParam(r, "id")
	var req directoryRequest
	if err := httpx.DecodeJSON(r, &req); err != nil {
		httpx.WriteTextError(w, http.StatusBadRequest, "路径不正确")
		return
	}
	result, status, msg := rl.dispatch(r.Context(), auth, r, id, directoryRequest{
		Path: req.Path,
		Operation: map[string]any{
			"kind": "recycle",
		},
	})
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	httpx.WriteJSON(w, http.StatusOK, result)
}
