package devicerelay

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/gorilla/websocket"
	"golang.org/x/crypto/blake2b"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/httpx"
)

type testAuth struct {
	bootstrap string
	publicURL string
	tokens    map[string]string
}

func (a *testAuth) Authenticate(r *http.Request, queryToken string) (string, bool) {
	tok := httpx.ExtractBearerToken(r)
	if tok == "" {
		tok = strings.TrimSpace(queryToken)
	}
	if tok == "" {
		return "", false
	}
	if tok == a.bootstrap {
		return "web-admin", true
	}
	owner, ok := a.tokens[tok]
	return owner, ok
}

func (a *testAuth) BootstrapToken() string { return a.bootstrap }
func (a *testAuth) PublicURL() string      { return a.publicURL }

func makeTestMinisignPair(t *testing.T) (string, ed25519.PrivateKey, [8]byte) {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	var keyID [8]byte
	if _, err := rand.Read(keyID[:]); err != nil {
		t.Fatal(err)
	}
	rawPK := make([]byte, 42)
	rawPK[0] = 'E'
	rawPK[1] = 'd'
	copy(rawPK[2:10], keyID[:])
	copy(rawPK[10:42], pub)
	pkText := fmt.Sprintf(
		"untrusted comment: minisign public key: %016X\n%s\n",
		binary.LittleEndian.Uint64(keyID[:]),
		base64.StdEncoding.EncodeToString(rawPK),
	)
	return pkText, priv, keyID
}

func signTestMinisign(priv ed25519.PrivateKey, keyID [8]byte, data []byte, prehashed bool, trustedComment string) string {
	var payload []byte
	alg := [2]byte{'E', 'd'}
	if prehashed {
		alg = [2]byte{'E', 'D'}
		sum := blake2b.Sum512(data)
		payload = sum[:]
	} else {
		payload = data
	}
	sig := ed25519.Sign(priv, payload)
	rawSig := make([]byte, 74)
	rawSig[0] = alg[0]
	rawSig[1] = alg[1]
	copy(rawSig[2:10], keyID[:])
	copy(rawSig[10:74], sig)

	globalMsg := append(append([]byte{}, sig...), []byte(trustedComment)...)
	globalSig := ed25519.Sign(priv, globalMsg)

	sigText := fmt.Sprintf(
		"untrusted comment: signature from test\n%s\ntrusted comment: %s\n%s\n",
		base64.StdEncoding.EncodeToString(rawSig),
		trustedComment,
		base64.StdEncoding.EncodeToString(globalSig),
	)
	return base64.StdEncoding.EncodeToString([]byte(sigText))
}

