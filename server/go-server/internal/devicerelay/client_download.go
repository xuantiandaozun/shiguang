package devicerelay

import (
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/httpx"
)

const (
	clientFilename  = "shiguang-device.exe"
	defaultTTLHours = uint64(24)
	minTTLHours     = uint64(1)
	maxTTLHours     = uint64(168)
)

type createDownloadLinkReq struct {
	TTLHours *uint64 `json:"ttl_hours"`
	Invite   bool    `json:"invite"`
}

type clientFileMeta struct {
	SizeBytes uint64
	SHA256    string
	UpdatedAt *string
}

func (rl *Relay) clientBinaryPath() string {
	if custom := strings.TrimSpace(os.Getenv("SHIGUANG_DEVICE_CLIENT_PATH")); custom != "" {
		return custom
	}
	return filepath.Join(rl.dataDir, "downloads", clientFilename)
}

func inspectClientFile(path string) (*clientFileMeta, error) {
	info, err := os.Stat(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	if !info.Mode().IsRegular() {
		return nil, nil
	}
	f, err := os.Open(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	defer f.Close()

	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return nil, err
	}
	updated := info.ModTime().UTC().Format(time.RFC3339Nano)
	return &clientFileMeta{
		SizeBytes: uint64(info.Size()),
		SHA256:    hex.EncodeToString(h.Sum(nil)),
		UpdatedAt: &updated,
	}, nil
}

func optionalPublicURL(auth httpx.Authenticator) *string {
	u := auth.PublicURL()
	if u == "" {
		return nil
	}
	return &u
}

func (rl *Relay) handleClientInfo(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if _, status, msg := controllerAuth(auth, r); status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	meta, err := inspectClientFile(rl.clientBinaryPath())
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, "读取客户端安装包失败")
		return
	}
	pub := optionalPublicURL(auth)
	if meta != nil {
		httpx.WriteJSON(w, http.StatusOK, map[string]any{
			"available":  true,
			"filename":   clientFilename,
			"size_bytes": meta.SizeBytes,
			"sha256":     meta.SHA256,
			"updated_at": meta.UpdatedAt,
			"public_url": pub,
		})
		return
	}
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"available":  false,
		"filename":   clientFilename,
		"size_bytes": 0,
		"sha256":     nil,
		"updated_at": nil,
		"public_url": pub,
	})
}

func (rl *Relay) handleCreateDownloadLink(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	owner, status, msg := controllerAuth(auth, r)
	if status != 0 {
		httpx.WriteTextError(w, status, msg)
		return
	}
	var req createDownloadLinkReq
	if r.Body != nil {
		_ = httpx.DecodeJSON(r, &req)
	}
	ttl := defaultTTLHours
	if req.TTLHours != nil {
		ttl = *req.TTLHours
	}
	if ttl < minTTLHours {
		ttl = minTTLHours
	}
	if ttl > maxTTLHours {
		ttl = maxTTLHours
	}

	meta, err := inspectClientFile(rl.clientBinaryPath())
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, "读取客户端安装包失败")
		return
	}
	if meta == nil {
		httpx.WriteTextError(w, http.StatusNotFound, "服务端尚未上传目标设备安装包 (shiguang-device.exe)")
		return
	}

	now := time.Now().UTC()
	expiresDT := now.Add(time.Duration(ttl) * time.Hour)
	nowTS := now.Unix()
	expiresTS := expiresDT.Unix()
	token := "sgdl_" + uuidSimple() + uuidSimple()
	pub := optionalPublicURL(auth)
	if req.Invite {
		if pub == nil || !strings.HasPrefix(*pub, "https://") {
			httpx.WriteTextError(w, http.StatusConflict, "请先为设备接入配置 HTTPS 公网地址")
			return
		}
		token = "sgdl2_" + uuidSimple() + uuidSimple()
	}
	tokenHash := downloadHash(token)

	rl.dbMu.Lock()
	_, _ = rl.db.Exec("DELETE FROM relay_download_tokens WHERE expires_at <= ?", nowTS)
	_, err = rl.db.Exec(
		"INSERT INTO relay_download_tokens (token_hash, created_by, expires_at, created_at) VALUES (?, ?, ?, ?)",
		tokenHash, owner, expiresTS, nowTS,
	)
	rl.dbMu.Unlock()
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
		return
	}

	dlPath := "/api/v1/device-relay/client-download?token=" + token
	var fullURL *string
	if pub != nil {
		u := strings.TrimRight(*pub, "/") + dlPath
		fullURL = &u
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"invite":     req.Invite,
		"path":       dlPath,
		"public_url": pub,
		"url":        fullURL,
		"filename":   clientFilename,
		"size_bytes": meta.SizeBytes,
		"sha256":     meta.SHA256,
		"updated_at": meta.UpdatedAt,
		"expires_at": expiresDT.Format(time.RFC3339Nano),
		"ttl_hours":  ttl,
	})
}

