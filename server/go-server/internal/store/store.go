package store

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/google/uuid"
	_ "modernc.org/sqlite"

	"shiguang-server/internal/config"
	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
)

func NowISO() string {
	return time.Now().UTC().Format(time.RFC3339Nano)
}

type SyncActiveItem struct {
	EntityID  string
	Payload   json.RawMessage
	UpdatedAt string
}

type Store struct {
	mu       sync.Mutex
	db       *sql.DB
	vault    *crypto.Vault
	dataDir  string
	serverID string
}

func Open(dataDir string, vault *crypto.Vault) (*Store, error) {
	dirs := []string{
		dataDir,
		filepath.Join(dataDir, "blobs"),
		filepath.Join(dataDir, "skills"),
		filepath.Join(dataDir, "workspace"),
		filepath.Join(dataDir, "tools", "bin"),
		filepath.Join(dataDir, "tools", "home"),
	}
	for _, d := range dirs {
		if err := os.MkdirAll(d, 0o755); err != nil {
			return nil, fmt.Errorf("创建目录失败 %s: %w", d, err)
		}
	}

	dbPath := filepath.Join(dataDir, "shiguang-server.db")
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		return nil, fmt.Errorf("打开服务端数据库失败 %s: %w", dbPath, err)
	}
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)

	pragmas := `
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA cache_size = -4000;
PRAGMA mmap_size = 0;
PRAGMA temp_store = FILE;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
`
	if _, err := db.Exec(pragmas); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("初始化 SQLite PRAGMA 失败: %w", err)
	}
	if err := migrate(db); err != nil {
		_ = db.Close()
		return nil, err
	}

	var serverID string
	err = db.QueryRow("SELECT value FROM meta WHERE key='server_id'").Scan(&serverID)
	if errors.Is(err, sql.ErrNoRows) || strings.TrimSpace(serverID) == "" {
		serverID = "srv_" + strings.ReplaceAll(uuid.NewString(), "-", "")
		if _, err := db.Exec("INSERT OR REPLACE INTO meta(key, value) VALUES('server_id', ?)", serverID); err != nil {
			_ = db.Close()
			return nil, err
		}
	} else if err != nil {
		_ = db.Close()
		return nil, err
	}

	return &Store{
		db:       db,
		vault:    vault,
		dataDir:  dataDir,
		serverID: serverID,
	}, nil
}

func (s *Store) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.db != nil {
		return s.db.Close()
	}
	return nil
}

func (s *Store) ServerID() string { return s.serverID }
func (s *Store) DataDir() string  { return s.dataDir }

// ---- Auth & Devices ----

func (s *Store) RegisterDevice(req *protocol.RegisterDeviceRequest) (protocol.RegisterDeviceResponse, error) {
	now := NowISO()
	token := crypto.GenerateToken("sgdev")
	tokenHash := crypto.SHA256Hex([]byte(token))

	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(`
		INSERT INTO devices(device_id, device_name, platform, arch, token_hash, revoked, last_seen_at, created_at)
		VALUES(?, ?, ?, ?, ?, 0, ?, ?)
		ON CONFLICT(device_id) DO UPDATE SET
		  device_name=excluded.device_name,
		  platform=excluded.platform,
		  arch=excluded.arch,
		  token_hash=excluded.token_hash,
		  revoked=0,
		  last_seen_at=excluded.last_seen_at`,
		req.DeviceID, req.DeviceName, req.Platform, req.Arch, tokenHash, now, now,
	)
	if err != nil {
		return protocol.RegisterDeviceResponse{}, err
	}
	return protocol.RegisterDeviceResponse{
		DeviceID:      req.DeviceID,
		DeviceToken:   token,
		ServerID:      s.serverID,
		ServerVersion: config.ServerVersion,
	}, nil
}

func (s *Store) VerifyDeviceToken(token string) (string, bool, error) {
	hash := crypto.SHA256Hex([]byte(token))
	s.mu.Lock()
	defer s.mu.Unlock()
	var devID string
	err := s.db.QueryRow("SELECT device_id FROM devices WHERE token_hash=? AND revoked=0", hash).Scan(&devID)
	if errors.Is(err, sql.ErrNoRows) {
		return "", false, nil
	}
	if err != nil {
		return "", false, err
	}
	_, _ = s.db.Exec("UPDATE devices SET last_seen_at=? WHERE device_id=?", NowISO(), devID)
	return devID, true, nil
}

