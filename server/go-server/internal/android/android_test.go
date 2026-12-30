package android

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/go-chi/chi/v5"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/httpx"
)

type testAuth struct {
	validToken string
}

func (a *testAuth) Authenticate(r *http.Request, queryToken string) (string, bool) {
	tok := httpx.ExtractBearerToken(r)
	if tok == "" {
		tok = strings.TrimSpace(queryToken)
	}
	if tok == a.validToken {
		return "dev-1", true
	}
	return "", false
}

func (a *testAuth) BootstrapToken() string { return "boot" }
func (a *testAuth) PublicURL() string      { return "" }

func setupAndroidTest(t *testing.T) (*httptest.Server, *Manager, string) {
	t.Helper()
	t.Setenv("SHIGUANG_OSS_ACCESS_KEY_ID", "")
	t.Setenv("SHIGUANG_OSS_ACCESS_KEY_SECRET", "")

	dir := t.TempDir()
	mgr := New(dir)
	auth := &testAuth{validToken: "tok_ok"}

	r := chi.NewRouter()
	r.Route("/api/v1", func(api chi.Router) {
		mgr.RegisterRoutes(api, auth)
	})
	srv := httptest.NewServer(r)
	t.Cleanup(srv.Close)
	return srv, mgr, dir
}

func makeFakeAPK(seed byte, size int) []byte {
	b := make([]byte, size)
	b[0] = 'P'
	b[1] = 'K'
	for i := 2; i < len(b); i++ {
		b[i] = byte((int(seed) + i) % 251)
	}
	return b
}

func TestAndroidReleaseLifecycle(t *testing.T) {
	srv, _, dir := setupAndroidTest(t)
	base := srv.URL + "/api/v1/android"

	// 1. Unauthorized rejected
	resp, err := http.Get(base + "/release/latest")
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401, got %d", resp.StatusCode)
	}

	// 2. Empty state
	req, _ := http.NewRequest("GET", base+"/release/latest", nil)
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, err = http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	var latest map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&latest)
	resp.Body.Close()
	if latest["available"] != false {
		t.Fatalf("expected available=false, got %v", latest)
	}

	req, _ = http.NewRequest("GET", base+"/releases", nil)
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, _ = http.DefaultClient.Do(req)
	var list map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&list)
	resp.Body.Close()
	if list["latest"] != nil || len(list["history"].([]any)) != 0 {
		t.Fatalf("unexpected empty list: %v", list)
	}

	// 3. Validation errors on upload
	req, _ = http.NewRequest("POST", base+"/release/upload?version_code=0&version_name=1.0.0", bytes.NewReader(makeFakeAPK(1, 70*1024)))
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, _ = http.DefaultClient.Do(req)
	resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("expected 400 for version_code=0, got %d", resp.StatusCode)
	}

	req, _ = http.NewRequest("POST", base+"/release/upload?version_code=1&version_name=1.0.0", bytes.NewReader([]byte("too-small")))
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, _ = http.DefaultClient.Do(req)
	resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("expected 400 for small apk, got %d", resp.StatusCode)
	}

	// 4. Upload 7 versions -> verify latest, download, and history pruning to 5
	var firstFilename string
	var latestAPK []byte
	for vc := 1; vc <= 7; vc++ {
		apk := makeFakeAPK(byte(vc), 70*1024+vc)
		if vc == 7 {
			latestAPK = apk
		}
		u := fmt.Sprintf("%s/release/upload?version_code=%d&version_name=1.0.%d&notes=release+%d&force_update=%v", base, vc, vc, vc, vc == 7)
		req, _ := http.NewRequest("POST", u, bytes.NewReader(apk))
		req.Header.Set("Authorization", "Bearer tok_ok")
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		if resp.StatusCode != http.StatusOK {
			raw, _ := io.ReadAll(resp.Body)
			resp.Body.Close()
			t.Fatalf("upload %d failed (%d): %s", vc, resp.StatusCode, string(raw))
		}
		var up map[string]any
		_ = json.NewDecoder(resp.Body).Decode(&up)
		resp.Body.Close()
		rel := up["release"].(map[string]any)
		if vc == 1 {
			firstFilename = rel["filename"].(string)
		}
		if rel["storage"] != "local" || rel["sha256"] != crypto.SHA256Hex(apk) {
			t.Fatalf("unexpected upload meta: %v", rel)
		}
	}

	// Oldest file (v1) should have been pruned from disk because keepHistoryFiles == 5 (v7 latest + v6..v2 history).
	if _, err := os.Stat(filepath.Join(dir, "android-releases", firstFilename)); !os.IsNotExist(err) {
		t.Fatalf("expected pruned file %s to be deleted", firstFilename)
	}

	// Verify latest endpoint
	req, _ = http.NewRequest("GET", base+"/release/latest", nil)
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, _ = http.DefaultClient.Do(req)
	latest = nil
	_ = json.NewDecoder(resp.Body).Decode(&latest)
	resp.Body.Close()
	if latest["available"] != true ||
		latest["version_code"].(float64) != 7 ||
		latest["force_update"] != true ||
		latest["download_path"] != "/api/v1/android/release/download?version_code=7" {
		t.Fatalf("unexpected latest: %v", latest)
	}

	// Verify releases list has 5 history entries
	req, _ = http.NewRequest("GET", base+"/releases", nil)
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, _ = http.DefaultClient.Do(req)
	list = nil
	_ = json.NewDecoder(resp.Body).Decode(&list)
	resp.Body.Close()
	if len(list["history"].([]any)) != 5 {
		t.Fatalf("expected 5 history entries, got %d", len(list["history"].([]any)))
	}

	// Download via query token
	resp, err = http.Get(base + "/release/download?token=tok_ok&version_code=7")
	if err != nil {
		t.Fatal(err)
	}
	gotAPK, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("download failed: %d", resp.StatusCode)
	}
	if resp.Header.Get("Content-Type") != "application/vnd.android.package-archive" {
		t.Fatalf("unexpected content-type: %s", resp.Header.Get("Content-Type"))
	}
	if resp.Header.Get("X-Apk-Sha256") != crypto.SHA256Hex(latestAPK) {
		t.Fatalf("unexpected X-Apk-Sha256: %s", resp.Header.Get("X-Apk-Sha256"))
	}
	if !bytes.Equal(gotAPK, latestAPK) {
		t.Fatal("downloaded APK content mismatch")
	}
}

