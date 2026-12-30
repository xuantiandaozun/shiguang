package api

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"shiguang-server/internal/config"
	"shiguang-server/internal/protocol"
)

func TestEndToEndSyncEncryptionTokensAndScheduleGuard(t *testing.T) {
	dir := t.TempDir()
	cfg := config.ForTest(dir, "boot_secret_123")
	srv, err := BuildApp(cfg, false)
	if err != nil {
		t.Fatalf("BuildApp: %v", err)
	}
	defer srv.Close()
	ts := httptest.NewServer(srv.Handler())
	defer ts.Close()

	doJSON := func(method, path, token string, body any) *http.Response {
		t.Helper()
		var rdr *bytes.Reader
		if body != nil {
			b, err := json.Marshal(body)
			if err != nil {
				t.Fatalf("marshal: %v", err)
			}
			rdr = bytes.NewReader(b)
		} else {
			rdr = bytes.NewReader(nil)
		}
		req, err := http.NewRequest(method, ts.URL+path, rdr)
		if err != nil {
			t.Fatalf("new req: %v", err)
		}
		if body != nil {
			req.Header.Set("Content-Type", "application/json")
		}
		if token != "" {
			req.Header.Set("Authorization", "Bearer "+token)
		}
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatalf("http %s %s: %v", method, path, err)
		}
		return resp
	}

	// 0. Health + embedded Web SPA
	resp := doJSON("GET", "/api/v1/health", "", nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("health status=%d", resp.StatusCode)
	}
	var health protocol.HealthResponse
	_ = json.NewDecoder(resp.Body).Decode(&health)
	resp.Body.Close()
	if health.Status != "ok" || health.ServerID == "" {
		t.Fatalf("bad health: %+v", health)
	}

	webResp := doJSON("GET", "/", "", nil)
	if webResp.StatusCode != http.StatusOK {
		t.Fatalf("web index status=%d", webResp.StatusCode)
	}
	webResp.Body.Close()

	// 1. Register device with bootstrap token
	resp = doJSON("POST", "/api/v1/auth/register", "", protocol.RegisterDeviceRequest{
		BootstrapToken: "boot_secret_123",
		DeviceID:       "win-pc-01",
		DeviceName:     "主开发机",
		Platform:       "windows",
		Arch:           "x86_64",
	})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("register status=%d", resp.StatusCode)
	}
	var reg protocol.RegisterDeviceResponse
	_ = json.NewDecoder(resp.Body).Decode(&reg)
	resp.Body.Close()
	if !strings.HasPrefix(reg.DeviceToken, "sgdev_") {
		t.Fatalf("bad device token: %s", reg.DeviceToken)
	}

	// 2. Push sensitive setting + local_device scheduled job
	localJob := protocol.ScheduledJob{
		ID:              "job-local-1",
		Name:            "整理本机桌面",
		Prompt:          "整理桌面",
		CronExpr:        "0 18 * * 5",
		Timezone:        "Asia/Shanghai",
		ExecutionTarget: protocol.TargetLocalDevice,
		MisfirePolicy:   protocol.MisfireRunOnceOnOnline,
		NotifyPolicy:    protocol.NotifyAlwaysDesktop,
		Enabled:         true,
		CreatedAt:       "2026-12-01T10:00:00Z",
		UpdatedAt:       "2026-12-01T10:00:00Z",
	}
	jobRaw, _ := json.Marshal(localJob)
	resp = doJSON("POST", "/api/v1/sync/push", reg.DeviceToken, protocol.SyncPushRequest{
		DeviceID: "win-pc-01",
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncSettings,
				EntityID:  "api_key",
				Op:        protocol.SyncOpUpsert,
				Payload:   json.RawMessage(`"sk-super-secret-999"`),
				UpdatedAt: "2026-12-01T10:00:00Z",
			},
			{
				Namespace: protocol.SyncScheduledJobs,
				EntityID:  localJob.ID,
				Op:        protocol.SyncOpUpsert,
				Payload:   jobRaw,
				UpdatedAt: "2026-12-01T10:00:00Z",
			},
		},
	})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("sync push status=%d", resp.StatusCode)
	}
	var pushRes protocol.SyncPushResponse
	_ = json.NewDecoder(resp.Body).Decode(&pushRes)
	resp.Body.Close()
	if pushRes.Applied != 2 || pushRes.LatestRev != 2 {
		t.Fatalf("unexpected push res: %+v", pushRes)
	}

	// 3. Verify encrypted on disk
	rawDB, err := os.ReadFile(filepath.Join(dir, "shiguang-server.db"))
	if err != nil {
		t.Fatalf("read db: %v", err)
	}
	if strings.Contains(string(rawDB), "sk-super-secret-999") {
		t.Fatalf("plaintext leaked on disk")
	}

	// 4. Pull & verify decrypted
	resp = doJSON("GET", "/api/v1/sync/pull?since_rev=0", reg.DeviceToken, nil)
	var pulled protocol.SyncPullResponse
	_ = json.NewDecoder(resp.Body).Decode(&pulled)
	resp.Body.Close()
	if len(pulled.Items) != 2 || string(pulled.Items[0].Payload) != `"sk-super-secret-999"` {
		t.Fatalf("unexpected pull: %+v", pulled)
	}

	// 5. Server refuses to run local_device schedule
	resp = doJSON("POST", "/api/v1/schedules/job-local-1/run", reg.DeviceToken, nil)
	resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("expected 400 for local_device schedule, got %d", resp.StatusCode)
	}

	// 6. Web link token (24h) + web login
	resp = doJSON("POST", "/api/v1/auth/web-link-token", reg.DeviceToken, map[string]any{})
	var linkTok protocol.CreateWebLinkTokenResponse
	_ = json.NewDecoder(resp.Body).Decode(&linkTok)
	resp.Body.Close()
	if !strings.HasPrefix(linkTok.Token, "sgweb_") || linkTok.TTLHours != 24 {
		t.Fatalf("bad web link token: %+v", linkTok)
	}

	resp = doJSON("POST", "/api/v1/auth/web-login", "", protocol.WebLoginRequest{Token: linkTok.Token})
	var loginRes protocol.WebLoginResponse
	_ = json.NewDecoder(resp.Body).Decode(&loginRes)
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK || loginRes.ExpiresAt == nil {
		t.Fatalf("web login failed: %d %+v", resp.StatusCode, loginRes)
	}

	// 7. Permission isolation: sgweb_ cannot create device invite or register device
	resp = doJSON("POST", "/api/v1/auth/device-invite", linkTok.Token, map[string]any{})
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for web token creating invite, got %d", resp.StatusCode)
	}

	webTokCopy := linkTok.Token
	resp = doJSON("POST", "/api/v1/auth/register", "", protocol.RegisterDeviceRequest{
		InviteToken: &webTokCopy,
		DeviceID:    "win-home-02",
		DeviceName:  "家里电脑",
		Platform:    "windows",
		Arch:        "x86_64",
	})
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for web token register, got %d", resp.StatusCode)
	}

	// 8. One-time device invite works once and fails second time
	resp = doJSON("POST", "/api/v1/auth/device-invite", reg.DeviceToken, map[string]any{"ttl_minutes": 30})
	var invRes protocol.CreateDeviceInviteResponse
	_ = json.NewDecoder(resp.Body).Decode(&invRes)
	resp.Body.Close()
	if !strings.HasPrefix(invRes.InviteToken, "sginv_") {
		t.Fatalf("bad invite token: %+v", invRes)
	}

	invCopy := invRes.InviteToken
	resp = doJSON("POST", "/api/v1/auth/register", "", protocol.RegisterDeviceRequest{
		InviteToken: &invCopy,
		DeviceID:    "win-home-02",
		DeviceName:  "家里电脑",
		Platform:    "windows",
		Arch:        "x86_64",
	})
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("first invite register failed: %d", resp.StatusCode)
	}

	resp = doJSON("POST", "/api/v1/auth/register", "", protocol.RegisterDeviceRequest{
		InviteToken: &invCopy,
		DeviceID:    "win-home-03",
		DeviceName:  "第三台电脑",
		Platform:    "windows",
		Arch:        "x86_64",
	})
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("second invite use must fail with 401, got %d", resp.StatusCode)
	}
}