func TestMinisignVerification(t *testing.T) {
	// Verify embedded production public key parses with expected key ID.
	pk, err := decodeMinisignPublicKey(releasePublicKey)
	if err != nil {
		t.Fatalf("decode embedded key failed: %v", err)
	}
	if got := fmt.Sprintf("%016X", binary.LittleEndian.Uint64(pk.keyID[:])); got != "3DC4B567B010B6B3" {
		t.Fatalf("unexpected embedded key ID: %s", got)
	}

	pkText, priv, keyID := makeTestMinisignPair(t)
	sha := strings.Repeat("a", 64)
	validManifest := fmt.Sprintf(
		`{"product":"shiguang-device-windows-x86_64","version":"1.2.3-beta.1+build.42","sha256":"%s","size":1048576}`,
		sha,
	)

	// 1. Prehashed ("ED") signature succeeds
	sigPre := signTestMinisign(priv, keyID, []byte(validManifest), true, "timestamp:1700000000")
	rel, err := verifyReleaseWithKey(pkText, validManifest, sigPre)
	if err != nil {
		t.Fatalf("prehashed verify failed: %v", err)
	}
	if rel.Version != "1.2.3-beta.1+build.42" || rel.Size != 1048576 {
		t.Fatalf("unexpected release: %+v", rel)
	}

	// 2. Legacy ("Ed") signature succeeds
	sigLegacy := signTestMinisign(priv, keyID, []byte(validManifest), false, "timestamp:1700000000")
	rel2, err := verifyReleaseWithKey(pkText, validManifest, sigLegacy)
	if err != nil {
		t.Fatalf("legacy verify failed: %v", err)
	}
	if rel2.Version != "1.2.3-beta.1+build.42" {
		t.Fatalf("unexpected legacy release: %+v", rel2)
	}

	// 3. Tampered manifest fails
	if _, err := verifyReleaseWithKey(pkText, validManifest+" ", sigPre); err == nil {
		t.Fatal("expected tampered manifest to fail")
	}

	// 4. Wrong key ID fails
	wrongKeyID := keyID
	wrongKeyID[0] ^= 0xff
	sigWrongID := signTestMinisign(priv, wrongKeyID, []byte(validManifest), true, "t")
	if _, err := verifyReleaseWithKey(pkText, validManifest, sigWrongID); err == nil {
		t.Fatal("expected mismatched key ID to fail")
	}

	// 5. Unknown JSON field rejected
	unknownManifest := fmt.Sprintf(
		`{"product":"shiguang-device-windows-x86_64","version":"1.2.3","sha256":"%s","size":100,"extra":1}`,
		sha,
	)
	sigUnknown := signTestMinisign(priv, keyID, []byte(unknownManifest), true, "t")
	if _, err := verifyReleaseWithKey(pkText, unknownManifest, sigUnknown); err == nil {
		t.Fatal("expected unknown field manifest to fail")
	}

	// 6. Invalid semver rejected
	badVerManifest := fmt.Sprintf(
		`{"product":"shiguang-device-windows-x86_64","version":"01.2.3","sha256":"%s","size":100}`,
		sha,
	)
	sigBadVer := signTestMinisign(priv, keyID, []byte(badVerManifest), true, "t")
	if _, err := verifyReleaseWithKey(pkText, badVerManifest, sigBadVer); err == nil {
		t.Fatal("expected invalid semver manifest to fail")
	}

	// 7. Wrong product rejected
	badProdManifest := fmt.Sprintf(
		`{"product":"other-product","version":"1.2.3","sha256":"%s","size":100}`,
		sha,
	)
	sigBadProd := signTestMinisign(priv, keyID, []byte(badProdManifest), true, "t")
	if _, err := verifyReleaseWithKey(pkText, badProdManifest, sigBadProd); err == nil {
		t.Fatal("expected wrong product manifest to fail")
	}
}

func setupTestServer(t *testing.T) (*httptest.Server, *Relay, *testAuth, string) {
	t.Helper()
	dir := t.TempDir()
	relay, err := Open(dir)
	if err != nil {
		t.Fatalf("Open relay failed: %v", err)
	}
	t.Cleanup(func() { _ = relay.Close() })

	auth := &testAuth{
		bootstrap: "boot_secret_123",
		publicURL: "https://example.com",
		tokens: map[string]string{
			"ctrl_tok_1": "ctrl-01",
			"web_tok_1":  "web:ctrl-01",
		},
	}
	r := chi.NewRouter()
	r.Route("/api/v1", func(api chi.Router) {
		relay.RegisterRoutes(api, auth)
	})
	srv := httptest.NewServer(r)
	t.Cleanup(srv.Close)
	return srv, relay, auth, dir
}