func (s *Store) ListDevices(onlineIDs map[string]struct{}) ([]protocol.DeviceInfo, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT device_id, device_name, platform, arch, last_seen_at, created_at
		FROM devices WHERE revoked=0 ORDER BY last_seen_at DESC`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.DeviceInfo, 0)
	for rows.Next() {
		var d protocol.DeviceInfo
		if err := rows.Scan(&d.DeviceID, &d.DeviceName, &d.Platform, &d.Arch, &d.LastSeenAt, &d.CreatedAt); err != nil {
			return nil, err
		}
		_, d.Online = onlineIDs[d.DeviceID]
		out = append(out, d)
	}
	return out, rows.Err()
}

func (s *Store) RevokeDevice(deviceID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	res, err := s.db.Exec("UPDATE devices SET revoked=1 WHERE device_id=?", deviceID)
	if err != nil {
		return false, err
	}
	n, _ := res.RowsAffected()
	return n > 0, nil
}

// ---- Web Link Tokens (sgweb_) ----

func (s *Store) CreateWebLinkToken(createdBy string, ttlHours uint64) (protocol.CreateWebLinkTokenResponse, error) {
	if ttlHours < 1 {
		ttlHours = 1
	}
	if ttlHours > 168 {
		ttlHours = 168
	}
	now := time.Now().UTC()
	expires := now.Add(time.Duration(ttlHours) * time.Hour)
	nowStr := now.Format(time.RFC3339Nano)
	expStr := expires.Format(time.RFC3339Nano)
	token := crypto.GenerateToken("sgweb")
	tokenHash := crypto.SHA256Hex([]byte(token))

	s.mu.Lock()
	defer s.mu.Unlock()
	_, _ = s.db.Exec("DELETE FROM web_sessions WHERE expires_at < ?", nowStr)
	_, err := s.db.Exec(`
		INSERT INTO web_sessions(token_hash, created_by, expires_at, revoked, created_at)
		VALUES(?, ?, ?, 0, ?)`,
		tokenHash, createdBy, expStr, nowStr,
	)
	if err != nil {
		return protocol.CreateWebLinkTokenResponse{}, err
	}
	return protocol.CreateWebLinkTokenResponse{
		Token:     token,
		ExpiresAt: expStr,
		TTLHours:  ttlHours,
	}, nil
}

func (s *Store) VerifyWebLinkToken(token string) (string, string, bool, error) {
	if !strings.HasPrefix(token, "sgweb_") {
		return "", "", false, nil
	}
	hash := crypto.SHA256Hex([]byte(token))
	s.mu.Lock()
	defer s.mu.Unlock()
	var createdBy, expiresAt string
	err := s.db.QueryRow(
		"SELECT created_by, expires_at FROM web_sessions WHERE token_hash=? AND revoked=0", hash,
	).Scan(&createdBy, &expiresAt)
	if errors.Is(err, sql.ErrNoRows) {
		return "", "", false, nil
	}
	if err != nil {
		return "", "", false, err
	}
	exp, err := parseRFC3339(expiresAt)
	if err != nil || !exp.After(time.Now().UTC()) {
		return "", "", false, nil
	}
	return createdBy, expiresAt, true, nil
}

// ---- One-Time Device Invite Tokens (sginv_) ----

func (s *Store) CreateDeviceInvite(createdBy string, ttlMinutes uint64) (protocol.CreateDeviceInviteResponse, error) {
	if ttlMinutes < 5 {
		ttlMinutes = 5
	}
	if ttlMinutes > 1440 {
		ttlMinutes = 1440
	}
	now := time.Now().UTC()
	expires := now.Add(time.Duration(ttlMinutes) * time.Minute)
	nowStr := now.Format(time.RFC3339Nano)
	expStr := expires.Format(time.RFC3339Nano)
	token := crypto.GenerateToken("sginv")
	tokenHash := crypto.SHA256Hex([]byte(token))

	s.mu.Lock()
	defer s.mu.Unlock()
	_, _ = s.db.Exec("DELETE FROM device_invites WHERE expires_at < ? OR used_at IS NOT NULL", nowStr)
	_, err := s.db.Exec(`
		INSERT INTO device_invites(token_hash, created_by, expires_at, used_at, used_by_device_id, created_at)
		VALUES(?, ?, ?, NULL, NULL, ?)`,
		tokenHash, createdBy, expStr, nowStr,
	)
	if err != nil {
		return protocol.CreateDeviceInviteResponse{}, err
	}
	return protocol.CreateDeviceInviteResponse{
		InviteToken: token,
		ExpiresAt:   expStr,
		TTLMinutes:  ttlMinutes,
	}, nil
}

func (s *Store) RegisterDeviceWithInvite(req *protocol.RegisterDeviceRequest, inviteToken string) (*protocol.RegisterDeviceResponse, error) {
	tok := strings.TrimSpace(inviteToken)
	if !strings.HasPrefix(tok, "sginv_") {
		return nil, nil
	}
	inviteHash := crypto.SHA256Hex([]byte(tok))
	nowDT := time.Now().UTC()
	nowStr := nowDT.Format(time.RFC3339Nano)
	deviceToken := crypto.GenerateToken("sgdev")
	deviceTokenHash := crypto.SHA256Hex([]byte(deviceToken))

	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return nil, err
	}
	defer func() { _ = tx.Rollback() }()

	var expiresAt string
	var usedAt sql.NullString
	err = tx.QueryRow("SELECT expires_at, used_at FROM device_invites WHERE token_hash=?", inviteHash).Scan(&expiresAt, &usedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if usedAt.Valid {
		return nil, nil
	}
	exp, err := parseRFC3339(expiresAt)
	if err != nil || !exp.After(nowDT) {
		return nil, nil
	}

	res, err := tx.Exec(
		"UPDATE device_invites SET used_at=?, used_by_device_id=? WHERE token_hash=? AND used_at IS NULL",
		nowStr, req.DeviceID, inviteHash,
	)
	if err != nil {
		return nil, err
	}
	if aff, _ := res.RowsAffected(); aff != 1 {
		return nil, nil
	}

	_, err = tx.Exec(`
		INSERT INTO devices(device_id, device_name, platform, arch, token_hash, revoked, last_seen_at, created_at)
		VALUES(?, ?, ?, ?, ?, 0, ?, ?)
		ON CONFLICT(device_id) DO UPDATE SET
		  device_name=excluded.device_name,
		  platform=excluded.platform,
		  arch=excluded.arch,
		  token_hash=excluded.token_hash,
		  revoked=0,
		  last_seen_at=excluded.last_seen_at`,
		req.DeviceID, req.DeviceName, req.Platform, req.Arch, deviceTokenHash, nowStr, nowStr,
	)
	if err != nil {
		return nil, err
	}
	if err := tx.Commit(); err != nil {
		return nil, err
	}
	return &protocol.RegisterDeviceResponse{
		DeviceID:      req.DeviceID,
		DeviceToken:   deviceToken,
		ServerID:      s.serverID,
		ServerVersion: config.ServerVersion,
	}, nil
}

// ---- Sync Engine ----

func (s *Store) LatestRev() (int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var rev int64
	_ = s.db.QueryRow("SELECT COALESCE(MAX(rev), 0) FROM sync_items").Scan(&rev)
	return rev, nil
}

func (s *Store) PushMutations(req *protocol.SyncPushRequest) (protocol.SyncPushResponse, []protocol.SyncNamespace, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	tx, err := s.db.Begin()
	if err != nil {
		return protocol.SyncPushResponse{}, nil, err
	}
	defer func() { _ = tx.Rollback() }()

	var curRev int64
	_ = tx.QueryRow("SELECT COALESCE(MAX(rev), 0) FROM sync_items").Scan(&curRev)

	applied := 0
	conflicts := make([]protocol.SyncConflict, 0)
	dirtySet := make(map[protocol.SyncNamespace]struct{})
	dirty := make([]protocol.SyncNamespace, 0)

	for _, m := range req.Mutations {
		nsStr := string(m.Namespace)
		var srvTS string
		err := tx.QueryRow(
			"SELECT updated_at FROM sync_items WHERE namespace=? AND entity_id=?",
			nsStr, m.EntityID,
		).Scan(&srvTS)
		hasExisting := err == nil
		if err != nil && !errors.Is(err, sql.ErrNoRows) {
			return protocol.SyncPushResponse{}, nil, err
		}

		if !req.ForceOverwrite && hasExisting && srvTS > m.UpdatedAt {
			conflicts = append(conflicts, protocol.SyncConflict{
				Namespace:       m.Namespace,
				EntityID:        m.EntityID,
				ServerUpdatedAt: srvTS,
				ClientUpdatedAt: m.UpdatedAt,
			})
			continue
		}

		curRev++
		opStr := "upsert"
		if m.Op == protocol.SyncOpDelete {
			opStr = "delete"
		}
		storedPayload := ""
		if m.Op == protocol.SyncOpUpsert && len(m.Payload) > 0 && string(m.Payload) != "null" {
			raw := string(m.Payload)
			if m.Namespace.IsSensitive() {
				enc, err := s.vault.Encrypt(raw)
				if err != nil {
					return protocol.SyncPushResponse{}, nil, err
				}
				storedPayload = enc
			} else {
				storedPayload = raw
			}
		}

		_, err = tx.Exec(`
			INSERT INTO sync_items(namespace, entity_id, rev, op, payload, updated_at, source_device_id)
			VALUES(?, ?, ?, ?, ?, ?, ?)
			ON CONFLICT(namespace, entity_id) DO UPDATE SET
			  rev=excluded.rev,
			  op=excluded.op,
			  payload=excluded.payload,
			  updated_at=excluded.updated_at,
			  source_device_id=excluded.source_device_id`,
			nsStr, m.EntityID, curRev, opStr, storedPayload, m.UpdatedAt, req.DeviceID,
		)
		if err != nil {
			return protocol.SyncPushResponse{}, nil, err
		}
		applied++
		if _, ok := dirtySet[m.Namespace]; !ok {
			dirtySet[m.Namespace] = struct{}{}
			dirty = append(dirty, m.Namespace)
		}
	}

	if err := tx.Commit(); err != nil {
		return protocol.SyncPushResponse{}, nil, err
	}
	return protocol.SyncPushResponse{
		LatestRev: curRev,
		Applied:   applied,
		Conflicts: conflicts,
	}, dirty, nil
}

func (s *Store) PullSince(sinceRev int64, limit int, nsFilter *protocol.SyncNamespace) (protocol.SyncPullResponse, error) {
	if limit < 1 {
		limit = 1
	}
	if limit > 500 {
		limit = 500
	}
	limitPlus := limit + 1

	s.mu.Lock()
	defer s.mu.Unlock()

	var latestRev int64
	_ = s.db.QueryRow("SELECT COALESCE(MAX(rev), 0) FROM sync_items").Scan(&latestRev)

	var rows *sql.Rows
	var err error
	if nsFilter != nil {
		rows, err = s.db.Query(`
			SELECT rev, namespace, entity_id, op, payload, updated_at, source_device_id
			FROM sync_items WHERE rev > ? AND namespace = ?
			ORDER BY rev ASC LIMIT ?`,
			sinceRev, string(*nsFilter), limitPlus,
		)
	} else {
		rows, err = s.db.Query(`
			SELECT rev, namespace, entity_id, op, payload, updated_at, source_device_id
			FROM sync_items WHERE rev > ?
			ORDER BY rev ASC LIMIT ?`,
			sinceRev, limitPlus,
		)
	}
	if err != nil {
		return protocol.SyncPullResponse{}, err
	}
	defer rows.Close()

	type rawRow struct {
		rev            int64
		ns             string
		entityID       string
		op             string
		payloadRaw     string
		updatedAt      string
		sourceDeviceID string
	}
	collected := make([]rawRow, 0, limitPlus)
	for rows.Next() {
		var r rawRow
		if err := rows.Scan(&r.rev, &r.ns, &r.entityID, &r.op, &r.payloadRaw, &r.updatedAt, &r.sourceDeviceID); err != nil {
			return protocol.SyncPullResponse{}, err
		}
		collected = append(collected, r)
	}
	if err := rows.Err(); err != nil {
		return protocol.SyncPullResponse{}, err
	}

	hasMore := len(collected) > limit
	if hasMore {
		collected = collected[:limit]
	}

	items := make([]protocol.SyncRecord, 0, len(collected))
	for _, r := range collected {
		ns, ok := protocol.ParseSyncNamespace(r.ns)
		if !ok {
			continue
		}
		op := protocol.SyncOpUpsert
		if r.op == "delete" {
			op = protocol.SyncOpDelete
		}
		var payload json.RawMessage
		if op == protocol.SyncOpUpsert && r.payloadRaw != "" {
			plain, err := s.vault.Decrypt(r.payloadRaw)
			if err != nil {
				return protocol.SyncPullResponse{}, err
			}
			if json.Valid([]byte(plain)) {
				payload = json.RawMessage(plain)
			}
		}
		items = append(items, protocol.SyncRecord{
			Rev:            r.rev,
			Namespace:      ns,
			EntityID:       r.entityID,
			Op:             op,
			Payload:        payload,
			UpdatedAt:      r.updatedAt,
			SourceDeviceID: r.sourceDeviceID,
		})
	}
	return protocol.SyncPullResponse{
		LatestRev: latestRev,
		Items:     items,
		HasMore:   hasMore,
	}, nil
}

func (s *Store) ListNamespaceActive(ns protocol.SyncNamespace) ([]SyncActiveItem, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT entity_id, payload, updated_at FROM sync_items
		WHERE namespace=? AND op='upsert' ORDER BY entity_id ASC`,
		string(ns),
	)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]SyncActiveItem, 0)
	for rows.Next() {
		var id, raw, ts string
		if err := rows.Scan(&id, &raw, &ts); err != nil {
			return nil, err
		}
		if raw == "" {
			continue
		}
		plain, err := s.vault.Decrypt(raw)
		if err != nil {
			return nil, err
		}
		if json.Valid([]byte(plain)) {
			out = append(out, SyncActiveItem{
				EntityID:  id,
				Payload:   json.RawMessage(plain),
				UpdatedAt: ts,
			})
		}
	}
	return out, rows.Err()
}

