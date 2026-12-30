package dbmgr

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/sshmgr"
	"shiguang-server/internal/store"
)

type stubAuth struct {
	token string
}

func (a stubAuth) Authenticate(r *http.Request, queryToken string) (string, bool) {
	if r.Header.Get("Authorization") == "Bearer "+a.token {
		return "web-admin", true
	}
	return "", false
}
func (a stubAuth) BootstrapToken() string { return a.token }
func (a stubAuth) PublicURL() string      { return "http://localhost" }

func newTestDBManager(t *testing.T) (*Manager, *store.Store, *protocol.EventBus) {
	t.Helper()
	var key [32]byte
	for i := range key {
		key[i] = 9
	}
	st, err := store.Open(t.TempDir(), crypto.NewVault(key))
	if err != nil {
		t.Fatalf("store.Open: %v", err)
	}
	t.Cleanup(func() { _ = st.Close() })
	bus := protocol.NewEventBus()
	ssh := sshmgr.New(st, bus)
	return New(st, ssh, bus), st, bus
}

func TestClassifySQL(t *testing.T) {
	cases := []struct {
		sql  string
		want protocol.SqlRiskLevel
	}{
		{"SELECT * FROM orders LIMIT 10", protocol.SqlRiskReadOnly},
		{"-- comment\n/* block */ SHOW TABLES;", protocol.SqlRiskReadOnly},
		{"# hash comment\nDESCRIBE users", protocol.SqlRiskReadOnly},
		{"WITH cte AS (SELECT id FROM t) SELECT * FROM cte", protocol.SqlRiskReadOnly},
		{"WITH cte AS (SELECT id FROM t) INSERT INTO dst SELECT * FROM cte", protocol.SqlRiskWrite},
		{"WITH cte AS (SELECT id FROM t) ALTER TABLE dst ADD COLUMN x INT", protocol.SqlRiskDangerous},
		{"INSERT INTO logs(msg) VALUES('hello')", protocol.SqlRiskWrite},
		{"UPDATE orders SET status='paid' WHERE id=42", protocol.SqlRiskWrite},
		{"DELETE FROM sessions WHERE expired_at < NOW()", protocol.SqlRiskWrite},
		// UPDATE / DELETE without WHERE must be Dangerous
		{"UPDATE orders SET status='paid'", protocol.SqlRiskDangerous},
		{"DELETE FROM orders", protocol.SqlRiskDangerous},
		{"DROP TABLE users", protocol.SqlRiskDangerous},
		{"TRUNCATE TABLE audit_log", protocol.SqlRiskDangerous},
		{"ALTER TABLE users ADD COLUMN age INT", protocol.SqlRiskDangerous},
		// Multi-statement takes highest risk
		{"SELECT 1; DELETE FROM orders WHERE id=1", protocol.SqlRiskWrite},
		{"SELECT 1; DROP TABLE orders", protocol.SqlRiskDangerous},
		// Semicolon / keywords inside string literals must not trigger false positives
		{"SELECT '; DROP TABLE x' AS s FROM dual", protocol.SqlRiskReadOnly},
		{"SELECT 'it''s; DELETE FROM y' FROM dual", protocol.SqlRiskReadOnly},
	}

	for _, tc := range cases {
		if got := ClassifySQL(tc.sql); got != tc.want {
			t.Errorf("ClassifySQL(%q) = %q, want %q", tc.sql, got, tc.want)
		}
	}
}

