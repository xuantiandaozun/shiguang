package android

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/go-chi/chi/v5"

	"shiguang-server/internal/httpx"
	"shiguang-server/internal/oss"
	"shiguang-server/internal/store"
)

const (
	maxAPKBytes      uint64 = 150 * 1024 * 1024
	minAPKBytes      uint64 = 64 * 1024
	keepHistoryFiles        = 5
	defaultOSSPrefix        = "device-updates"
)

type ReleaseMeta struct {
	VersionCode int32   `json:"version_code"`
	VersionName string  `json:"version_name"`
	Notes       string  `json:"notes"`
	ForceUpdate bool    `json:"force_update"`
	Filename    string  `json:"filename"`
	Size        uint64  `json:"size"`
	SHA256      string  `json:"sha256"`
	PublishedAt string  `json:"published_at"`
	Storage     string  `json:"storage"`
	OSSKey      *string `json:"oss_key,omitempty"`
}

type releaseIndex struct {
	Latest  *ReleaseMeta  `json:"latest"`
	History []ReleaseMeta `json:"history"`
}

type Manager struct {
	dataDir string
	mu      sync.Mutex
}

func New(dataDir string) *Manager {
	return &Manager{dataDir: dataDir}
}

func (m *Manager) RegisterRoutes(r chi.Router, auth httpx.Authenticator) {
	r.Get("/android/release/latest", func(w http.ResponseWriter, req *http.Request) {
		m.handleGetLatest(w, req, auth)
	})
	r.Get("/android/release/download", func(w http.ResponseWriter, req *http.Request) {
		m.handleDownloadAPK(w, req, auth)
	})
	r.Post("/android/release/upload", func(w http.ResponseWriter, req *http.Request) {
		m.handleUploadAPK(w, req, auth)
	})
	r.Get("/android/releases", func(w http.ResponseWriter, req *http.Request) {
		m.handleListReleases(w, req, auth)
	})
}

func authenticate(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator, queryToken string) bool {
	if _, ok := auth.Authenticate(r, queryToken); !ok {
		if httpx.ExtractBearerToken(r) == "" && strings.TrimSpace(queryToken) == "" {
			httpx.WriteError(w, http.StatusUnauthorized, "缺少访问凭证")
		} else {
			httpx.WriteError(w, http.StatusUnauthorized, "访问凭证无效、已吊销或已过期")
		}
		return false
	}
	return true
}

func (m *Manager) releasesDir() string {
	return filepath.Join(m.dataDir, "android-releases")
}

func (m *Manager) indexPath() string {
	return filepath.Join(m.releasesDir(), "index.json")
}

func (m *Manager) loadIndexLocked() releaseIndex {
	idx := releaseIndex{History: []ReleaseMeta{}}
	raw, err := os.ReadFile(m.indexPath())
	if err != nil {
		return idx
	}
	if err := json.Unmarshal(raw, &idx); err != nil {
		return releaseIndex{History: []ReleaseMeta{}}
	}
	if idx.Latest != nil && idx.Latest.Storage == "" {
		idx.Latest.Storage = "local"
	}
	if idx.History == nil {
		idx.History = []ReleaseMeta{}
	}
	for i := range idx.History {
		if idx.History[i].Storage == "" {
			idx.History[i].Storage = "local"
		}
	}
	return idx
}

func (m *Manager) saveIndexLocked(idx *releaseIndex) error {
	dir := m.releasesDir()
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return fmt.Errorf("创建发布目录失败: %w", err)
	}
	tmp := filepath.Join(dir, "index.json.tmp")
	raw, err := json.MarshalIndent(idx, "", "  ")
	if err != nil {
		return err
	}
	if err := os.WriteFile(tmp, raw, 0o644); err != nil {
		return fmt.Errorf("写入版本索引失败: %w", err)
	}
	if err := os.Rename(tmp, m.indexPath()); err != nil {
		return fmt.Errorf("更新版本索引失败: %w", err)
	}
	return nil
}