func (s *Store) GetSyncItem(ns protocol.SyncNamespace, entityID string) (json.RawMessage, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var raw string
	err := s.db.QueryRow(
		"SELECT payload FROM sync_items WHERE namespace=? AND entity_id=? AND op='upsert'",
		string(ns), entityID,
	).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, false, nil
	}
	if err != nil {
		return nil, false, err
	}
	if raw == "" {
		return nil, false, nil
	}
	plain, err := s.vault.Decrypt(raw)
	if err != nil {
		return nil, false, err
	}
	if !json.Valid([]byte(plain)) {
		return nil, false, nil
	}
	return json.RawMessage(plain), true, nil
}

func (s *Store) SyncSummary() (protocol.SyncSummaryResponse, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var latestRev int64
	_ = s.db.QueryRow("SELECT COALESCE(MAX(rev), 0) FROM sync_items").Scan(&latestRev)

	rows, err := s.db.Query("SELECT namespace, COUNT(*) FROM sync_items WHERE op='upsert' GROUP BY namespace")
	if err != nil {
		return protocol.SyncSummaryResponse{}, err
	}
	defer rows.Close()
	counts := make(map[string]int64)
	for rows.Next() {
		var ns string
		var c int64
		if err := rows.Scan(&ns, &c); err != nil {
			return protocol.SyncSummaryResponse{}, err
		}
		counts[ns] = c
	}
	return protocol.SyncSummaryResponse{LatestRev: latestRev, Counts: counts}, rows.Err()
}