func TestDatabaseCRUDSyncBundle(t *testing.T) {
	mgr, st, bus := newTestDBManager(t)
	evCh, unsub := bus.Subscribe()
	defer unsub()

	pw := "pg-secret"
	created, err := mgr.CreateDatabase(protocol.UpsertDatabaseRequest{
		DBType:   "postgresql",
		Env:      "prod",
		Group:    "core",
		Host:     "10.0.1.5",
		Database: "orders",
		Username: "readonly",
		SSLMode:  "require",
		ReadOnly: true,
		Password: &pw,
	})
	if err != nil {
		t.Fatalf("CreateDatabase: %v", err)
	}
	if created.DBType != "postgres" || created.Port != 5432 || created.SSLMode != "required" {
		t.Fatalf("unexpected normalized db summary: %+v", created)
	}
	if created.Name != "orders (10.0.1.5)" {
		t.Fatalf("unexpected default name: %q", created.Name)
	}
	if !created.HasPassword || !created.ReadOnly {
		t.Fatalf("unexpected flags: %+v", created)
	}

	// Verify SyncDirty broadcast
	select {
	case ev := <-evCh:
		if ev.Type != "sync_dirty" {
			t.Fatalf("expected sync_dirty, got %q", ev.Type)
		}
	case <-time.After(time.Second):
		t.Fatalf("timed out waiting for sync_dirty")
	}

	// Verify raw sync_items storage matches DatabaseSyncBundle
	raw, ok, err := st.GetSyncItem(protocol.SyncDatabases, created.ID)
	if err != nil || !ok {
		t.Fatalf("GetSyncItem failed: ok=%v err=%v", ok, err)
	}
	var bundle protocol.DatabaseSyncBundle
	if err := json.Unmarshal(raw, &bundle); err != nil {
		t.Fatalf("unmarshal DatabaseSyncBundle: %v", err)
	}
	if bundle.Password == nil || *bundle.Password != pw {
		t.Fatalf("bundle password mismatch: %v", bundle.Password)
	}
	var meta StoredDBMeta
	if err := json.Unmarshal(bundle.Profile, &meta); err != nil {
		t.Fatalf("unmarshal StoredDBMeta: %v", err)
	}
	if meta.DBType != "postgres" || meta.Port != 5432 || meta.Database != "orders" {
		t.Fatalf("unexpected stored meta: %+v", meta)
	}

	// Create a second MySQL DB in dev env to verify sort order (dev before prod)
	devDB, err := mgr.CreateDatabase(protocol.UpsertDatabaseRequest{
		Name:     "Dev MySQL",
		DBType:   "mysql",
		Env:      "dev",
		Host:     "127.0.0.1",
		Username: "root",
	})
	if err != nil {
		t.Fatalf("CreateDatabase dev: %v", err)
	}
	if devDB.Port != 3306 {
		t.Fatalf("expected default mysql port 3306, got %d", devDB.Port)
	}

	list, err := mgr.ListDatabases()
	if err != nil || len(list) != 2 {
		t.Fatalf("ListDatabases: len=%d err=%v", len(list), err)
	}
	if list[0].ID != devDB.ID || list[1].ID != created.ID {
		t.Fatalf("unexpected sort order: %+v", list)
	}

	// UpdateDatabase
	emptyPw := ""
	updated, err := mgr.UpdateDatabase(created.ID, protocol.UpsertDatabaseRequest{
		Name:     "Prod Orders RW",
		Host:     "10.0.1.6",
		Port:     15432,
		ReadOnly: false,
		Password: &emptyPw,
	})
	if err != nil {
		t.Fatalf("UpdateDatabase: %v", err)
	}
	if updated.Name != "Prod Orders RW" || updated.Port != 15432 || updated.ReadOnly || updated.HasPassword {
		t.Fatalf("unexpected updated db: %+v", updated)
	}

	// DeleteDatabase
	if err := mgr.DeleteDatabase(created.ID); err != nil {
		t.Fatalf("DeleteDatabase: %v", err)
	}
	after, err := mgr.GetDatabase(created.ID)
	if err != nil || after != nil {
		t.Fatalf("expected nil after delete, got %+v err=%v", after, err)
	}
}

