package store

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
)

func tempStore(t *testing.T) *Store {
	t.Helper()
	var key [32]byte
	for i := range key {
		key[i] = 42
	}
	st, err := Open(t.TempDir(), crypto.NewVault(key))
	if err != nil {
		t.Fatalf("Open failed: %v", err)
	}
	t.Cleanup(func() { _ = st.Close() })
	return st
}

func TestDeviceInviteStrictlyOneTime(t *testing.T) {
	st := tempStore(t)
	inv, err := st.CreateDeviceInvite("laptop-1", 30)
	if err != nil {
		t.Fatalf("CreateDeviceInvite: %v", err)
	}
	if !strings.HasPrefix(inv.InviteToken, "sginv_") {
		t.Fatalf("unexpected token: %s", inv.InviteToken)
	}
	req := &protocol.RegisterDeviceRequest{
		InviteToken: &inv.InviteToken,
		DeviceID:    "home-pc-1",
		DeviceName:  "家里电脑",
		Platform:    "windows",
		Arch:        "x86_64",
	}
	first, err := st.RegisterDeviceWithInvite(req, inv.InviteToken)
	if err != nil || first == nil {
		t.Fatalf("first invite register failed: %v, %v", first, err)
	}
	devID, ok, err := st.VerifyDeviceToken(first.DeviceToken)
	if err != nil || !ok || devID != "home-pc-1" {
		t.Fatalf("VerifyDeviceToken failed: %s %v %v", devID, ok, err)
	}
	second, err := st.RegisterDeviceWithInvite(req, inv.InviteToken)
	if err != nil || second != nil {
		t.Fatalf("second invite use must be rejected: %v %v", second, err)
	}
	web, err := st.CreateWebLinkToken("laptop-1", 24)
	if err != nil {
		t.Fatalf("CreateWebLinkToken: %v", err)
	}
	rej, err := st.RegisterDeviceWithInvite(req, web.Token)
	if err != nil || rej != nil {
		t.Fatalf("web token must not register device: %v %v", rej, err)
	}
}

func TestSensitiveSyncEncryptedAtRest(t *testing.T) {
	st := tempStore(t)
	now := NowISO()
	_, _, err := st.PushMutations(&protocol.SyncPushRequest{
		DeviceID:       "laptop-1",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncPluginSettings,
				EntityID:  "plugin.oss-drive",
				Op:        protocol.SyncOpUpsert,
				Payload:   json.RawMessage(`{"access_key_secret":"super-secret-ak"}`),
				UpdatedAt: now,
			},
			{
				Namespace: protocol.SyncPluginData,
				EntityID:  "oss-drive",
				Op:        protocol.SyncOpUpsert,
				Payload:   json.RawMessage(`{"bookmarks":["/docs"]}`),
				UpdatedAt: now,
			},
		},
	})
	if err != nil {
		t.Fatalf("PushMutations: %v", err)
	}
	rawBytes, err := os.ReadFile(filepath.Join(st.DataDir(), "shiguang-server.db"))
	if err != nil {
		t.Fatalf("read db: %v", err)
	}
	if strings.Contains(string(rawBytes), "super-secret-ak") {
		t.Fatalf("plaintext secret leaked in sqlite db")
	}

	pulled, err := st.PullSince(0, 50, nil)
	if err != nil {
		t.Fatalf("PullSince: %v", err)
	}
	if len(pulled.Items) != 2 {
		t.Fatalf("got %d items, want 2", len(pulled.Items))
	}
	var obj map[string]any
	if err := json.Unmarshal(pulled.Items[0].Payload, &obj); err != nil {
		t.Fatalf("unmarshal payload: %v", err)
	}
	if obj["access_key_secret"] != "super-secret-ak" {
		t.Fatalf("unexpected decrypted payload: %v", obj)
	}
}