// ---- Content-Addressed Blobs ----

func (s *Store) BlobPath(sha string) (string, error) {
	if len(sha) != 64 {
		return "", errors.New("无效的 blob sha256")
	}
	for i := 0; i < len(sha); i++ {
		c := sha[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')) {
			return "", errors.New("无效的 blob sha256")
		}
	}
	return filepath.Join(s.dataDir, "blobs", sha[:2], sha), nil
}

func (s *Store) CheckMissingBlobs(hashes []string) []string {
	missing := make([]string, 0)
	for _, h := range hashes {
		p, err := s.BlobPath(h)
		if err != nil {
			continue
		}
		if _, err := os.Stat(p); err != nil {
			missing = append(missing, h)
		}
	}
	return missing
}

func (s *Store) PutBlob(expectedSHA string, data []byte) error {
	actual := crypto.SHA256Hex(data)
	if actual != strings.ToLower(expectedSHA) {
		return fmt.Errorf("blob 校验失败: 期望 %s, 实际 %s", expectedSHA, actual)
	}
	p, err := s.BlobPath(actual)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
		return err
	}
	return os.WriteFile(p, data, 0o644)
}

func (s *Store) GetBlob(sha string) ([]byte, bool, error) {
	p, err := s.BlobPath(sha)
	if err != nil {
		return nil, false, err
	}
	b, err := os.ReadFile(p)
	if errors.Is(err, os.ErrNotExist) {
		return nil, false, nil
	}
	if err != nil {
		return nil, false, err
	}
	return b, true, nil
}