func TestExecuteSQLSafetyGuards(t *testing.T) {
	mgr, _, _ := newTestDBManager(t)

	roDB, err := mgr.CreateDatabase(protocol.UpsertDatabaseRequest{
		Name:     "RO Prod",
		DBType:   "mysql",
		Host:     "127.0.0.1",
		Port:     1, // unreachable; guards must reject before connecting
		Username: "ro",
		ReadOnly: true,
	})
	if err != nil {
		t.Fatalf("CreateDatabase ro: %v", err)
	}
	rwDB, err := mgr.CreateDatabase(protocol.UpsertDatabaseRequest{
		Name:     "RW Dev",
		DBType:   "mysql",
		Host:     "127.0.0.1",
		Port:     1,
		Username: "rw",
		ReadOnly: false,
	})
	if err != nil {
		t.Fatalf("CreateDatabase rw: %v", err)
	}

	// Read-only DB rejects write even with allow_write=true
	_, err = mgr.ExecuteSQL(context.Background(), roDB.ID, protocol.DbQueryRequest{
		SQL:        "UPDATE users SET active=1 WHERE id=1",
		AllowWrite: true,
	})
	if err == nil || !strings.Contains(err.Error(), "只读保护") {
		t.Fatalf("expected read-only guard error for write, got %v", err)
	}

	// Read-only DB rejects dangerous even with allow_dangerous=true
	_, err = mgr.ExecuteSQL(context.Background(), roDB.ID, protocol.DbQueryRequest{
		SQL:            "DROP TABLE users",
		AllowDangerous: true,
	})
	if err == nil || !strings.Contains(err.Error(), "只读保护") {
		t.Fatalf("expected read-only guard error for dangerous, got %v", err)
	}

	// RW DB rejects write when allow_write=false
	_, err = mgr.ExecuteSQL(context.Background(), rwDB.ID, protocol.DbQueryRequest{
		SQL:        "DELETE FROM users WHERE id=1",
		AllowWrite: false,
	})
	if err == nil || !strings.Contains(err.Error(), "allow_write=true") {
		t.Fatalf("expected allow_write error, got %v", err)
	}

	// RW DB rejects dangerous when allow_dangerous=false (even if allow_write=true)
	_, err = mgr.ExecuteSQL(context.Background(), rwDB.ID, protocol.DbQueryRequest{
		SQL:            "DELETE FROM users",
		AllowWrite:     true,
		AllowDangerous: false,
	})
	if err == nil || !strings.Contains(err.Error(), "allow_dangerous=true") {
		t.Fatalf("expected allow_dangerous error, got %v", err)
	}
}

func TestDatabaseRoutes(t *testing.T) {
	mgr, _, _ := newTestDBManager(t)
	r := chi.NewRouter()
	mgr.RegisterRoutes(r, stubAuth{token: "db-tok"})

	// Unauthenticated -> 401
	req := httptest.NewRequest(http.MethodGet, "/databases", nil)
	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("expected 401, got %d", rec.Code)
	}

	// Create DB
	body := `{"name":"Main PG","db_type":"postgres","env":"dev","host":"127.0.0.1","database":"app","username":"pg","read_only":true}`
	req = httptest.NewRequest(http.MethodPost, "/databases", bytes.NewBufferString(body))
	req.Header.Set("Authorization", "Bearer db-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("POST /databases status=%d body=%s", rec.Code, rec.Body.String())
	}
	var created protocol.DatabaseProfileSummary
	if err := json.Unmarshal(rec.Body.Bytes(), &created); err != nil {
		t.Fatalf("decode created: %v", err)
	}

	// GET /databases/{id}
	req = httptest.NewRequest(http.MethodGet, "/databases/"+created.ID, nil)
	req.Header.Set("Authorization", "Bearer db-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("GET /databases/{id} status=%d", rec.Code)
	}

	// GET /databases/missing -> 404
	req = httptest.NewRequest(http.MethodGet, "/databases/missing", nil)
	req.Header.Set("Authorization", "Bearer db-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Fatalf("expected 404, got %d", rec.Code)
	}

	// GET /databases/{id}/schema without table -> 400
	req = httptest.NewRequest(http.MethodGet, "/databases/"+created.ID+"/schema", nil)
	req.Header.Set("Authorization", "Bearer db-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for missing table, got %d", rec.Code)
	}

	// POST /databases/{id}/query with write SQL on read_only DB -> 400
	req = httptest.NewRequest(http.MethodPost, "/databases/"+created.ID+"/query", bytes.NewBufferString(`{"sql":"UPDATE t SET a=1 WHERE id=1","allow_write":true}`))
	req.Header.Set("Authorization", "Bearer db-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusBadRequest || !strings.Contains(rec.Body.String(), "只读保护") {
		t.Fatalf("expected 400 read-only error, got %d body=%s", rec.Code, rec.Body.String())
	}

	// DELETE /databases/{id}
	req = httptest.NewRequest(http.MethodDelete, "/databases/"+created.ID, nil)
	req.Header.Set("Authorization", "Bearer db-tok")
	rec = httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("DELETE /databases/{id} status=%d body=%s", rec.Code, rec.Body.String())
	}
}