func signOSSURL(method, objectKey string, expires time.Duration) (string, bool) {
	cred, ok := oss.LoadFromEnv()
	if !ok {
		return "", false
	}
	u, err := oss.PresignV4(cred, method, objectKey, expires, time.Now())
	if err != nil {
		return "", false
	}
	return u, true
}

func sanitizeVer(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	count := 0
	for i := 0; i < len(s) && count < 40; i++ {
		c := s[i]
		isAlphaNum := (c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z')
		if isAlphaNum || c == '.' || c == '-' || c == '_' {
			b.WriteByte(c)
			count++
		}
	}
	return b.String()
}

func (m *Manager) handleGetLatest(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if !authenticate(w, r, auth, "") {
		return
	}
	m.mu.Lock()
	idx := m.loadIndexLocked()
	m.mu.Unlock()

	if idx.Latest == nil {
		httpx.WriteJSON(w, http.StatusOK, map[string]any{"available": false})
		return
	}
	meta := idx.Latest

	var downloadPath string
	if meta.Storage == "oss" {
		if meta.OSSKey == nil || *meta.OSSKey == "" {
			httpx.WriteJSON(w, http.StatusOK, map[string]any{"available": false})
			return
		}
		signed, ok := signOSSURL(http.MethodGet, *meta.OSSKey, 3600*time.Second)
		if !ok {
			httpx.WriteJSON(w, http.StatusOK, map[string]any{"available": false})
			return
		}
		downloadPath = signed
	} else {
		filePath := filepath.Join(m.releasesDir(), meta.Filename)
		info, err := os.Stat(filePath)
		if err != nil || !info.Mode().IsRegular() {
			httpx.WriteJSON(w, http.StatusOK, map[string]any{"available": false})
			return
		}
		downloadPath = fmt.Sprintf("/api/v1/android/release/download?version_code=%d", meta.VersionCode)
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"available":     true,
		"version_code":  meta.VersionCode,
		"version_name":  meta.VersionName,
		"notes":         meta.Notes,
		"force_update":  meta.ForceUpdate,
		"filename":      meta.Filename,
		"size":          meta.Size,
		"sha256":        meta.SHA256,
		"published_at":  meta.PublishedAt,
		"storage":       meta.Storage,
		"download_path": downloadPath,
	})
}

func (m *Manager) handleListReleases(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if !authenticate(w, r, auth, "") {
		return
	}
	m.mu.Lock()
	idx := m.loadIndexLocked()
	m.mu.Unlock()

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"latest":  idx.Latest,
		"history": idx.History,
	})
}

func (m *Manager) handleDownloadAPK(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	q := r.URL.Query()
	queryToken := q.Get("token")
	if !authenticate(w, r, auth, queryToken) {
		return
	}

	var versionCode *int32
	if rawVC := strings.TrimSpace(q.Get("version_code")); rawVC != "" {
		parsed, err := strconv.ParseInt(rawVC, 10, 32)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "version_code 参数无效")
			return
		}
		vc := int32(parsed)
		versionCode = &vc
	}

	m.mu.Lock()
	idx := m.loadIndexLocked()
	m.mu.Unlock()

	var target *ReleaseMeta
	if versionCode != nil {
		if idx.Latest != nil && idx.Latest.VersionCode == *versionCode {
			cp := *idx.Latest
			target = &cp
		} else {
			for i := range idx.History {
				if idx.History[i].VersionCode == *versionCode {
					cp := idx.History[i]
					target = &cp
					break
				}
			}
		}
	} else if idx.Latest != nil {
		cp := *idx.Latest
		target = &cp
	}

	if target == nil {
		httpx.WriteError(w, http.StatusNotFound, "尚未发布 Android 安装包")
		return
	}

	if target.Storage == "oss" {
		if target.OSSKey != nil && *target.OSSKey != "" {
			if signed, ok := signOSSURL(http.MethodGet, *target.OSSKey, 3600*time.Second); ok {
				http.Redirect(w, r, signed, http.StatusTemporaryRedirect)
				return
			}
		}
		httpx.WriteError(w, http.StatusBadGateway, "OSS 下载签名生成失败")
		return
	}

	filePath := filepath.Join(m.releasesDir(), target.Filename)
	f, err := os.Open(filePath)
	if err != nil {
		httpx.WriteError(w, http.StatusNotFound, "APK 文件不存在")
		return
	}
	defer f.Close()

	size := target.Size
	if info, err := f.Stat(); err == nil {
		size = uint64(info.Size())
	}

	h := w.Header()
	h.Set("Content-Type", "application/vnd.android.package-archive")
	h.Set("Content-Length", strconv.FormatUint(size, 10))
	h.Set("Content-Disposition", fmt.Sprintf(`attachment; filename="%s"`, target.Filename))
	h.Set("X-Apk-Sha256", target.SHA256)
	w.WriteHeader(http.StatusOK)
	_, _ = io.Copy(w, f)
}