func (s *Store) MaterializeSkills() error {
	skillsRoot := filepath.Join(s.dataDir, "skills")
	if err := os.MkdirAll(skillsRoot, 0o755); err != nil {
		return err
	}
	items, err := s.ListNamespaceActive(protocol.SyncSkills)
	if err != nil {
		return err
	}
	for _, item := range items {
		var m protocol.SkillSyncManifest
		if err := json.Unmarshal(item.Payload, &m); err != nil {
			continue
		}
		if m.InternalOnly || strings.Contains(m.Name, "..") || strings.ContainsAny(m.Name, `/\`) {
			continue
		}
		dir := filepath.Join(skillsRoot, m.Name)
		_ = os.MkdirAll(dir, 0o755)
		for _, f := range m.Files {
			if strings.Contains(f.RelPath, "..") || filepath.IsAbs(f.RelPath) {
				continue
			}
			data, ok, err := s.GetBlob(f.SHA256)
			if err != nil || !ok {
				continue
			}
			target := filepath.Join(dir, f.RelPath)
			_ = os.MkdirAll(filepath.Dir(target), 0o755)
			_ = os.WriteFile(target, data, 0o644)
		}
	}
	return nil
}

// ---- Delegated Server Tasks ----

func (s *Store) CreateTask(req *protocol.CreateServerTaskRequest, originDeviceID string) (protocol.ServerTaskSummary, error) {
	id := "srvtask_" + strings.ReplaceAll(uuid.NewString(), "-", "")
	now := NowISO()
	var originSessionID, lastMsgID int64
	if req.ContextSnapshot != nil {
		originSessionID = req.ContextSnapshot.OriginSessionID
		lastMsgID = req.ContextSnapshot.LastMsgID
	}
	ctxBytes, err := json.Marshal(req.ContextSnapshot)
	if err != nil {
		return protocol.ServerTaskSummary{}, err
	}
	polBytes, err := json.Marshal(req.ExecutionPolicy)
	if err != nil {
		return protocol.ServerTaskSummary{}, err
	}
	modelOverride := ""
	if req.ModelOverride != nil {
		modelOverride = *req.ModelOverride
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	_, err = s.db.Exec(`
		INSERT INTO server_tasks(id, title, goal, origin_device_id, origin_session_id, status, context_json, policy_json, model_override, last_msg_id, model_messages_json, created_at, updated_at)
		VALUES(?, ?, ?, ?, ?, 'queued', ?, ?, ?, ?, '[]', ?, ?)`,
		id, req.Title, req.Goal, originDeviceID, originSessionID, string(ctxBytes), string(polBytes), modelOverride, lastMsgID, now, now,
	)
	if err != nil {
		return protocol.ServerTaskSummary{}, err
	}
	_, err = s.db.Exec(`
		INSERT INTO server_task_messages(task_id, role, content, meta_json, created_at)
		VALUES(?, 'user', ?, '{}', ?)`,
		id, req.Goal, now,
	)
	if err != nil {
		return protocol.ServerTaskSummary{}, err
	}
	return protocol.ServerTaskSummary{
		ID:              id,
		Title:           req.Title,
		Goal:            req.Goal,
		OriginDeviceID:  originDeviceID,
		OriginSessionID: originSessionID,
		Status:          "queued",
		LastMsgID:       lastMsgID,
		CreatedAt:       now,
		UpdatedAt:       now,
	}, nil
}

func (s *Store) ListTasks(limit int) ([]protocol.ServerTaskSummary, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT id, title, goal, origin_device_id, origin_session_id, status, question, result, last_msg_id, created_at, updated_at
		FROM server_tasks ORDER BY updated_at DESC LIMIT ?`, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.ServerTaskSummary, 0)
	for rows.Next() {
		var t protocol.ServerTaskSummary
		var q, res sql.NullString
		if err := rows.Scan(&t.ID, &t.Title, &t.Goal, &t.OriginDeviceID, &t.OriginSessionID, &t.Status, &q, &res, &t.LastMsgID, &t.CreatedAt, &t.UpdatedAt); err != nil {
			return nil, err
		}
		t.Question = nullStrPtr(q)
		t.Result = nullStrPtr(res)
		out = append(out, t)
	}
	return out, rows.Err()
}

func (s *Store) GetTaskDetail(id string) (*protocol.ServerTaskDetail, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var t protocol.ServerTaskSummary
	var q, res, cp sql.NullString
	err := s.db.QueryRow(`
		SELECT id, title, goal, origin_device_id, origin_session_id, status, question, result, last_msg_id, created_at, updated_at, checkpoint_json
		FROM server_tasks WHERE id=?`, id).Scan(
		&t.ID, &t.Title, &t.Goal, &t.OriginDeviceID, &t.OriginSessionID, &t.Status, &q, &res, &t.LastMsgID, &t.CreatedAt, &t.UpdatedAt, &cp,
	)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	t.Question = nullStrPtr(q)
	t.Result = nullStrPtr(res)

	rows, err := s.db.Query(`
		SELECT id, task_id, role, content, meta_json, created_at
		FROM server_task_messages WHERE task_id=? ORDER BY id ASC`, id)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	msgs := make([]protocol.ServerTaskMessage, 0)
	for rows.Next() {
		var m protocol.ServerTaskMessage
		if err := rows.Scan(&m.ID, &m.TaskID, &m.Role, &m.Content, &m.MetaJSON, &m.CreatedAt); err != nil {
			return nil, err
		}
		msgs = append(msgs, m)
	}
	var checkpoint json.RawMessage
	if cp.Valid && json.Valid([]byte(cp.String)) {
		checkpoint = json.RawMessage(cp.String)
	}
	return &protocol.ServerTaskDetail{
		Task:       t,
		Messages:   msgs,
		Checkpoint: checkpoint,
	}, rows.Err()
}

type TaskRuntimeData struct {
	Summary       protocol.ServerTaskSummary
	Context       *protocol.SessionContextSnapshot
	Policy        protocol.ServerExecutionPolicy
	ModelOverride string
	ModelMessages []map[string]any
}

func (s *Store) LoadTaskRuntime(id string) (*TaskRuntimeData, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var t protocol.ServerTaskSummary
	var q, res sql.NullString
	var ctxJSON, polJSON, modelOverride, modelMsgsJSON string
	err := s.db.QueryRow(`
		SELECT id, title, goal, origin_device_id, origin_session_id, status, question, result, last_msg_id, created_at, updated_at, context_json, policy_json, model_override, model_messages_json
		FROM server_tasks WHERE id=?`, id).Scan(
		&t.ID, &t.Title, &t.Goal, &t.OriginDeviceID, &t.OriginSessionID, &t.Status, &q, &res, &t.LastMsgID, &t.CreatedAt, &t.UpdatedAt,
		&ctxJSON, &polJSON, &modelOverride, &modelMsgsJSON,
	)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, fmt.Errorf("服务端任务不存在: %s", id)
	}
	if err != nil {
		return nil, err
	}
	t.Question = nullStrPtr(q)
	t.Result = nullStrPtr(res)

	var ctxSnap *protocol.SessionContextSnapshot
	if ctxJSON != "" && ctxJSON != "null" {
		var tmp protocol.SessionContextSnapshot
		if json.Unmarshal([]byte(ctxJSON), &tmp) == nil {
			ctxSnap = &tmp
		}
	}
	pol := protocol.DefaultExecutionPolicy()
	_ = json.Unmarshal([]byte(polJSON), &pol)

	var modelMsgs []map[string]any
	_ = json.Unmarshal([]byte(modelMsgsJSON), &modelMsgs)
	if modelMsgs == nil {
		modelMsgs = []map[string]any{}
	}
	return &TaskRuntimeData{
		Summary:       t,
		Context:       ctxSnap,
		Policy:        pol,
		ModelOverride: modelOverride,
		ModelMessages: modelMsgs,
	}, nil
}