func TestAndroidOSSRedirect(t *testing.T) {
	srv, mgr, _ := setupAndroidTest(t)
	t.Setenv("SHIGUANG_OSS_ACCESS_KEY_ID", "test-ak")
	t.Setenv("SHIGUANG_OSS_ACCESS_KEY_SECRET", "test-sk")

	ossKey := "device-updates/shiguang-android-v2.0.0-20.bin"
	idx := releaseIndex{
		Latest: &ReleaseMeta{
			VersionCode: 20,
			VersionName: "2.0.0",
			Filename:    "shiguang-android-v2.0.0-20.apk",
			Size:        123456,
			SHA256:      strings.Repeat("b", 64),
			PublishedAt: "2026-01-01T00:00:00Z",
			Storage:     "oss",
			OSSKey:      &ossKey,
		},
		History: []ReleaseMeta{},
	}
	if err := mgr.saveIndexLocked(&idx); err != nil {
		t.Fatal(err)
	}

	base := srv.URL + "/api/v1/android"
	req, _ := http.NewRequest("GET", base+"/release/latest", nil)
	req.Header.Set("Authorization", "Bearer tok_ok")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	var latest map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&latest)
	resp.Body.Close()
	dlPath, _ := latest["download_path"].(string)
	if !strings.HasPrefix(dlPath, "https://") || !strings.Contains(dlPath, "x-oss-signature=") {
		t.Fatalf("expected presigned OSS URL, got %q", dlPath)
	}

	// Download should return 307 Temporary Redirect without following redirect.
	noFollow := &http.Client{
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			return http.ErrUseLastResponse
		},
	}
	resp, err = noFollow.Get(base + "/release/download?token=tok_ok")
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusTemporaryRedirect {
		t.Fatalf("expected 307 redirect, got %d", resp.StatusCode)
	}
	if loc := resp.Header.Get("Location"); !strings.Contains(loc, "x-oss-signature=") {
		t.Fatalf("unexpected redirect location: %q", loc)
	}
}