func doReq(t *testing.T, method, url, bearer string, body any) *http.Response {
	t.Helper()
	var rdr io.Reader
	if body != nil {
		switch v := body.(type) {
		case []byte:
			rdr = bytes.NewReader(v)
		default:
			b, err := json.Marshal(v)
			if err != nil {
				t.Fatal(err)
			}
			rdr = bytes.NewReader(b)
		}
	}
	req, err := http.NewRequest(method, url, rdr)
	if err != nil {
		t.Fatal(err)
	}
	if bearer != "" {
		req.Header.Set("Authorization", "Bearer "+bearer)
	}
	if body != nil {
		if _, isBytes := body.([]byte); !isBytes {
			req.Header.Set("Content-Type", "application/json")
		}
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	return resp
}

func decodeBody(t *testing.T, resp *http.Response) map[string]any {
	t.Helper()
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	var out map[string]any
	if err := json.Unmarshal(raw, &out); err != nil {
		t.Fatalf("unmarshal failed (%d): %s: %v", resp.StatusCode, string(raw), err)
	}
	return out
}

func TestRelayDevicesGroupsAndClientDownload(t *testing.T) {
	srv, _, _, dir := setupTestServer(t)
	base := srv.URL + "/api/v1/device-relay"

	// Web admin cannot access controller endpoints (403).
	resp := doReq(t, "GET", base+"/devices", "boot_secret_123", nil)
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for web-admin, got %d", resp.StatusCode)
	}
	resp = doReq(t, "GET", base+"/devices", "web_tok_1", nil)
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for web: token, got %d", resp.StatusCode)
	}

	// Register requires bootstrap token.
	resp = doReq(t, "POST", base+"/register", "ctrl_tok_1", map[string]any{"name": "PC-1"})
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 with non-bootstrap token, got %d", resp.StatusCode)
	}

	resp = doReq(t, "POST", base+"/register", "boot_secret_123", map[string]any{"name": "办公电脑"})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("register failed: %d", resp.StatusCode)
	}
	reg := decodeBody(t, resp)
	devID := reg["id"].(string)
	devToken := reg["token"].(string)
	if !strings.HasPrefix(devToken, "sgr_") || len(devToken) != 68 {
		t.Fatalf("unexpected token format: %s", devToken)
	}

	// Group management: create, duplicate conflict, rename, move, delete.
	resp = doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{"kind": "group", "name": "实验室"})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("create group failed: %d", resp.StatusCode)
	}
	resp.Body.Close()

	resp = doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{"kind": "group", "name": "实验室"})
	resp.Body.Close()
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("expected 409 on duplicate group, got %d", resp.StatusCode)
	}

	list := decodeBody(t, doReq(t, "GET", base+"/devices", "ctrl_tok_1", nil))
	groups := list["groups"].([]any)
	if len(groups) != 1 {
		t.Fatalf("expected 1 group, got %d", len(groups))
	}
	groupID := groups[0].(map[string]any)["id"].(string)

	// Move device into group
	resp = doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{"kind": "move", "id": devID, "group": groupID})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("move failed: %d", resp.StatusCode)
	}
	resp.Body.Close()

	list = decodeBody(t, doReq(t, "GET", base+"/devices", "ctrl_tok_1", nil))
	dev0 := list["devices"].([]any)[0].(map[string]any)
	if dev0["group_id"] != groupID {
		t.Fatalf("expected group_id %s, got %v", groupID, dev0["group_id"])
	}

	// Delete group -> device group_id becomes null via ON DELETE SET NULL
	resp = doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{"kind": "delete_group", "id": groupID})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("delete_group failed: %d", resp.StatusCode)
	}
	resp.Body.Close()

	list = decodeBody(t, doReq(t, "GET", base+"/devices", "ctrl_tok_1", nil))
	dev0 = list["devices"].([]any)[0].(map[string]any)
	if dev0["group_id"] != nil {
		t.Fatalf("expected group_id nil after group deletion, got %v", dev0["group_id"])
	}

	// Client info when missing
	info := decodeBody(t, doReq(t, "GET", base+"/client-info", "ctrl_tok_1", nil))
	if info["available"] != false {
		t.Fatalf("expected available=false, got %v", info)
	}

	// Place fake client binary and test info, link creation, and download
	dlDir := filepath.Join(dir, "downloads")
	if err := os.MkdirAll(dlDir, 0o755); err != nil {
		t.Fatal(err)
	}
	exeBytes := []byte("MZ-fake-shiguang-device-binary")
	if err := os.WriteFile(filepath.Join(dlDir, "shiguang-device.exe"), exeBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	info = decodeBody(t, doReq(t, "GET", base+"/client-info", "ctrl_tok_1", nil))
	if info["available"] != true || info["sha256"] != crypto.SHA256Hex(exeBytes) {
		t.Fatalf("unexpected client-info: %v", info)
	}

	linkResp := doReq(t, "POST", base+"/client-download-link", "ctrl_tok_1", map[string]any{"ttl_hours": 2})
	if linkResp.StatusCode != http.StatusOK {
		t.Fatalf("create download link failed: %d", linkResp.StatusCode)
	}
	link := decodeBody(t, linkResp)
	dlPath := link["path"].(string)
	if !strings.HasPrefix(dlPath, "/api/v1/device-relay/client-download?token=sgdl_") {
		t.Fatalf("unexpected dl path: %s", dlPath)
	}

	dlResp := doReq(t, "GET", srv.URL+dlPath, "", nil)
	if dlResp.StatusCode != http.StatusOK {
		t.Fatalf("download via token failed: %d", dlResp.StatusCode)
	}
	gotExe, _ := io.ReadAll(dlResp.Body)
	dlResp.Body.Close()
	if !bytes.Equal(gotExe, exeBytes) {
		t.Fatalf("downloaded exe mismatch")
	}

	// Only explicit invitations allow registration. Download retries must not consume one.
	issue := func() string {
		return decodeBody(t, doReq(t, "POST", base+"/client-download-link", "ctrl_tok_1", map[string]any{"invite": true}))["path"].(string)
	}
	path := issue()
	if path == issue() {
		t.Fatal("invitation was reused")
	}
	var key string
	for i := 0; i < 2; i++ {
		download := doReq(t, "GET", srv.URL+path, "", nil)
		body, _ := io.ReadAll(download.Body)
		download.Body.Close()
		filename := download.Header.Get("Content-Disposition")
		code := strings.TrimSuffix(strings.TrimPrefix(filename, `attachment; filename="shiguang-device-`), `.exe"`)
		if !bytes.Equal(body, exeBytes) || !strings.HasPrefix(code, "sgjoin_") || (i > 0 && code != key) {
			t.Fatal("unexpected invite download")
		}
		key = code
	}
	for _, tc := range []struct {
		key, name string
		status    int
	}{
		{invitation(strings.Split(dlPath, "token=")[1]), "legacy", 401},
		{key, "", 400}, {key, "invited", 200}, {key, "replay", 401},
	} {
		r := doReq(t, "POST", base+"/register", tc.key, map[string]any{"name": tc.name})
		r.Body.Close()
		if r.StatusCode != tc.status {
			t.Fatalf("registration %q: %d", tc.name, r.StatusCode)
		}
	}
	spent := doReq(t, "GET", srv.URL+path, "", nil)
	spent.Body.Close()
	if spent.StatusCode != 401 {
		t.Fatal("spent link still works")
	}

	// Revoke device
	resp = doReq(t, "DELETE", base+"/devices/"+devID, "ctrl_tok_1", nil)
	resp.Body.Close()
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("revoke failed: %d", resp.StatusCode)
	}
}

