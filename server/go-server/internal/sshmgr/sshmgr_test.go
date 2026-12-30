package sshmgr

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"
	"golang.org/x/crypto/ssh"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

type stubAuth struct {
	token string
}

func (a stubAuth) Authenticate(r *http.Request, queryToken string) (string, bool) {
	if queryToken != "" && queryToken == a.token {
		return "web-admin", true
	}
	if auth := r.Header.Get("Authorization"); auth == "Bearer "+a.token {
		return "web-admin", true
	}
	return "", false
}
func (a stubAuth) BootstrapToken() string { return a.token }
func (a stubAuth) PublicURL() string      { return "http://localhost" }

func newTestManager(t *testing.T) (*Manager, *store.Store, *protocol.EventBus) {
	t.Helper()
	var key [32]byte
	for i := range key {
		key[i] = 7
	}
	st, err := store.Open(t.TempDir(), crypto.NewVault(key))
	if err != nil {
		t.Fatalf("store.Open: %v", err)
	}
	t.Cleanup(func() { _ = st.Close() })
	bus := protocol.NewEventBus()
	return New(st, bus), st, bus
}

func generateTestSSHSigner(t *testing.T) ssh.Signer {
	t.Helper()
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	signer, err := ssh.NewSignerFromKey(priv)
	if err != nil {
		t.Fatalf("NewSignerFromKey: %v", err)
	}
	return signer
}

func TestFormatHostKeyFingerprint(t *testing.T) {
	signer := generateTestSSHSigner(t)
	pub := signer.PublicKey()

	got := FormatHostKeyFingerprint(pub)
	want := ssh.FingerprintSHA256(pub)
	if got != want {
		t.Fatalf("fingerprint mismatch: got %q, want %q", got, want)
	}
	if !strings.HasPrefix(got, "SHA256:") {
		t.Fatalf("expected SHA256: prefix, got %q", got)
	}
	if strings.Contains(got, "=") {
		t.Fatalf("expected unpadded base64, got %q", got)
	}

	// Certificate should hash its underlying public key (matching Rust PublicKeyOrCertificate::Certificate)
	cert := &ssh.Certificate{
		Key:      pub,
		CertType: ssh.HostCert,
	}
	if gotCert := FormatHostKeyFingerprint(cert); gotCert != want {
		t.Fatalf("cert fingerprint mismatch: got %q, want %q", gotCert, want)
	}
	if FormatHostKeyFingerprint(nil) != "" {
		t.Fatalf("expected empty string for nil public key")
	}
}

func TestServerCRUDSyncBundle(t *testing.T) {
	mgr, st, bus := newTestManager(t)
	evCh, unsub := bus.Subscribe()
	defer unsub()

	sec := "top-secret-pw"
	created, err := mgr.CreateServer(protocol.UpsertServerRequest{
		Host:     "10.0.0.10",
		Username: "deploy",
		Group:    "prod",
		Tags:     []string{"web", "hk"},
		Note:     "primary node",
		Auth:     "password",
		Secret:   &sec,
	})
	if err != nil {
		t.Fatalf("CreateServer: %v", err)
	}
	if created.Port != 22 {
		t.Fatalf("expected default port 22, got %d", created.Port)
	}
	if created.Name != "deploy@10.0.0.10" {
		t.Fatalf("expected default name deploy@10.0.0.10, got %q", created.Name)
	}
	if !created.HasSecret || created.HasPrivateKey {
		t.Fatalf("unexpected secret flags: hasSecret=%v hasPK=%v", created.HasSecret, created.HasPrivateKey)
	}

	// Verify SyncDirty event published
	select {
	case ev := <-evCh:
		if ev.Type != "sync_dirty" {
			t.Fatalf("expected sync_dirty event, got %q", ev.Type)
		}
	case <-time.After(time.Second):
		t.Fatalf("timed out waiting for sync_dirty event")
	}

	// Verify raw sync_items storage matches ServerSyncBundle format
	raw, ok, err := st.GetSyncItem(protocol.SyncServers, created.ID)
	if err != nil || !ok {
		t.Fatalf("GetSyncItem failed: ok=%v err=%v", ok, err)
	}
	var bundle protocol.ServerSyncBundle
	if err := json.Unmarshal(raw, &bundle); err != nil {
		t.Fatalf("unmarshal ServerSyncBundle: %v", err)
	}
	if bundle.Secret == nil || *bundle.Secret != sec {
		t.Fatalf("bundle secret mismatch: %v", bundle.Secret)
	}
	var meta StoredServerMeta
	if err := json.Unmarshal(bundle.Server, &meta); err != nil {
		t.Fatalf("unmarshal StoredServerMeta: %v", err)
	}
	if meta.Host != "10.0.0.10" || meta.Username != "deploy" || meta.Port != 22 {
		t.Fatalf("unexpected stored meta: %+v", meta)
	}

	// TrustHostKey
	fp := "SHA256:abcdef123456"
	if err := mgr.TrustHostKey(created.ID, fp); err != nil {
		t.Fatalf("TrustHostKey: %v", err)
	}
	got, err := mgr.GetServer(created.ID)
	if err != nil || got == nil || got.Fingerprint == nil || *got.Fingerprint != fp {
		t.Fatalf("expected trusted fingerprint %q, got %+v", fp, got)
	}

	// UpdateServer with changed host resets fingerprint
	updated, err := mgr.UpdateServer(created.ID, protocol.UpsertServerRequest{
		Name:                "Prod Web 1",
		Host:                "10.0.0.11",
		Port:                2222,
		Username:            "root",
		Group:               "prod",
		Auth:                "key",
		AllowHostKeyChanges: true,
	})
	if err != nil {
		t.Fatalf("UpdateServer: %v", err)
	}
	if updated.Host != "10.0.0.11" || updated.Port != 2222 || updated.Auth != "key" {
		t.Fatalf("unexpected updated summary: %+v", updated)
	}
	if updated.Fingerprint != nil || updated.AllowHostKeyChanges {
		t.Fatalf("endpoint change must clear fingerprint and allow_host_key_changes: %+v", updated)
	}

	// ListServers
	list, err := mgr.ListServers()
	if err != nil || len(list) != 1 {
		t.Fatalf("ListServers: len=%d err=%v", len(list), err)
	}

	// DeleteServer
	if err := mgr.DeleteServer(created.ID); err != nil {
		t.Fatalf("DeleteServer: %v", err)
	}
	afterDel, err := mgr.GetServer(created.ID)
	if err != nil || afterDel != nil {
		t.Fatalf("expected nil after delete, got %+v err=%v", afterDel, err)
	}
}