func (s *Store) SaveTaskState(id, status string, question, result *string, checkpoint json.RawMessage, modelMessages []map[string]any) error {
	now := NowISO()
	var cpVal any
	if len(checkpoint) > 0 && string(checkpoint) != "null" {
		cpVal = string(checkpoint)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if modelMessages != nil {
		b, err := json.Marshal(modelMessages)
		if err != nil {
			return err
		}
		_, err = s.db.Exec(
			"UPDATE server_tasks SET status=?, question=?, result=?, checkpoint_json=?, model_messages_json=?, updated_at=? WHERE id=?",
			status, question, result, cpVal, string(b), now, id,
		)
		return err
	}
	_, err := s.db.Exec(
		"UPDATE server_tasks SET status=?, question=?, result=?, checkpoint_json=?, updated_at=? WHERE id=?",
		status, question, result, cpVal, now, id,
	)
	return err
}

func (s *Store) AppendTaskMessage(id, role, content, metaJSON string) error {
	now := NowISO()
	if metaJSON == "" {
		metaJSON = "{}"
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, err := s.db.Exec(
		"INSERT INTO server_task_messages(task_id, role, content, meta_json, created_at) VALUES(?, ?, ?, ?, ?)",
		id, role, content, metaJSON, now,
	); err != nil {
		return err
	}
	_, err := s.db.Exec("UPDATE server_tasks SET updated_at=? WHERE id=?", now, id)
	return err
}

func (s *Store) UpdateTaskLastMsgID(id string, lastMsgID int64) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec("UPDATE server_tasks SET last_msg_id=? WHERE id=?", lastMsgID, id)
	return err
}

// ---- Server Direct Chat Sessions ----

func (s *Store) CreateChatSession(title *string) (protocol.ServerChatSession, error) {
	id := "srvchat_" + strings.ReplaceAll(uuid.NewString(), "-", "")
	t := "新服务端会话"
	if title != nil && strings.TrimSpace(*title) != "" {
		t = strings.TrimSpace(*title)
	}
	now := NowISO()
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(
		"INSERT INTO server_chat_sessions(id, title, created_at, updated_at) VALUES(?, ?, ?, ?)",
		id, t, now, now,
	)
	if err != nil {
		return protocol.ServerChatSession{}, err
	}
	return protocol.ServerChatSession{ID: id, Title: t, CreatedAt: now, UpdatedAt: now, MsgCount: 0}, nil
}

func (s *Store) ListChatSessions() ([]protocol.ServerChatSession, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT s.id, s.title, s.created_at, s.updated_at, COUNT(m.id)
		FROM server_chat_sessions s
		LEFT JOIN server_chat_messages m ON m.session_id = s.id
		GROUP BY s.id
		ORDER BY s.updated_at DESC LIMIT 100`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.ServerChatSession, 0)
	for rows.Next() {
		var item protocol.ServerChatSession
		if err := rows.Scan(&item.ID, &item.Title, &item.CreatedAt, &item.UpdatedAt, &item.MsgCount); err != nil {
			return nil, err
		}
		out = append(out, item)
	}
	return out, rows.Err()
}

func (s *Store) DeleteChatSession(id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec("DELETE FROM server_chat_sessions WHERE id=?", id)
	return err
}

func (s *Store) LoadChatMessages(sessionID string, limit int) ([]protocol.ServerChatMessage, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT id, session_id, role, content, reasoning, created_at
		FROM server_chat_messages WHERE session_id=? ORDER BY id DESC LIMIT ?`, sessionID, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.ServerChatMessage, 0)
	for rows.Next() {
		var m protocol.ServerChatMessage
		if err := rows.Scan(&m.ID, &m.SessionID, &m.Role, &m.Content, &m.Reasoning, &m.CreatedAt); err != nil {
			return nil, err
		}
		out = append(out, m)
	}
	for i, j := 0, len(out)-1; i < j; i, j = i+1, j-1 {
		out[i], out[j] = out[j], out[i]
	}
	return out, rows.Err()
}

func (s *Store) AppendChatMessage(sessionID, role, content, reasoning string) (int64, error) {
	now := NowISO()
	s.mu.Lock()
	defer s.mu.Unlock()
	res, err := s.db.Exec(`
		INSERT INTO server_chat_messages(session_id, role, content, reasoning, created_at)
		VALUES(?, ?, ?, ?, ?)`,
		sessionID, role, content, reasoning, now,
	)
	if err != nil {
		return 0, err
	}
	msgID, _ := res.LastInsertId()
	if role == "user" {
		short := truncateRunes(strings.TrimSpace(content), 24)
		if short != "" {
			_, _ = s.db.Exec(
				"UPDATE server_chat_sessions SET title=?, updated_at=? WHERE id=? AND title='新服务端会话'",
				short, now, sessionID,
			)
		}
	}
	_, _ = s.db.Exec("UPDATE server_chat_sessions SET updated_at=? WHERE id=?", now, sessionID)
	return msgID, nil
}

// ---- Scheduled Job Runs & CLI Status/Accounts ----

func (s *Store) RecordJobRun(run *protocol.JobRunRecord) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(`
		INSERT INTO job_runs(id, job_id, job_name, runner_type, device_id, status, summary, output, started_at, finished_at)
		VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(id) DO UPDATE SET
		  status=excluded.status,
		  summary=excluded.summary,
		  output=excluded.output,
		  finished_at=excluded.finished_at`,
		run.ID, run.JobID, run.JobName, run.RunnerType, run.DeviceID, run.Status, run.Summary, run.Output, run.StartedAt, run.FinishedAt,
	)
	return err
}

func (s *Store) ListJobRuns(jobID *string, limit int) ([]protocol.JobRunRecord, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var rows *sql.Rows
	var err error
	if jobID != nil && *jobID != "" {
		rows, err = s.db.Query(`
			SELECT id, job_id, job_name, runner_type, device_id, status, summary, output, started_at, finished_at
			FROM job_runs WHERE job_id=? ORDER BY started_at DESC LIMIT ?`, *jobID, limit)
	} else {
		rows, err = s.db.Query(`
			SELECT id, job_id, job_name, runner_type, device_id, status, summary, output, started_at, finished_at
			FROM job_runs ORDER BY started_at DESC LIMIT ?`, limit)
	}
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.JobRunRecord, 0)
	for rows.Next() {
		var r protocol.JobRunRecord
		var fin sql.NullString
		if err := rows.Scan(&r.ID, &r.JobID, &r.JobName, &r.RunnerType, &r.DeviceID, &r.Status, &r.Summary, &r.Output, &r.StartedAt, &fin); err != nil {
			return nil, err
		}
		r.FinishedAt = nullStrPtr(fin)
		out = append(out, r)
	}
	return out, rows.Err()
}