// The signed executable is identical for every download. Only the suggested
// filename carries the short-lived invitation; legacy links never grant access.
func invitation(tok string) string {
	return "sgjoin_" + crypto.SHA256Hex([]byte("device-invite:"+tok))
}

func downloadHash(tok string) string {
	if strings.HasPrefix(tok, "sgdl2_") {
		return "invite:" + crypto.SHA256Hex([]byte(invitation(tok)))
	}
	return crypto.SHA256Hex([]byte(tok))
}

func (rl *Relay) verifyDownloadToken(rawToken string) (bool, error) {
	tok := strings.TrimSpace(rawToken)
	if !(strings.HasPrefix(tok, "sgdl_") && len(tok) == 69 || strings.HasPrefix(tok, "sgdl2_") && len(tok) == 70) {
		return false, nil
	}
	nowTS := time.Now().UTC().Unix()
	hash := downloadHash(tok)

	rl.dbMu.Lock()
	defer rl.dbMu.Unlock()
	_, _ = rl.db.Exec("DELETE FROM relay_download_tokens WHERE expires_at <= ?", nowTS)
	var dummy int
	err := rl.db.QueryRow(
		"SELECT 1 FROM relay_download_tokens WHERE token_hash=? AND expires_at > ?",
		hash, nowTS,
	).Scan(&dummy)
	if errors.Is(err, sql.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return true, nil
}

func (rl *Relay) handleDownloadClient(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	tok := strings.TrimSpace(r.URL.Query().Get("token"))
	var authorized bool
	if tok != "" {
		ok, err := rl.verifyDownloadToken(tok)
		if err != nil {
			httpx.WriteTextError(w, http.StatusInternalServerError, errStorageMsg)
			return
		}
		authorized = ok
	} else {
		_, status, _ := controllerAuth(auth, r)
		authorized = status == 0
	}
	if !authorized {
		httpx.WriteTextError(w, http.StatusUnauthorized, "下载链接无效或已过期，请在拾光主端「设备管理」重新获取")
		return
	}

	filePath := rl.clientBinaryPath()
	f, err := os.Open(filePath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			httpx.WriteTextError(w, http.StatusNotFound, "服务端尚未上传目标设备安装包 (shiguang-device.exe)")
			return
		}
		httpx.WriteTextError(w, http.StatusInternalServerError, "无法读取目标设备安装包")
		return
	}
	defer f.Close()

	info, err := f.Stat()
	if err != nil {
		httpx.WriteTextError(w, http.StatusInternalServerError, "无法读取安装包元数据")
		return
	}
	if !info.Mode().IsRegular() {
		httpx.WriteTextError(w, http.StatusNotFound, "服务端尚未上传目标设备安装包 (shiguang-device.exe)")
		return
	}

	h := w.Header()
	h.Set("Content-Type", "application/octet-stream")
	filename := clientFilename
	if strings.HasPrefix(tok, "sgdl2_") {
		filename = "shiguang-device-" + invitation(tok) + ".exe"
	}
	h.Set("Content-Disposition", `attachment; filename="`+filename+`"`)
	h.Set("Content-Length", strconv.FormatInt(info.Size(), 10))
	h.Set("Cache-Control", "private, no-store")
	h.Set("X-Content-Type-Options", "nosniff")
	w.WriteHeader(http.StatusOK)
	_, _ = io.Copy(w, f)
}