func startMockSSHServer(t *testing.T, hostSigner ssh.Signer, password string) (string, uint16) {
	t.Helper()
	cfg := &ssh.ServerConfig{
		PasswordCallback: func(c ssh.ConnMetadata, pass []byte) (*ssh.Permissions, error) {
			if string(pass) == password {
				return &ssh.Permissions{}, nil
			}
			return nil, http.ErrNoCookie
		},
	}
	cfg.AddHostKey(hostSigner)

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen mock ssh: %v", err)
	}
	t.Cleanup(func() { _ = ln.Close() })

	go func() {
		for {
			nConn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				sConn, chans, reqs, err := ssh.NewServerConn(c, cfg)
				if err != nil {
					return
				}
				defer sConn.Close()
				go ssh.DiscardRequests(reqs)
				for newChan := range chans {
					if newChan.ChannelType() != "session" {
						_ = newChan.Reject(ssh.UnknownChannelType, "unknown")
						continue
					}
					ch, chReqs, err := newChan.Accept()
					if err != nil {
						continue
					}
					go func() {
						defer ch.Close()
						for req := range chReqs {
							if req.Type == "exec" {
								var payload struct{ Command string }
								_ = ssh.Unmarshal(req.Payload, &payload)
								_ = req.Reply(true, nil)
								_, _ = ch.Write([]byte("echo:" + payload.Command + "\n"))
								var status struct{ Status uint32 }
								status.Status = 0
								_, _ = ch.SendRequest("exit-status", false, ssh.Marshal(&status))
								return
							}
							if req.WantReply {
								_ = req.Reply(false, nil)
							}
						}
					}()
				}
			}(nConn)
		}
	}()

	tcpAddr := ln.Addr().(*net.TCPAddr)
	return "127.0.0.1", uint16(tcpAddr.Port)
}