func (s *Store) SaveCliStatus(status *protocol.CliRuntimeStatus) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(`
		INSERT INTO cli_status(tool_id, host_kind, installed, version, auth_ok, message, checked_at)
		VALUES(?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(tool_id, host_kind) DO UPDATE SET
		  installed=excluded.installed,
		  version=excluded.version,
		  auth_ok=excluded.auth_ok,
		  message=excluded.message,
		  checked_at=excluded.checked_at`,
		status.ToolID, status.HostKind, boolToInt(status.Installed), status.Version, boolToInt(status.AuthOK), status.Message, status.CheckedAt,
	)
	return err
}

func (s *Store) ListCliStatus() ([]protocol.CliRuntimeStatus, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT tool_id, host_kind, installed, version, auth_ok, message, checked_at
		FROM cli_status ORDER BY tool_id ASC, host_kind ASC`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.CliRuntimeStatus, 0)
	for rows.Next() {
		var st protocol.CliRuntimeStatus
		var inst, auth int
		if err := rows.Scan(&st.ToolID, &st.HostKind, &inst, &st.Version, &auth, &st.Message, &st.CheckedAt); err != nil {
			return nil, err
		}
		st.Installed = inst != 0
		st.AuthOK = auth != 0
		out = append(out, st)
	}
	return out, rows.Err()
}

func (s *Store) ListCliAccounts(toolID *string) ([]protocol.CliAccountProfile, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var rows *sql.Rows
	var err error
	if toolID != nil && *toolID != "" {
		rows, err = s.db.Query(`
			SELECT id, tool_id, label, is_default, is_primary_home, auth_ok, identity, message, checked_at, updated_at
			FROM cli_accounts WHERE tool_id=?
			ORDER BY is_default DESC, is_primary_home DESC, updated_at ASC`, *toolID)
	} else {
		rows, err = s.db.Query(`
			SELECT id, tool_id, label, is_default, is_primary_home, auth_ok, identity, message, checked_at, updated_at
			FROM cli_accounts
			ORDER BY tool_id ASC, is_default DESC, is_primary_home DESC, updated_at ASC`)
	}
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.CliAccountProfile, 0)
	for rows.Next() {
		var acc protocol.CliAccountProfile
		var isDef, isPrim, auth int
		if err := rows.Scan(&acc.ID, &acc.ToolID, &acc.Label, &isDef, &isPrim, &auth, &acc.Identity, &acc.Message, &acc.CheckedAt, &acc.UpdatedAt); err != nil {
			return nil, err
		}
		acc.IsDefault = isDef != 0
		acc.IsPrimaryHome = isPrim != 0
		acc.AuthOK = auth != 0
		out = append(out, acc)
	}
	return out, rows.Err()
}

func (s *Store) UpsertCliAccount(acc *protocol.CliAccountProfile) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if acc.IsDefault {
		if _, err := s.db.Exec("UPDATE cli_accounts SET is_default=0 WHERE tool_id=?", acc.ToolID); err != nil {
			return err
		}
	}
	_, err := s.db.Exec(`
		INSERT INTO cli_accounts(tool_id, id, label, is_default, is_primary_home, auth_ok, identity, message, checked_at, updated_at)
		VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(tool_id, id) DO UPDATE SET
		  label=excluded.label,
		  is_default=excluded.is_default,
		  is_primary_home=excluded.is_primary_home,
		  auth_ok=excluded.auth_ok,
		  identity=excluded.identity,
		  message=excluded.message,
		  checked_at=excluded.checked_at,
		  updated_at=excluded.updated_at`,
		acc.ToolID, acc.ID, acc.Label, boolToInt(acc.IsDefault), boolToInt(acc.IsPrimaryHome), boolToInt(acc.AuthOK),
		acc.Identity, acc.Message, acc.CheckedAt, acc.UpdatedAt,
	)
	return err
}

func (s *Store) SetDefaultCliAccount(toolID, accountID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var count int64
	if err := s.db.QueryRow("SELECT COUNT(*) FROM cli_accounts WHERE tool_id=? AND id=?", toolID, accountID).Scan(&count); err != nil {
		return false, err
	}
	if count == 0 {
		return false, nil
	}
	if _, err := s.db.Exec("UPDATE cli_accounts SET is_default=0 WHERE tool_id=?", toolID); err != nil {
		return false, err
	}
	_, err := s.db.Exec("UPDATE cli_accounts SET is_default=1, updated_at=? WHERE tool_id=? AND id=?", NowISO(), toolID, accountID)
	return err == nil, err
}

func (s *Store) DeleteCliAccount(toolID, accountID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	res, err := s.db.Exec("DELETE FROM cli_accounts WHERE tool_id=? AND id=? AND is_primary_home=0", toolID, accountID)
	if err != nil {
		return false, err
	}
	aff, _ := res.RowsAffected()
	if aff > 0 {
		var hasDef int64
		_ = s.db.QueryRow("SELECT COUNT(*) FROM cli_accounts WHERE tool_id=? AND is_default=1", toolID).Scan(&hasDef)
		if hasDef == 0 {
			_, _ = s.db.Exec("UPDATE cli_accounts SET is_default=1 WHERE tool_id=? AND id='default'", toolID)
		}
	}
	return aff > 0, nil
}

// ---- Migrations & Helpers ----

func migrate(db *sql.DB) error {
	schema := `
CREATE TABLE IF NOT EXISTS meta(
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS devices(
  device_id TEXT PRIMARY KEY,
  device_name TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT '',
  arch TEXT NOT NULL DEFAULT '',
  token_hash TEXT NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0,
  last_seen_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_devices_token_hash ON devices(token_hash);

CREATE TABLE IF NOT EXISTS web_sessions(
  token_hash TEXT PRIMARY KEY,
  created_by TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS device_invites(
  token_hash TEXT PRIMARY KEY,
  created_by TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  used_at TEXT,
  used_by_device_id TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_items(
  namespace TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  rev INTEGER NOT NULL,
  op TEXT NOT NULL,
  payload TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL,
  source_device_id TEXT NOT NULL DEFAULT '',
  PRIMARY KEY(namespace, entity_id)
);
CREATE INDEX IF NOT EXISTS idx_sync_items_rev ON sync_items(rev);

CREATE TABLE IF NOT EXISTS server_tasks(
  id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  goal TEXT NOT NULL,
  origin_device_id TEXT NOT NULL DEFAULT '',
  origin_session_id INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL,
  question TEXT,
  result TEXT,
  checkpoint_json TEXT,
  context_json TEXT NOT NULL DEFAULT 'null',
  policy_json TEXT NOT NULL DEFAULT '{}',
  model_override TEXT NOT NULL DEFAULT '',
  last_msg_id INTEGER NOT NULL DEFAULT 0,
  model_messages_json TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS server_task_messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id TEXT NOT NULL REFERENCES server_tasks(id) ON DELETE CASCADE,
  role TEXT NOT NULL,
  content TEXT NOT NULL,
  meta_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_server_task_messages ON server_task_messages(task_id, id);

CREATE TABLE IF NOT EXISTS feishu_received(message_id TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS server_chat_sessions(
  id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS server_chat_messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES server_chat_sessions(id) ON DELETE CASCADE,
  role TEXT NOT NULL,
  content TEXT NOT NULL,
  reasoning TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  segment_id INTEGER,
  external_msg_id TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_server_chat_messages ON server_chat_messages(session_id, id);

CREATE TABLE IF NOT EXISTS feishu_segments(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES server_chat_sessions(id) ON DELETE CASCADE,
  user_hash TEXT NOT NULL,
  day_key TEXT NOT NULL,
  seq INTEGER NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  summary TEXT NOT NULL DEFAULT '',
  parent_segment_id INTEGER,
  started_at TEXT NOT NULL,
  last_active_at TEXT NOT NULL,
  closed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_feishu_segments_user_day ON feishu_segments(user_hash, day_key, seq);
CREATE INDEX IF NOT EXISTS idx_feishu_segments_session ON feishu_segments(session_id, id);

CREATE TABLE IF NOT EXISTS feishu_msg_links(
  feishu_message_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  segment_id INTEGER NOT NULL,
  chat_message_id INTEGER,
  role TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_feishu_msg_links_seg ON feishu_msg_links(segment_id);

CREATE TABLE IF NOT EXISTS job_runs(
  id TEXT PRIMARY KEY,
  job_id TEXT NOT NULL,
  job_name TEXT NOT NULL DEFAULT '',
  runner_type TEXT NOT NULL,
  device_id TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '',
  output TEXT NOT NULL DEFAULT '',
  started_at TEXT NOT NULL,
  finished_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_job_runs_job ON job_runs(job_id, started_at DESC);

CREATE TABLE IF NOT EXISTS cli_status(
  tool_id TEXT NOT NULL,
  host_kind TEXT NOT NULL,
  installed INTEGER NOT NULL DEFAULT 0,
  version TEXT NOT NULL DEFAULT '',
  auth_ok INTEGER NOT NULL DEFAULT 0,
  message TEXT NOT NULL DEFAULT '',
  checked_at TEXT NOT NULL,
  PRIMARY KEY(tool_id, host_kind)
);
CREATE TABLE IF NOT EXISTS cli_accounts(
  tool_id TEXT NOT NULL,
  id TEXT NOT NULL,
  label TEXT NOT NULL,
  is_default INTEGER NOT NULL DEFAULT 0,
  is_primary_home INTEGER NOT NULL DEFAULT 0,
  auth_ok INTEGER NOT NULL DEFAULT 0,
  identity TEXT NOT NULL DEFAULT '',
  message TEXT NOT NULL DEFAULT '',
  checked_at TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL DEFAULT '',
  PRIMARY KEY(tool_id, id)
);`
	if _, err := db.Exec(schema); err != nil {
		return err
	}
	if err := ensureColumn(db, "server_chat_messages", "segment_id", "INTEGER"); err != nil {
		return err
	}
	if err := ensureColumn(db, "server_chat_messages", "external_msg_id", "TEXT NOT NULL DEFAULT ''"); err != nil {
		return err
	}
	_, err := db.Exec("CREATE INDEX IF NOT EXISTS idx_server_chat_messages_seg ON server_chat_messages(segment_id, id)")
	return err
}

func ensureColumn(db *sql.DB, table, col, def string) error {
	rows, err := db.Query(fmt.Sprintf("PRAGMA table_info(%s)", table))
	if err != nil {
		return err
	}
	defer rows.Close()
	exists := false
	for rows.Next() {
		var cid int
		var name, typ string
		var notnull, pk int
		var dflt sql.NullString
		if err := rows.Scan(&cid, &name, &typ, &notnull, &dflt, &pk); err == nil && name == col {
			exists = true
		}
	}
	if !exists {
		_, err := db.Exec(fmt.Sprintf("ALTER TABLE %s ADD COLUMN %s %s", table, col, def))
		return err
	}
	return nil
}

func parseRFC3339(s string) (time.Time, error) {
	if t, err := time.Parse(time.RFC3339Nano, s); err == nil {
		return t.UTC(), nil
	}
	t, err := time.Parse(time.RFC3339, s)
	return t.UTC(), err
}

func nullStrPtr(ns sql.NullString) *string {
	if !ns.Valid {
		return nil
	}
	v := ns.String
	return &v
}

func nullInt64Ptr(ni sql.NullInt64) *int64 {
	if !ni.Valid {
		return nil
	}
	v := ni.Int64
	return &v
}

func boolToInt(b bool) int {
	if b {
		return 1
	}
	return 0
}

func CompactInline(text string, maxChars int) string {
	normalized := strings.Join(strings.Fields(text), " ")
	if utf8.RuneCountInString(normalized) <= maxChars {
		return normalized
	}
	var b strings.Builder
	count := 0
	for _, r := range normalized {
		if count >= maxChars {
			b.WriteRune('…')
			break
		}
		b.WriteRune(r)
		count++
	}
	return b.String()
}

func truncateRunes(s string, maxChars int) string {
	if utf8.RuneCountInString(s) <= maxChars {
		return s
	}
	var b strings.Builder
	count := 0
	for _, r := range s {
		if count >= maxChars {
			break
		}
		b.WriteRune(r)
		count++
	}
	return b.String()
}