func TestRelayWSCommandsTransfersAndManagementEndToEnd(t *testing.T) {
	srv, _, _, _ := setupTestServer(t)
	base := srv.URL + "/api/v1/device-relay"
	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http") + "/api/v1/device-relay/ws"

	// Register target device
	reg := decodeBody(t, doReq(t, "POST", base+"/register", "boot_secret_123", map[string]any{"name": "目标电脑"}))
	devID := reg["id"].(string)
	devToken := reg["token"].(string)

	// Connect legacy simulated worker (without x-device-version)
	hdr := http.Header{}
	hdr.Set("Authorization", "Bearer "+devToken)
	ws, _, err := websocket.DefaultDialer.Dial(wsURL, hdr)
	if err != nil {
		t.Fatalf("ws dial failed: %v", err)
	}

	var cancelled atomic.Bool
	workerDone := make(chan struct{})
	go func() {
		defer close(workerDone)
		for {
			_, msg, err := ws.ReadMessage()
			if err != nil {
				return
			}
			var req map[string]any
			if err := json.Unmarshal(msg, &req); err != nil {
				return
			}
			op, _ := req["operation"].(map[string]any)
			if op == nil {
				// directory listing
				_ = ws.WriteJSON(map[string]any{
					"entries":   []any{map[string]any{"name": "notes.txt", "directory": false, "size": 12}},
					"truncated": false,
					"error":     nil,
				})
				continue
			}
			switch op["kind"] {
			case "read_text":
				_ = ws.WriteJSON(map[string]any{
					"operation": "read_text",
					"text":      "hello world",
				})
			case "recycle":
				_ = ws.WriteJSON(map[string]any{"recycled": true})
			case "transfer":
				tkt := op["ticket"].(map[string]any)
				tID := tkt["id"].(string)
				secret := tkt["secret"].(string)
				_ = ws.WriteJSON(map[string]any{"accepted": true})
				go func() {
					// Fetch uploaded small blob, report progress and completion
					r1, _ := http.NewRequest("GET", base+"/blob/"+tID, nil)
					r1.Header.Set("Authorization", "Bearer "+secret)
					bResp, err := http.DefaultClient.Do(r1)
					if err != nil {
						return
					}
					data, _ := io.ReadAll(bResp.Body)
					bResp.Body.Close()

					r2, _ := http.NewRequest("PUT", base+"/transfers/"+tID+"/progress", bytes.NewReader([]byte(fmt.Sprintf("%d", len(data)))))
					r2.Header.Set("Authorization", "Bearer "+secret)
					r2.Header.Set("Content-Type", "application/json")
					if pResp, err := http.DefaultClient.Do(r2); err == nil {
						pResp.Body.Close()
					}

					repBody, _ := json.Marshal(map[string]any{"hash": crypto.SHA256Hex(data), "error": nil})
					r3, _ := http.NewRequest("POST", base+"/transfers/"+tID+"/report", bytes.NewReader(repBody))
					r3.Header.Set("Authorization", "Bearer "+secret)
					r3.Header.Set("Content-Type", "application/json")
					if rResp, err := http.DefaultClient.Do(r3); err == nil {
						rResp.Body.Close()
					}
				}()
			case "run_command":
				jobID := op["job_id"].(string)
				secret := op["secret"].(string)
				spec := op["spec"].(map[string]any)
				mode, _ := spec["command"].(string)
				_ = ws.WriteJSON(map[string]any{"accepted": true})
				if mode == "quick" {
					go func() {
						time.Sleep(60 * time.Millisecond)
						outBody, _ := json.Marshal(map[string]any{"text": "partial\n"})
						r1, _ := http.NewRequest("POST", base+"/commands/"+jobID+"/output", bytes.NewReader(outBody))
						r1.Header.Set("Authorization", "Bearer "+secret)
						r1.Header.Set("Content-Type", "application/json")
						if resp, err := http.DefaultClient.Do(r1); err == nil {
							resp.Body.Close()
						}
						repBody, _ := json.Marshal(map[string]any{
							"status":      "done",
							"exit_code":   0,
							"stdout":      "hello from target\n",
							"stderr":      "",
							"truncated":   false,
							"duration_ms": 60,
							"error":       nil,
						})
						r2, _ := http.NewRequest("POST", base+"/commands/"+jobID+"/report", bytes.NewReader(repBody))
						r2.Header.Set("Authorization", "Bearer "+secret)
						r2.Header.Set("Content-Type", "application/json")
						if resp, err := http.DefaultClient.Do(r2); err == nil {
							resp.Body.Close()
						}
					}()
				}
			case "cancel_command":
				cancelled.Store(true)
				_ = ws.WriteJSON(map[string]any{"cancelled": true})
			default:
				_ = ws.WriteJSON(map[string]any{"error": "unexpected"})
			}
		}
	}()

	// Wait until peer appears online
	for i := 0; i < 40; i++ {
		list := decodeBody(t, doReq(t, "GET", base+"/devices", "ctrl_tok_1", nil))
		devs := list["devices"].([]any)
		if devs[0].(map[string]any)["online"] == true {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}

	// Directory listing
	dirRes := decodeBody(t, doReq(t, "POST", base+"/devices/"+devID+"/directory", "ctrl_tok_1", map[string]any{"path": "C:\\"}))
	if len(dirRes["entries"].([]any)) != 1 {
		t.Fatalf("unexpected directory entries: %v", dirRes)
	}

	// Text operation
	txtRes := decodeBody(t, doReq(t, "POST", base+"/devices/"+devID+"/text", "ctrl_tok_1", map[string]any{
		"path":      "C:\\notes.txt",
		"operation": map[string]any{"kind": "read_text"},
	}))
	if txtRes["text"] != "hello world" {
		t.Fatalf("unexpected text op response: %v", txtRes)
	}

	// Recycle
	recRes := decodeBody(t, doReq(t, "POST", base+"/devices/"+devID+"/recycle", "ctrl_tok_1", map[string]any{"path": "C:\\tmp.txt"}))
	if recRes["recycled"] != true {
		t.Fatalf("unexpected recycle response: %v", recRes)
	}

	// Small direct blob transfer upload flow
	payload := []byte("small transfer file content")
	payloadHash := crypto.SHA256Hex(payload)
	tkt := decodeBody(t, doReq(t, "POST", base+"/devices/"+devID+"/transfers", "ctrl_tok_1", map[string]any{
		"path":     "C:\\dest.txt",
		"size":     len(payload),
		"download": false,
	}))
	tID := tkt["id"].(string)
	tSecret := tkt["secret"].(string)

	putResp := doReq(t, "PUT", base+"/blob/"+tID, tSecret, payload)
	putResp.Body.Close()
	if putResp.StatusCode != http.StatusNoContent {
		t.Fatalf("put blob failed: %d", putResp.StatusCode)
	}

	startResp := doReq(t, "POST", base+"/transfers/"+tID, "ctrl_tok_1", map[string]any{"hash": payloadHash})
	if startResp.StatusCode != http.StatusOK {
		t.Fatalf("start transfer failed: %d", startResp.StatusCode)
	}
	startResp.Body.Close()

	var transferDone bool
	for i := 0; i < 40; i++ {
		st := decodeBody(t, doReq(t, "GET", base+"/transfers/"+tID, "ctrl_tok_1", nil))
		if res, ok := st["result"].(map[string]any); ok && res != nil {
			if res["hash"] != payloadHash {
				t.Fatalf("transfer hash mismatch: %v", res)
			}
			transferDone = true
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !transferDone {
		t.Fatal("transfer did not finish in time")
	}
	finResp := doReq(t, "DELETE", base+"/transfers/"+tID, "ctrl_tok_1", nil)
	finResp.Body.Close()
	if finResp.StatusCode != http.StatusNoContent {
		t.Fatalf("finish transfer failed: %d", finResp.StatusCode)
	}

	// Command long-poll & cancel
	created := decodeBody(t, doReq(t, "POST", base+"/devices/"+devID+"/commands", "ctrl_tok_1", map[string]any{"command": "quick"}))
	jobID := created["job_id"].(string)

	t0 := time.Now()
	poll := decodeBody(t, doReq(t, "GET", base+"/commands/"+jobID+"?wait_ms=10000", "ctrl_tok_1", nil))
	if time.Since(t0) > 2*time.Second {
		t.Fatalf("long-poll took too long: %v", time.Since(t0))
	}
	if poll["finished"] != true || poll["status"] != "done" || poll["stdout"] != "hello from target\n" {
		t.Fatalf("unexpected command poll result: %v", poll)
	}
	delCmd := doReq(t, "DELETE", base+"/commands/"+jobID, "ctrl_tok_1", nil)
	delCmd.Body.Close()
	if delCmd.StatusCode != http.StatusNoContent {
		t.Fatalf("delete command failed: %d", delCmd.StatusCode)
	}

	// Cancel running command
	created2 := decodeBody(t, doReq(t, "POST", base+"/devices/"+devID+"/commands", "ctrl_tok_1", map[string]any{"command": "hang"}))
	job2 := created2["job_id"].(string)
	cancelRes := decodeBody(t, doReq(t, "POST", base+"/commands/"+job2+"/cancel", "ctrl_tok_1", nil))
	if cancelRes["cancelled"] != true || !cancelled.Load() {
		t.Fatalf("cancel failed: %v cancelled=%v", cancelRes, cancelled.Load())
	}

	// Disconnect legacy worker and test queued management delivery on upgraded reconnect.
	_ = ws.Close()
	<-workerDone

	rResp := doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{"kind": "rename", "id": devID, "name": "新名称"})
	rResp.Body.Close()
	if rResp.StatusCode != http.StatusOK {
		t.Fatalf("manage rename failed: %d", rResp.StatusCode)
	}

	// Stale PUT /name from old agent must not overwrite pending controller rename.
	oldResp := doReq(t, "PUT", base+"/name", devToken, map[string]any{"name": "旧名称"})
	oldResp.Body.Close()
	if oldResp.StatusCode != http.StatusNoContent {
		t.Fatalf("PUT /name failed: %d", oldResp.StatusCode)
	}

	// Unsigned update must be rejected with 400.
	unsigResp := doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{
		"kind":      "update",
		"id":        devID,
		"object":    strings.Repeat("a", 32),
		"manifest":  "{}",
		"signature": "invalid",
	})
	unsigResp.Body.Close()
	if unsigResp.StatusCode != http.StatusBadRequest {
		t.Fatalf("expected 400 for unsigned update, got %d", unsigResp.StatusCode)
	}

	// Queue autostart true then false; only latest (false) should be delivered.
	for _, en := range []bool{true, false} {
		aResp := doReq(t, "POST", base+"/manage", "ctrl_tok_1", map[string]any{"kind": "autostart", "id": devID, "enabled": en})
		aResp.Body.Close()
		if aResp.StatusCode != http.StatusOK {
			t.Fatalf("manage autostart failed: %d", aResp.StatusCode)
		}
	}

	// Reconnect with x-device-version: 0.1.0
	hdr2 := http.Header{}
	hdr2.Set("Authorization", "Bearer "+devToken)
	hdr2.Set("X-Device-Version", "0.1.0")
	upgraded, _, err := websocket.DefaultDialer.Dial(wsURL, hdr2)
	if err != nil {
		t.Fatalf("upgraded ws dial failed: %v", err)
	}
	defer upgraded.Close()

	_ = upgraded.SetReadDeadline(time.Now().Add(4 * time.Second))
	for _, expectedKind := range []string{"autostart", "rename"} {
		_, msg, err := upgraded.ReadMessage()
		if err != nil {
			t.Fatalf("read management msg (%s) failed: %v", expectedKind, err)
		}
		var v map[string]any
		if err := json.Unmarshal(msg, &v); err != nil {
			t.Fatal(err)
		}
		action := v["operation"].(map[string]any)["action"].(map[string]any)
		if action["kind"] != expectedKind {
			t.Fatalf("expected kind %s, got %v", expectedKind, action["kind"])
		}
		if expectedKind == "autostart" && action["enabled"] != false {
			t.Fatalf("expected autostart=false, got %v", action["enabled"])
		}
		if expectedKind == "rename" && action["name"] != "新名称" {
			t.Fatalf("expected name 新名称, got %v", action["name"])
		}
		if err := upgraded.WriteJSON(map[string]any{"managed": true, "autostart": false}); err != nil {
			t.Fatal(err)
		}
	}

	// Verify both tasks marked 已完成 and autostart=false persisted.
	var synced bool
	for i := 0; i < 40; i++ {
		list := decodeBody(t, doReq(t, "GET", base+"/devices", "ctrl_tok_1", nil))
		dev := list["devices"].([]any)[0].(map[string]any)
		tasks := dev["tasks"].([]any)
		if len(tasks) == 2 && tasks[1].(map[string]any)["status"] == "已完成" {
			if dev["autostart"] != false {
				t.Fatalf("expected autostart=false, got %v", dev["autostart"])
			}
			synced = true
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !synced {
		t.Fatal("management tasks did not reach 已完成")
	}
}