func TestDialAutoTrustAndExecCommand(t *testing.T) {
	mgr, _, _ := newTestManager(t)
	signer1 := generateTestSSHSigner(t)
	host, port := startMockSSHServer(t, signer1, "pw123")

	pw := "pw123"
	srv, err := mgr.CreateServer(protocol.UpsertServerRequest{
		Name:     "local-mock",
		Host:     host,
		Port:     port,
		Username: "tester",
		Auth:     "password",
		Secret:   &pw,
	})
	if err != nil {
		t.Fatalf("CreateServer: %v", err)
	}

	// TestConnection should auto-trust and persist host key fingerprint
	res := mgr.TestConnection(context.Background(), srv.ID)
	expectedFP := FormatHostKeyFingerprint(signer1.PublicKey())
	if res.Status != "connected" || res.Fingerprint == nil || *res.Fingerprint != expectedFP {
		t.Fatalf("TestConnection failed: %+v (want fp %s)", res, expectedFP)
	}

	loaded, err := mgr.GetServer(srv.ID)
	if err != nil || loaded == nil || loaded.Fingerprint == nil || *loaded.Fingerprint != expectedFP {
		t.Fatalf("expected persisted fingerprint %s, got %+v", expectedFP, loaded)
	}

	// ExecCommand with WaitMs captures output and marks task succeeded
	var hookMu sync.Mutex
	var hookCalled bool
	mgr.SetTaskFinishedHook(func(sessionID string, task protocol.RemoteExecTask, tail string) {
		hookMu.Lock()
		hookCalled = true
		hookMu.Unlock()
	})

	out, err := mgr.ExecCommand(context.Background(), srv.ID, protocol.SshExecRequest{
		Command:     "uname -a",
		TimeoutSecs: 10,
		WaitMs:      3000,
	}, "sess-1")
	if err != nil {
		t.Fatalf("ExecCommand: %v", err)
	}
	if out.Task.Status != "succeeded" {
		t.Fatalf("expected succeeded, got %+v", out.Task)
	}
	if !strings.Contains(out.Output, "echo:uname -a") {
		t.Fatalf("unexpected exec output: %q", out.Output)
	}
	if len(mgr.ListTasks()) != 1 || len(mgr.ListRunningTasks()) != 0 {
		t.Fatalf("unexpected tasks counts: all=%d running=%d", len(mgr.ListTasks()), len(mgr.ListRunningTasks()))
	}
	// Finished synchronously within WaitMs, so background hook should not fire
	hookMu.Lock()
	if hookCalled {
		t.Fatalf("hook should not fire when command finished before WaitMs elapsed")
	}
	hookMu.Unlock()
}

func TestSSHRoutes(t *testing.T) {
	mgr, _, _ := newTestManager(t)
	r := chi.NewRouter()
	auth := stubAuth{token: "secret-tok"}
	mgr.RegisterRoutes(r, auth)

	// Unauthenticated -> 401
	req := httptest.NewRequest(http.MethodGet, "/servers", nil)
	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401, got %d", rec.Code)
	}

	// Create server via POST /servers
	createBody := `{"name":"API Node","host":"192.168.1.20","port":22,"username":"ubuntu","auth":"password","secret":"abc"}`
	req = httptest.NewRequest(http.MethodPost, "/servers", bytes.NewBufferString(createBody))
	req.Header.Set("Authorization", "Bearer secret-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("POST /servers status=%d body=%s", rec.Code, rec.Body.String())
	}
	var created protocol.RemoteServerSummary
	if err := json.Unmarshal(rec.Body.Bytes(), &created); err != nil {
		t.Fatalf("decode created: %v", err)
	}

	// Trust host key via POST /servers/{id}/trust-host-key
	req = httptest.NewRequest(http.MethodPost, "/servers/"+created.ID+"/trust-host-key", bytes.NewBufferString(`{"fingerprint":"SHA256:xyz"}`))
	req.Header.Set("Authorization", "Bearer secret-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("trust-host-key status=%d body=%s", rec.Code, rec.Body.String())
	}
	var trusted protocol.RemoteServerSummary
	if err := json.Unmarshal(rec.Body.Bytes(), &trusted); err != nil {
		t.Fatalf("decode trusted: %v", err)
	}
	if trusted.Fingerprint == nil || *trusted.Fingerprint != "SHA256:xyz" {
		t.Fatalf("expected SHA256:xyz, got %+v", trusted.Fingerprint)
	}

	// GET /servers/{id} missing -> 404
	req = httptest.NewRequest(http.MethodGet, "/servers/nonexistent", nil)
	req.Header.Set("Authorization", "Bearer secret-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Fatalf("expected 404 for missing server, got %d", rec.Code)
	}

	// GET /servers/tasks -> 200 empty array
	req = httptest.NewRequest(http.MethodGet, "/servers/tasks", nil)
	req.Header.Set("Authorization", "Bearer secret-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || strings.TrimSpace(rec.Body.String()) != "[]" {
		t.Fatalf("GET /servers/tasks status=%d body=%s", rec.Code, rec.Body.String())
	}

	// DELETE /servers/{id}
	req = httptest.NewRequest(http.MethodDelete, "/servers/"+created.ID, nil)
	req.Header.Set("Authorization", "Bearer secret-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("DELETE /servers status=%d body=%s", rec.Code, rec.Body.String())
	}
}