func (m *Manager) handleUploadAPK(w http.ResponseWriter, r *http.Request, auth httpx.Authenticator) {
	if !authenticate(w, r, auth, "") {
		return
	}

	q := r.URL.Query()
	rawVC := strings.TrimSpace(q.Get("version_code"))
	parsedVC, err := strconv.ParseInt(rawVC, 10, 32)
	if err != nil || parsedVC <= 0 {
		httpx.WriteError(w, http.StatusBadRequest, "version_code 必须大于 0")
		return
	}
	versionCode := int32(parsedVC)

	rawVersionName := strings.TrimSpace(q.Get("version_name"))
	verClean := sanitizeVer(rawVersionName)
	if verClean == "" {
		httpx.WriteError(w, http.StatusBadRequest, "version_name 不能为空")
		return
	}
	notes := strings.TrimSpace(q.Get("notes"))
	forceUpdate := false
	if rawForce := strings.TrimSpace(q.Get("force_update")); rawForce != "" {
		if b, err := strconv.ParseBool(rawForce); err == nil {
			forceUpdate = b
		}
	}

	dir := m.releasesDir()
	if err := os.MkdirAll(dir, 0o755); err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}

	filename := fmt.Sprintf("shiguang-android-v%s-%d.apk", verClean, versionCode)
	tmpPath := filepath.Join(dir, filename+".uploading")
	finalPath := filepath.Join(dir, filename)

	tmpFile, err := os.Create(tmpPath)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}

	defer r.Body.Close()
	hasher := sha256.New()
	buf := make([]byte, 64*1024)
	var total uint64

	for {
		n, readErr := r.Body.Read(buf)
		if n > 0 {
			total += uint64(n)
			if total > maxAPKBytes {
				_ = tmpFile.Close()
				_ = os.Remove(tmpPath)
				httpx.WriteError(w, http.StatusRequestEntityTooLarge, "APK 超过 150MB 限制")
				return
			}
			chunk := buf[:n]
			_, _ = hasher.Write(chunk)
			if _, writeErr := tmpFile.Write(chunk); writeErr != nil {
				_ = tmpFile.Close()
				_ = os.Remove(tmpPath)
				httpx.WriteError(w, http.StatusInternalServerError, writeErr.Error())
				return
			}
		}
		if readErr == io.EOF {
			break
		}
		if readErr != nil {
			_ = tmpFile.Close()
			_ = os.Remove(tmpPath)
			httpx.WriteError(w, http.StatusBadRequest, fmt.Sprintf("读取上传流失败: %v", readErr))
			return
		}
	}
	if err := tmpFile.Sync(); err != nil {
		_ = tmpFile.Close()
		_ = os.Remove(tmpPath)
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if err := tmpFile.Close(); err != nil {
		_ = os.Remove(tmpPath)
		httpx.WriteError(w, http.StatusInternalServerError, err.Error())
		return
	}

	if total < minAPKBytes {
		_ = os.Remove(tmpPath)
		httpx.WriteError(w, http.StatusBadRequest, "上传的文件过小，不是有效的 APK")
		return
	}

	sha256Hex := hex.EncodeToString(hasher.Sum(nil))

	ossPrefix := strings.Trim(strings.TrimSpace(os.Getenv("SHIGUANG_ANDROID_OSS_PREFIX")), "/")
	if ossPrefix == "" {
		ossPrefix = defaultOSSPrefix
	}
	ossKey := fmt.Sprintf("%s/shiguang-android-v%s-%d.bin", ossPrefix, verClean, versionCode)

	storage := "local"
	var storedOSSKey *string

	if putURL, ok := signOSSURL(http.MethodPut, ossKey, 1800*time.Second); ok {
		readFile, err := os.Open(tmpPath)
		if err != nil {
			_ = os.Remove(tmpPath)
			httpx.WriteError(w, http.StatusInternalServerError, err.Error())
			return
		}
		putReq, err := http.NewRequestWithContext(r.Context(), http.MethodPut, putURL, readFile)
		if err != nil {
			_ = readFile.Close()
			_ = os.Remove(tmpPath)
			httpx.WriteError(w, http.StatusInternalServerError, err.Error())
			return
		}
		putReq.ContentLength = int64(total)
		client := &http.Client{Timeout: 300 * time.Second}
		putResp, putErr := client.Do(putReq)
		_ = readFile.Close()
		_ = os.Remove(tmpPath)

		if putErr != nil {
			httpx.WriteError(w, http.StatusBadGateway, fmt.Sprintf("上传阿里云 OSS 网络失败: %v", putErr))
			return
		}
		respBody, _ := io.ReadAll(io.LimitReader(putResp.Body, 4096))
		_ = putResp.Body.Close()
		if putResp.StatusCode < 200 || putResp.StatusCode >= 300 {
			snippet := string(respBody)
			if len([]rune(snippet)) > 200 {
				snippet = string([]rune(snippet)[:200])
			}
			httpx.WriteError(w, http.StatusBadGateway, fmt.Sprintf("上传阿里云 OSS 失败 (%s): %s", putResp.Status, snippet))
			return
		}
		storage = "oss"
		keyCopy := ossKey
		storedOSSKey = &keyCopy
	} else {
		if err := os.Rename(tmpPath, finalPath); err != nil {
			_ = os.Remove(tmpPath)
			httpx.WriteError(w, http.StatusInternalServerError, err.Error())
			return
		}
	}

	meta := ReleaseMeta{
		VersionCode: versionCode,
		VersionName: rawVersionName,
		Notes:       notes,
		ForceUpdate: forceUpdate,
		Filename:    filename,
		Size:        total,
		SHA256:      sha256Hex,
		PublishedAt: store.NowISO(),
		Storage:     storage,
		OSSKey:      storedOSSKey,
	}

	m.mu.Lock()
	idx := m.loadIndexLocked()
	if idx.Latest != nil && idx.Latest.Filename != meta.Filename {
		idx.History = append([]ReleaseMeta{*idx.Latest}, idx.History...)
	}
	filtered := make([]ReleaseMeta, 0, len(idx.History))
	for _, h := range idx.History {
		if h.Filename != meta.Filename {
			filtered = append(filtered, h)
		}
	}
	idx.History = filtered
	for len(idx.History) > keepHistoryFiles {
		old := idx.History[len(idx.History)-1]
		idx.History = idx.History[:len(idx.History)-1]
		if old.Storage != "oss" {
			_ = os.Remove(filepath.Join(dir, old.Filename))
		}
	}
	latestCopy := meta
	idx.Latest = &latestCopy
	saveErr := m.saveIndexLocked(&idx)
	m.mu.Unlock()

	if saveErr != nil {
		httpx.WriteError(w, http.StatusInternalServerError, saveErr.Error())
		return
	}

	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"ok":      true,
		"release": meta,
	})
}
