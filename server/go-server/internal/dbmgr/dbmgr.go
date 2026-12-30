package dbmgr

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"net"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/go-sql-driver/mysql"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgtype"
	"golang.org/x/crypto/ssh"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/sshmgr"
	"shiguang-server/internal/store"
)

const (
	maxConcurrentDBOps = 8
	connectTimeout     = 15 * time.Second
)

type sshClientCtxKey struct{}

var mysqlSSHDialOnce sync.Once

func ensureMySQLSSHDialer() {
	mysqlSSHDialOnce.Do(func() {
		mysql.RegisterDialContext("shiguang-ssh", func(ctx context.Context, addr string) (net.Conn, error) {
			client, _ := ctx.Value(sshClientCtxKey{}).(*ssh.Client)
			if client == nil {
				return nil, errors.New("missing SSH client in context")
			}
			return client.DialContext(ctx, "tcp", addr)
		})
	})
}

// StoredDBMeta mirrors Rust's StoredDbMeta persisted inside DatabaseSyncBundle.Profile.
type StoredDBMeta struct {
	ID          string  `json:"id"`
	Name        string  `json:"name"`
	DBType      string  `json:"db_type"`
	Env         string  `json:"env"`
	Group       string  `json:"group"`
	Host        string  `json:"host"`
	Port        uint16  `json:"port"`
	Database    string  `json:"database"`
	Username    string  `json:"username"`
	SSLMode     string  `json:"ssl_mode"`
	SSHServerID *string `json:"ssh_server_id,omitempty"`
	ReadOnly    bool    `json:"read_only"`
	Note        string  `json:"note"`
	LastUsedAt  *int64  `json:"last_used_at,omitempty"`
}

func (m *StoredDBMeta) toSummary(hasPassword bool) protocol.DatabaseProfileSummary {
	dbType := NormalizeDBType(m.DBType)
	port := m.Port
	if port == 0 {
		port = DefaultPortFor(dbType)
	}
	env := m.Env
	if env == "" {
		env = "dev"
	}
	var sshID *string
	if m.SSHServerID != nil && strings.TrimSpace(*m.SSHServerID) != "" {
		v := *m.SSHServerID
		sshID = &v
	}
	var lastUsed *int64
	if m.LastUsedAt != nil {
		v := *m.LastUsedAt
		lastUsed = &v
	}
	return protocol.DatabaseProfileSummary{
		ID:          m.ID,
		Name:        m.Name,
		DBType:      dbType,
		Env:         env,
		Group:       m.Group,
		Host:        m.Host,
		Port:        port,
		Database:    m.Database,
		Username:    m.Username,
		SSLMode:     normalizeSSLMode(m.SSLMode),
		SSHServerID: sshID,
		ReadOnly:    m.ReadOnly,
		Note:        m.Note,
		LastUsedAt:  lastUsed,
		HasPassword: hasPassword,
	}
}

// LoadedDatabase holds database metadata and decrypted password from sync_items.
type LoadedDatabase struct {
	Meta     StoredDBMeta
	Password *string
}

// Manager manages database profiles, connections (direct or via SSH tunnel), schema inspection, and guarded SQL execution.
type Manager struct {
	store *store.Store
	ssh   *sshmgr.Manager
	wsBus *protocol.EventBus
	slots chan struct{}
}

func New(st *store.Store, ssh *sshmgr.Manager, wsBus *protocol.EventBus) *Manager {
	ensureMySQLSSHDialer()
	return &Manager{
		store: st,
		ssh:   ssh,
		wsBus: wsBus,
		slots: make(chan struct{}, maxConcurrentDBOps),
	}
}

// ---- CRUD（复用 SyncNamespace::Databases） ----

func parseDatabaseBundle(id string, raw json.RawMessage) (*LoadedDatabase, bool) {
	var bundle protocol.DatabaseSyncBundle
	if err := json.Unmarshal(raw, &bundle); err != nil {
		return nil, false
	}
	var meta StoredDBMeta
	if err := json.Unmarshal(bundle.Profile, &meta); err != nil {
		return nil, false
	}
	if meta.ID == "" {
		meta.ID = id
	}
	meta.DBType = NormalizeDBType(meta.DBType)
	if meta.Port == 0 {
		meta.Port = DefaultPortFor(meta.DBType)
	}
	meta.SSLMode = normalizeSSLMode(meta.SSLMode)
	if meta.SSHServerID != nil && strings.TrimSpace(*meta.SSHServerID) == "" {
		meta.SSHServerID = nil
	}
	var pw *string
	if bundle.Password != nil && *bundle.Password != "" {
		v := *bundle.Password
		pw = &v
	}
	return &LoadedDatabase{
		Meta:     meta,
		Password: pw,
	}, true
}

func (m *Manager) LoadDatabase(dbID string) (*LoadedDatabase, error) {
	rows, err := m.store.ListNamespaceActive(protocol.SyncDatabases)
	if err != nil {
		return nil, err
	}
	for _, row := range rows {
		if row.EntityID == dbID {
			if loaded, ok := parseDatabaseBundle(row.EntityID, row.Payload); ok {
				return loaded, nil
			}
		}
	}
	return nil, fmt.Errorf("未找到数据库连接（id=%s）", dbID)
}

func (m *Manager) ListDatabases() ([]protocol.DatabaseProfileSummary, error) {
	rows, err := m.store.ListNamespaceActive(protocol.SyncDatabases)
	if err != nil {
		return nil, err
	}
	list := make([]protocol.DatabaseProfileSummary, 0, len(rows))
	for _, row := range rows {
		loaded, ok := parseDatabaseBundle(row.EntityID, row.Payload)
		if !ok {
			continue
		}
		list = append(list, loaded.Meta.toSummary(loaded.Password != nil))
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].Env != list[j].Env {
			return list[i].Env < list[j].Env
		}
		if list[i].Group != list[j].Group {
			return list[i].Group < list[j].Group
		}
		return list[i].Name < list[j].Name
	})
	return list, nil
}

func (m *Manager) GetDatabase(id string) (*protocol.DatabaseProfileSummary, error) {
	loaded, err := m.LoadDatabase(id)
	if err != nil {
		return nil, nil
	}
	sum := loaded.Meta.toSummary(loaded.Password != nil)
	return &sum, nil
}

func (m *Manager) saveBundle(loaded *LoadedDatabase) error {
	profileBytes, err := json.Marshal(loaded.Meta)
	if err != nil {
		return err
	}
	bundle := protocol.DatabaseSyncBundle{
		Profile:  profileBytes,
		Password: loaded.Password,
	}
	payloadBytes, err := json.Marshal(bundle)
	if err != nil {
		return err
	}
	req := &protocol.SyncPushRequest{
		DeviceID:       "server",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncDatabases,
				EntityID:  loaded.Meta.ID,
				Op:        protocol.SyncOpUpsert,
				Payload:   payloadBytes,
				UpdatedAt: store.NowISO(),
			},
		},
	}
	resp, dirty, err := m.store.PushMutations(req)
	if err != nil {
		return err
	}
	if m.wsBus != nil {
		m.wsBus.Publish(protocol.NewWsSyncDirty(resp.LatestRev, dirty, "server"))
	}
	return nil
}

func (m *Manager) CreateDatabase(req protocol.UpsertDatabaseRequest) (protocol.DatabaseProfileSummary, error) {
	host := strings.TrimSpace(req.Host)
	username := strings.TrimSpace(req.Username)
	if host == "" || username == "" {
		return protocol.DatabaseProfileSummary{}, errors.New("host 和 username 不能为空")
	}
	dbType := NormalizeDBType(req.DBType)
	port := req.Port
	if port == 0 {
		port = DefaultPortFor(dbType)
	}
	id := uuid.NewString()
	dbName := strings.TrimSpace(req.Database)
	name := strings.TrimSpace(req.Name)
	if name == "" {
		if dbName == "" {
			name = fmt.Sprintf("%s@%s:%d", dbType, host, port)
		} else {
			name = fmt.Sprintf("%s (%s)", dbName, host)
		}
	}
	env := strings.TrimSpace(req.Env)
	if env == "" {
		env = "dev"
	}
	var sshID *string
	if req.SSHServerID != nil && strings.TrimSpace(*req.SSHServerID) != "" {
		v := strings.TrimSpace(*req.SSHServerID)
		sshID = &v
	}
	var pw *string
	if req.Password != nil && *req.Password != "" {
		v := *req.Password
		pw = &v
	}
	loaded := &LoadedDatabase{
		Meta: StoredDBMeta{
			ID:          id,
			Name:        name,
			DBType:      dbType,
			Env:         env,
			Group:       strings.TrimSpace(req.Group),
			Host:        host,
			Port:        port,
			Database:    dbName,
			Username:    username,
			SSLMode:     normalizeSSLMode(req.SSLMode),
			SSHServerID: sshID,
			ReadOnly:    req.ReadOnly,
			Note:        req.Note,
			LastUsedAt:  nil,
		},
		Password: pw,
	}
	if err := m.saveBundle(loaded); err != nil {
		return protocol.DatabaseProfileSummary{}, err
	}
	return loaded.Meta.toSummary(loaded.Password != nil), nil
}

func (m *Manager) UpdateDatabase(id string, req protocol.UpsertDatabaseRequest) (protocol.DatabaseProfileSummary, error) {
	loaded, err := m.LoadDatabase(id)
	if err != nil {
		return protocol.DatabaseProfileSummary{}, err
	}
	if n := strings.TrimSpace(req.Name); n != "" {
		loaded.Meta.Name = n
	}
	if dt := strings.TrimSpace(req.DBType); dt != "" {
		loaded.Meta.DBType = NormalizeDBType(dt)
	}
	if env := strings.TrimSpace(req.Env); env != "" {
		loaded.Meta.Env = env
	}
	loaded.Meta.Group = strings.TrimSpace(req.Group)
	if h := strings.TrimSpace(req.Host); h != "" {
		loaded.Meta.Host = h
	}
	if req.Port > 0 {
		loaded.Meta.Port = req.Port
	}
	loaded.Meta.Database = strings.TrimSpace(req.Database)
	if u := strings.TrimSpace(req.Username); u != "" {
		loaded.Meta.Username = u
	}
	if ssl := strings.TrimSpace(req.SSLMode); ssl != "" {
		loaded.Meta.SSLMode = normalizeSSLMode(ssl)
	}
	if req.SSHServerID != nil && strings.TrimSpace(*req.SSHServerID) != "" {
		v := strings.TrimSpace(*req.SSHServerID)
		loaded.Meta.SSHServerID = &v
	} else {
		loaded.Meta.SSHServerID = nil
	}
	loaded.Meta.ReadOnly = req.ReadOnly
	loaded.Meta.Note = req.Note
	if req.Password != nil {
		if *req.Password == "" {
			loaded.Password = nil
		} else {
			v := *req.Password
			loaded.Password = &v
		}
	}
	if err := m.saveBundle(loaded); err != nil {
		return protocol.DatabaseProfileSummary{}, err
	}
	return loaded.Meta.toSummary(loaded.Password != nil), nil
}

func (m *Manager) DeleteDatabase(id string) error {
	if _, err := m.LoadDatabase(id); err != nil {
		return err
	}
	req := &protocol.SyncPushRequest{
		DeviceID:       "server",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncDatabases,
				EntityID:  id,
				Op:        protocol.SyncOpDelete,
				Payload:   nil,
				UpdatedAt: store.NowISO(),
			},
		},
	}
	resp, dirty, err := m.store.PushMutations(req)
	if err != nil {
		return err
	}
	if m.wsBus != nil {
		m.wsBus.Publish(protocol.NewWsSyncDirty(resp.LatestRev, dirty, "server"))
	}
	return nil
}

// ---- 连接 MySQL / PostgreSQL（支持直连或 SSH 隧道） ----

func (m *Manager) acquireSlot(ctx context.Context) (func(), error) {
	select {
	case m.slots <- struct{}{}:
		return func() { <-m.slots }, nil
	case <-ctx.Done():
		return nil, errors.New("获取数据库执行槽位失败")
	}
}

func effectiveDBName(loaded *LoadedDatabase, overrideDB *string) string {
	if overrideDB != nil {
		if s := strings.TrimSpace(*overrideDB); s != "" {
			return s
		}
	}
	return strings.TrimSpace(loaded.Meta.Database)
}

func (m *Manager) dialSSHTunnel(ctx context.Context, loaded *LoadedDatabase) (*ssh.Client, error) {
	if loaded.Meta.SSHServerID == nil || strings.TrimSpace(*loaded.Meta.SSHServerID) == "" {
		return nil, nil
	}
	if m.ssh == nil {
		return nil, errors.New("SSH 管理器未初始化，无法建立数据库 SSH 隧道")
	}
	sshID := strings.TrimSpace(*loaded.Meta.SSHServerID)
	client, _, err := m.ssh.DialSSH(ctx, sshID)
	if err != nil {
		return nil, fmt.Errorf("建立数据库 SSH 隧道失败（server_id=%s）：%w", sshID, err)
	}
	return client, nil
}

func (m *Manager) connectMySQL(ctx context.Context, loaded *LoadedDatabase, overrideDB *string) (*sql.Conn, func(), error) {
	if ctx == nil {
		ctx = context.Background()
	}
	connCtx, cancel := context.WithTimeout(ctx, connectTimeout)
	defer cancel()

	sshClient, err := m.dialSSHTunnel(connCtx, loaded)
	if err != nil {
		return nil, nil, err
	}

	cfg := mysql.NewConfig()
	cfg.User = loaded.Meta.Username
	if loaded.Password != nil {
		cfg.Passwd = *loaded.Password
	}
	cfg.Addr = net.JoinHostPort(loaded.Meta.Host, strconv.Itoa(int(loaded.Meta.Port)))
	cfg.DBName = effectiveDBName(loaded, overrideDB)
	cfg.Timeout = connectTimeout
	cfg.AllowNativePasswords = true
	cfg.MultiStatements = true

	switch loaded.Meta.SSLMode {
	case "disabled":
		cfg.TLSConfig = "false"
	case "required":
		cfg.TLSConfig = "skip-verify"
	default:
		cfg.TLSConfig = "preferred"
	}

	dialCtx := connCtx
	if sshClient != nil {
		cfg.Net = "shiguang-ssh"
		dialCtx = context.WithValue(connCtx, sshClientCtxKey{}, sshClient)
	} else {
		cfg.Net = "tcp"
	}

	connector, err := mysql.NewConnector(cfg)
	if err != nil {
		if sshClient != nil {
			_ = sshClient.Close()
		}
		return nil, nil, fmt.Errorf("构造 MySQL 连接配置失败：%w", err)
	}
	db := sql.OpenDB(connector)
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(0)

	conn, err := db.Conn(dialCtx)
	if err != nil {
		_ = db.Close()
		if sshClient != nil {
			_ = sshClient.Close()
		}
		if errors.Is(err, context.DeadlineExceeded) {
			return nil, nil, fmt.Errorf("MySQL 连接超时（%ds）", int(connectTimeout.Seconds()))
		}
		return nil, nil, fmt.Errorf("MySQL 连接失败：%w", err)
	}

	cleanup := func() {
		_ = conn.Close()
		_ = db.Close()
		if sshClient != nil {
			_ = sshClient.Close()
		}
	}
	return conn, cleanup, nil
}

func (m *Manager) connectPostgres(ctx context.Context, loaded *LoadedDatabase, overrideDB *string) (*pgx.Conn, func(), error) {
	if ctx == nil {
		ctx = context.Background()
	}
	connCtx, cancel := context.WithTimeout(ctx, connectTimeout)
	defer cancel()

	sshClient, err := m.dialSSHTunnel(connCtx, loaded)
	if err != nil {
		return nil, nil, err
	}

	pgSSLMode := "prefer"
	switch loaded.Meta.SSLMode {
	case "disabled":
		pgSSLMode = "disable"
	case "required":
		pgSSLMode = "require"
	}

	cfg, err := pgx.ParseConfig("sslmode=" + pgSSLMode)
	if err != nil {
		if sshClient != nil {
			_ = sshClient.Close()
		}
		return nil, nil, fmt.Errorf("构造 PostgreSQL 连接配置失败：%w", err)
	}
	cfg.Host = loaded.Meta.Host
	cfg.Port = loaded.Meta.Port
	cfg.User = loaded.Meta.Username
	if loaded.Password != nil {
		cfg.Password = *loaded.Password
	}
	cfg.Database = effectiveDBName(loaded, overrideDB)
	cfg.ConnectTimeout = connectTimeout
	for _, fb := range cfg.Fallbacks {
		fb.Host = loaded.Meta.Host
		fb.Port = loaded.Meta.Port
	}

	if sshClient != nil {
		cfg.DialFunc = func(ctx context.Context, network, addr string) (net.Conn, error) {
			return sshClient.DialContext(ctx, network, addr)
		}
	}

	conn, err := pgx.ConnectConfig(connCtx, cfg)
	if err != nil {
		if sshClient != nil {
			_ = sshClient.Close()
		}
		if errors.Is(err, context.DeadlineExceeded) {
			return nil, nil, fmt.Errorf("PostgreSQL 连接超时（%ds）", int(connectTimeout.Seconds()))
		}
		return nil, nil, fmt.Errorf("PostgreSQL 连接失败：%w", err)
	}

	cleanup := func() {
		closeCtx, closeCancel := context.WithTimeout(context.Background(), 3*time.Second)
		_ = conn.Close(closeCtx)
		closeCancel()
		if sshClient != nil {
			_ = sshClient.Close()
		}
	}
	return conn, cleanup, nil
}

// ---- 测试连接 ----

func (m *Manager) TestConnection(ctx context.Context, id string) protocol.TestDatabaseResponse {
	if ctx == nil {
		ctx = context.Background()
	}
	started := time.Now()
	loaded, err := m.LoadDatabase(id)
	if err != nil {
		return protocol.TestDatabaseResponse{
			OK:           false,
			Version:      "",
			LatencyMs:    uint64(time.Since(started).Milliseconds()),
			ViaSSHTunnel: false,
			Message:      err.Error(),
		}
	}

	viaTunnel := loaded.Meta.SSHServerID != nil && strings.TrimSpace(*loaded.Meta.SSHServerID) != ""
	var version string
	var testErr error

	if loaded.Meta.DBType == "postgres" {
		conn, cleanup, cerr := m.connectPostgres(ctx, loaded, nil)
		if cerr != nil {
			testErr = cerr
		} else {
			qCtx, qCancel := context.WithTimeout(ctx, connectTimeout)
			qerr := conn.QueryRow(qCtx, "SELECT version()").Scan(&version)
			qCancel()
			cleanup()
			if qerr != nil {
				testErr = fmt.Errorf("探活查询失败：%w", qerr)
			}
		}
	} else {
		conn, cleanup, cerr := m.connectMySQL(ctx, loaded, nil)
		if cerr != nil {
			testErr = cerr
		} else {
			qCtx, qCancel := context.WithTimeout(ctx, connectTimeout)
			qerr := conn.QueryRowContext(qCtx, "SELECT VERSION()").Scan(&version)
			qCancel()
			cleanup()
			if qerr != nil {
				testErr = fmt.Errorf("探活查询失败：%w", qerr)
			}
		}
	}

	latencyMs := uint64(time.Since(started).Milliseconds())
	if testErr != nil {
		return protocol.TestDatabaseResponse{
			OK:           false,
			Version:      "",
			LatencyMs:    latencyMs,
			ViaSSHTunnel: viaTunnel,
			Message:      testErr.Error(),
		}
	}
	tunnelNote := ""
	if viaTunnel {
		tunnelNote = "，经 SSH 隧道"
	}
	return protocol.TestDatabaseResponse{
		OK:           true,
		Version:      truncateRunes(version, 120),
		LatencyMs:    latencyMs,
		ViaSSHTunnel: viaTunnel,
		Message:      fmt.Sprintf("连接成功（%s%s，耗时 %dms）", loaded.Meta.DBType, tunnelNote, latencyMs),
	}
}

// ---- 列出表 / 表结构 ----

func (m *Manager) ListTables(ctx context.Context, id string, overrideDB *string) (protocol.DbTablesResponse, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	release, err := m.acquireSlot(ctx)
	if err != nil {
		return protocol.DbTablesResponse{}, err
	}
	defer release()

	loaded, err := m.LoadDatabase(id)
	if err != nil {
		return protocol.DbTablesResponse{}, err
	}

	if loaded.Meta.DBType == "postgres" {
		conn, cleanup, err := m.connectPostgres(ctx, loaded, overrideDB)
		if err != nil {
			return protocol.DbTablesResponse{}, err
		}
		defer cleanup()

		currentDB := loaded.Meta.Database
		_ = conn.QueryRow(ctx, "SELECT current_database()").Scan(&currentDB)

		rows, err := conn.Query(ctx, `
SELECT n.nspname AS schema_name,
       c.relname AS table_name,
       CASE c.relkind
         WHEN 'r' THEN 'TABLE'
         WHEN 'p' THEN 'PARTITIONED TABLE'
         WHEN 'v' THEN 'VIEW'
         WHEN 'm' THEN 'MATERIALIZED VIEW'
         ELSE 'OTHER'
       END AS table_type,
       GREATEST(c.reltuples::bigint, 0) AS row_estimate,
       COALESCE(obj_description(c.oid, 'pg_class'), '') AS comment
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'v', 'm')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
ORDER BY n.nspname, c.relname
LIMIT 2000`)
		if err != nil {
			return protocol.DbTablesResponse{}, fmt.Errorf("查询 PostgreSQL 表列表失败：%w", err)
		}
		defer rows.Close()

		tables := make([]protocol.DbTableInfo, 0)
		for rows.Next() {
			var (
				schemaName, tableName, tableType, comment string
				rowEst                                    sql.NullInt64
			)
			if err := rows.Scan(&schemaName, &tableName, &tableType, &rowEst, &comment); err != nil {
				continue
			}
			var estPtr *int64
			if rowEst.Valid {
				v := rowEst.Int64
				estPtr = &v
			}
			tables = append(tables, protocol.DbTableInfo{
				Schema:      schemaName,
				Name:        tableName,
				TableType:   tableType,
				RowEstimate: estPtr,
				Comment:     comment,
			})
		}
		if err := rows.Err(); err != nil {
			return protocol.DbTablesResponse{}, fmt.Errorf("读取 PostgreSQL 表列表失败：%w", err)
		}
		return protocol.DbTablesResponse{
			Database: currentDB,
			Tables:   tables,
		}, nil
	}

	// MySQL
	conn, cleanup, err := m.connectMySQL(ctx, loaded, overrideDB)
	if err != nil {
		return protocol.DbTablesResponse{}, err
	}
	defer cleanup()

	currentDB := effectiveDBName(loaded, overrideDB)
	if currentDB == "" {
		var dbNull sql.NullString
		_ = conn.QueryRowContext(ctx, "SELECT DATABASE()").Scan(&dbNull)
		if dbNull.Valid {
			currentDB = dbNull.String
		}
	}
	if currentDB == "" {
		return protocol.DbTablesResponse{}, errors.New("当前连接未指定默认数据库名，请先配置 database 或在请求中传入 database 参数")
	}

	rows, err := conn.QueryContext(ctx, `
SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE,
       CAST(COALESCE(TABLE_ROWS, 0) AS SIGNED) AS ROW_EST,
       COALESCE(TABLE_COMMENT, '') AS TABLE_COMMENT
FROM information_schema.TABLES
WHERE TABLE_SCHEMA = ?
ORDER BY TABLE_NAME
LIMIT 2000`, currentDB)
	if err != nil {
		return protocol.DbTablesResponse{}, fmt.Errorf("查询 MySQL 表列表失败：%w", err)
	}
	defer rows.Close()

	tables := make([]protocol.DbTableInfo, 0)
	for rows.Next() {
		var (
			schemaBytes, nameBytes, typeBytes, commentBytes []byte
			rowEst                                          sql.NullInt64
		)
		if err := rows.Scan(&schemaBytes, &nameBytes, &typeBytes, &rowEst, &commentBytes); err != nil {
			continue
		}
		var estPtr *int64
		if rowEst.Valid {
			v := rowEst.Int64
			estPtr = &v
		}
		tables = append(tables, protocol.DbTableInfo{
			Schema:      string(schemaBytes),
			Name:        string(nameBytes),
			TableType:   string(typeBytes),
			RowEstimate: estPtr,
			Comment:     string(commentBytes),
		})
	}
	if err := rows.Err(); err != nil {
		return protocol.DbTablesResponse{}, fmt.Errorf("读取 MySQL 表列表失败：%w", err)
	}
	return protocol.DbTablesResponse{
		Database: currentDB,
		Tables:   tables,
	}, nil
}

func (m *Manager) GetTableSchema(ctx context.Context, id, table string, schema *string) (protocol.DbSchemaResponse, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	table = strings.TrimSpace(table)
	if table == "" {
		return protocol.DbSchemaResponse{}, errors.New("table 不能为空")
	}
	release, err := m.acquireSlot(ctx)
	if err != nil {
		return protocol.DbSchemaResponse{}, err
	}
	defer release()

	loaded, err := m.LoadDatabase(id)
	if err != nil {
		return protocol.DbSchemaResponse{}, err
	}

	if loaded.Meta.DBType == "postgres" {
		conn, cleanup, err := m.connectPostgres(ctx, loaded, nil)
		if err != nil {
			return protocol.DbSchemaResponse{}, err
		}
		defer cleanup()

		targetSchema := "public"
		if schema != nil && strings.TrimSpace(*schema) != "" {
			targetSchema = strings.TrimSpace(*schema)
		}

		colRows, err := conn.Query(ctx, `
SELECT a.attname AS column_name,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
       NOT a.attnotnull AS is_nullable,
       COALESCE(pk.is_pk, false) AS is_pk,
       pg_get_expr(ad.adbin, ad.adrelid) AS default_value,
       COALESCE(col_description(c.oid, a.attnum), '') AS comment
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
LEFT JOIN pg_attrdef ad ON ad.adrelid = c.oid AND ad.adnum = a.attnum
LEFT JOIN (
    SELECT unnest(conkey) AS attnum, true AS is_pk
    FROM pg_constraint
    WHERE contype = 'p'
      AND conrelid = (
          SELECT c2.oid FROM pg_class c2
          JOIN pg_namespace n2 ON n2.oid = c2.relnamespace
          WHERE n2.nspname = $1 AND c2.relname = $2
          LIMIT 1
      )
) pk ON pk.attnum = a.attnum
WHERE n.nspname = $1 AND c.relname = $2
ORDER BY a.attnum`, targetSchema, table)
		if err != nil {
			return protocol.DbSchemaResponse{}, fmt.Errorf("查询 PostgreSQL 表结构失败：%w", err)
		}
		columns := make([]protocol.DbColumnInfo, 0)
		for colRows.Next() {
			var (
				name, dataType, comment string
				nullable, isPK          bool
				defVal                  sql.NullString
			)
			if err := colRows.Scan(&name, &dataType, &nullable, &isPK, &defVal, &comment); err != nil {
				continue
			}
			var defPtr *string
			if defVal.Valid {
				v := defVal.String
				defPtr = &v
			}
			columns = append(columns, protocol.DbColumnInfo{
				Name:         name,
				DataType:     dataType,
				Nullable:     nullable,
				IsPrimaryKey: isPK,
				DefaultValue: defPtr,
				Comment:      comment,
			})
		}
		colRows.Close()

		indexes := make([]protocol.DbIndexInfo, 0)
		idxRows, idxErr := conn.Query(ctx, `
SELECT i.relname AS index_name,
       ix.indisunique AS is_unique,
       array_to_string(array_agg(a.attname ORDER BY x.ord), ',') AS cols
FROM pg_class t
JOIN pg_namespace n ON n.oid = t.relnamespace
JOIN pg_index ix ON t.oid = ix.indrelid
JOIN pg_class i ON i.oid = ix.indexrelid
JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS x(attnum, ord) ON true
JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = x.attnum
WHERE n.nspname = $1 AND t.relname = $2
GROUP BY i.relname, ix.indisunique
ORDER BY i.relname`, targetSchema, table)
		if idxErr == nil {
			for idxRows.Next() {
				var (
					idxName, colsStr string
					isUnique         bool
				)
				if err := idxRows.Scan(&idxName, &isUnique, &colsStr); err != nil {
					continue
				}
				cols := make([]string, 0)
				for _, c := range strings.Split(colsStr, ",") {
					if c != "" {
						cols = append(cols, c)
					}
				}
				indexes = append(indexes, protocol.DbIndexInfo{
					Name:    idxName,
					Unique:  isUnique,
					Columns: cols,
				})
			}
			idxRows.Close()
		}

		return protocol.DbSchemaResponse{
			Schema:  targetSchema,
			Table:   table,
			Columns: columns,
			Indexes: indexes,
		}, nil
	}

	// MySQL
	conn, cleanup, err := m.connectMySQL(ctx, loaded, schema)
	if err != nil {
		return protocol.DbSchemaResponse{}, err
	}
	defer cleanup()

	targetSchema := effectiveDBName(loaded, schema)
	if targetSchema == "" {
		return protocol.DbSchemaResponse{}, errors.New("请指定数据库名（schema）")
	}

	colRows, err := conn.QueryContext(ctx, `
SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT,
       COALESCE(COLUMN_COMMENT, '') AS COLUMN_COMMENT
FROM information_schema.COLUMNS
WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
ORDER BY ORDINAL_POSITION`, targetSchema, table)
	if err != nil {
		return protocol.DbSchemaResponse{}, fmt.Errorf("查询 MySQL 表结构失败：%w", err)
	}
	columns := make([]protocol.DbColumnInfo, 0)
	for colRows.Next() {
		var (
			nameB, typeB, nullB, keyB, commentB []byte
			defVal                              sql.NullString
		)
		if err := colRows.Scan(&nameB, &typeB, &nullB, &keyB, &defVal, &commentB); err != nil {
			continue
		}
		var defPtr *string
		if defVal.Valid {
			v := defVal.String
			defPtr = &v
		}
		columns = append(columns, protocol.DbColumnInfo{
			Name:         string(nameB),
			DataType:     string(typeB),
			Nullable:     strings.EqualFold(string(nullB), "YES"),
			IsPrimaryKey: strings.EqualFold(string(keyB), "PRI"),
			DefaultValue: defPtr,
			Comment:      string(commentB),
		})
	}
	colRows.Close()

	type idxEntry struct {
		unique bool
		cols   []string
	}
	idxMap := make(map[string]*idxEntry)
	idxRows, idxErr := conn.QueryContext(ctx, `
SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
ORDER BY INDEX_NAME, SEQ_IN_INDEX`, targetSchema, table)
	if idxErr == nil {
		for idxRows.Next() {
			var (
				nameB, colB []byte
				nonUnique   sql.NullInt64
			)
			if err := idxRows.Scan(&nameB, &nonUnique, &colB); err != nil {
				continue
			}
			name := string(nameB)
			col := string(colB)
			entry, ok := idxMap[name]
			if !ok {
				entry = &idxEntry{
					unique: nonUnique.Valid && nonUnique.Int64 == 0,
					cols:   make([]string, 0),
				}
				idxMap[name] = entry
			}
			entry.cols = append(entry.cols, col)
		}
		idxRows.Close()
	}

	idxNames := make([]string, 0, len(idxMap))
	for k := range idxMap {
		idxNames = append(idxNames, k)
	}
	sort.Strings(idxNames)
	indexes := make([]protocol.DbIndexInfo, 0, len(idxNames))
	for _, name := range idxNames {
		e := idxMap[name]
		indexes = append(indexes, protocol.DbIndexInfo{
			Name:    name,
			Unique:  e.unique,
			Columns: e.cols,
		})
	}

	return protocol.DbSchemaResponse{
		Schema:  targetSchema,
		Table:   table,
		Columns: columns,
		Indexes: indexes,
	}, nil
}

// ---- SQL 执行（含安全闸门） ----

func (m *Manager) ExecuteSQL(ctx context.Context, id string, req protocol.DbQueryRequest) (protocol.DbQueryResponse, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	sqlText := strings.TrimSpace(req.SQL)
	if sqlText == "" {
		return protocol.DbQueryResponse{}, errors.New("SQL 不能为空")
	}
	loaded, err := m.LoadDatabase(id)
	if err != nil {
		return protocol.DbQueryResponse{}, err
	}

	risk := ClassifySQL(sqlText)
	switch risk {
	case protocol.SqlRiskReadOnly:
	case protocol.SqlRiskWrite:
		if loaded.Meta.ReadOnly {
			return protocol.DbQueryResponse{}, fmt.Errorf("数据库「%s」已开启只读保护，拒绝执行写操作（INSERT/UPDATE/DELETE）", loaded.Meta.Name)
		}
		if !req.AllowWrite {
			return protocol.DbQueryResponse{}, errors.New("检测到写操作 SQL，需要用户明确审批确认后传入 allow_write=true 才能执行")
		}
	case protocol.SqlRiskDangerous:
		if loaded.Meta.ReadOnly {
			return protocol.DbQueryResponse{}, fmt.Errorf("数据库「%s」已开启只读保护，严禁执行高危/DDL SQL", loaded.Meta.Name)
		}
		if !req.AllowDangerous {
			return protocol.DbQueryResponse{}, errors.New("检测到高危 SQL（无 WHERE 的 UPDATE/DELETE 或 DROP/TRUNCATE/ALTER 等），需要显式二次确认（allow_dangerous=true）")
		}
	}

	release, err := m.acquireSlot(ctx)
	if err != nil {
		return protocol.DbQueryResponse{}, err
	}
	defer release()

	maxRows := req.MaxRows
	if maxRows == 0 {
		maxRows = 200
	}
	if maxRows < 1 {
		maxRows = 1
	}
	if maxRows > 2000 {
		maxRows = 2000
	}

	timeoutSecs := req.TimeoutSecs
	if timeoutSecs == 0 {
		timeoutSecs = 15
	}
	if timeoutSecs < 1 {
		timeoutSecs = 1
	}
	if timeoutSecs > 120 {
		timeoutSecs = 120
	}

	execCtx, cancel := context.WithTimeout(ctx, time.Duration(timeoutSecs)*time.Second)
	defer cancel()

	started := time.Now()
	var resp protocol.DbQueryResponse
	var execErr error

	if loaded.Meta.DBType == "postgres" {
		resp, execErr = m.execPostgresSQL(execCtx, loaded, req.Database, sqlText, risk, maxRows, started)
	} else {
		resp, execErr = m.execMySQLSQL(execCtx, loaded, req.Database, sqlText, risk, maxRows, started)
	}

	if execErr != nil {
		if errors.Is(execCtx.Err(), context.DeadlineExceeded) && ctx.Err() == nil {
			return protocol.DbQueryResponse{}, fmt.Errorf("SQL 执行超时（%ds）", timeoutSecs)
		}
		return protocol.DbQueryResponse{}, execErr
	}
	return resp, nil
}

func (m *Manager) execPostgresSQL(
	ctx context.Context,
	loaded *LoadedDatabase,
	overrideDB *string,
	sqlText string,
	risk protocol.SqlRiskLevel,
	maxRows int,
	started time.Time,
) (protocol.DbQueryResponse, error) {
	conn, cleanup, err := m.connectPostgres(ctx, loaded, overrideDB)
	if err != nil {
		return protocol.DbQueryResponse{}, err
	}
	defer cleanup()

	if risk == protocol.SqlRiskReadOnly {
		rows, err := conn.Query(ctx, sqlText)
		if err != nil {
			return protocol.DbQueryResponse{}, fmt.Errorf("PostgreSQL 查询失败：%w", err)
		}
		defer rows.Close()

		fds := rows.FieldDescriptions()
		columns := make([]string, len(fds))
		for i, fd := range fds {
			columns[i] = string(fd.Name)
		}
		outRows := make([][]any, 0)
		truncated := false
		for rows.Next() {
			if len(outRows) >= maxRows {
				truncated = true
				break
			}
			vals, verr := rows.Values()
			if verr != nil {
				return protocol.DbQueryResponse{}, fmt.Errorf("PostgreSQL 读取行失败：%w", verr)
			}
			rowJSON := make([]any, len(vals))
			for i, v := range vals {
				var oid uint32
				if i < len(fds) {
					oid = fds[i].DataTypeOID
				}
				rowJSON[i] = pgValToJSON(v, oid)
			}
			outRows = append(outRows, rowJSON)
		}
		if err := rows.Err(); err != nil {
			return protocol.DbQueryResponse{}, fmt.Errorf("PostgreSQL 查询失败：%w", err)
		}
		return protocol.DbQueryResponse{
			RiskLevel:    risk,
			Columns:      columns,
			Rows:         outRows,
			RowsAffected: 0,
			Truncated:    truncated,
			ElapsedMs:    uint64(time.Since(started).Milliseconds()),
		}, nil
	}

	tag, err := conn.Exec(ctx, sqlText)
	if err != nil {
		return protocol.DbQueryResponse{}, fmt.Errorf("PostgreSQL 执行失败：%w", err)
	}
	affected := uint64(0)
	if tag.RowsAffected() > 0 {
		affected = uint64(tag.RowsAffected())
	}
	return protocol.DbQueryResponse{
		RiskLevel:    risk,
		Columns:      []string{},
		Rows:         [][]any{},
		RowsAffected: affected,
		Truncated:    false,
		ElapsedMs:    uint64(time.Since(started).Milliseconds()),
	}, nil
}

func (m *Manager) execMySQLSQL(
	ctx context.Context,
	loaded *LoadedDatabase,
	overrideDB *string,
	sqlText string,
	risk protocol.SqlRiskLevel,
	maxRows int,
	started time.Time,
) (protocol.DbQueryResponse, error) {
	conn, cleanup, err := m.connectMySQL(ctx, loaded, overrideDB)
	if err != nil {
		return protocol.DbQueryResponse{}, err
	}
	defer cleanup()

	if risk == protocol.SqlRiskReadOnly {
		rows, err := conn.QueryContext(ctx, sqlText)
		if err != nil {
			return protocol.DbQueryResponse{}, fmt.Errorf("MySQL 查询失败：%w", err)
		}
		defer rows.Close()

		cols, err := rows.Columns()
		if err != nil {
			return protocol.DbQueryResponse{}, fmt.Errorf("MySQL 读取列信息失败：%w", err)
		}
		colTypes, _ := rows.ColumnTypes()
		if cols == nil {
			cols = []string{}
		}

		outRows := make([][]any, 0)
		truncated := false
		for rows.Next() {
			if len(outRows) >= maxRows {
				truncated = true
				break
			}
			rawVals := make([]any, len(cols))
			dests := make([]any, len(cols))
			for i := range rawVals {
				dests[i] = &rawVals[i]
			}
			if err := rows.Scan(dests...); err != nil {
				return protocol.DbQueryResponse{}, fmt.Errorf("MySQL 读取行失败：%w", err)
			}
			rowJSON := make([]any, len(cols))
			for i, v := range rawVals {
				dbTypeName := ""
				if i < len(colTypes) {
					dbTypeName = colTypes[i].DatabaseTypeName()
				}
				rowJSON[i] = mysqlValToJSON(v, dbTypeName)
			}
			outRows = append(outRows, rowJSON)
		}
		if err := rows.Err(); err != nil {
			return protocol.DbQueryResponse{}, fmt.Errorf("MySQL 查询失败：%w", err)
		}
		return protocol.DbQueryResponse{
			RiskLevel:    risk,
			Columns:      cols,
			Rows:         outRows,
			RowsAffected: 0,
			Truncated:    truncated,
			ElapsedMs:    uint64(time.Since(started).Milliseconds()),
		}, nil
	}

	res, err := conn.ExecContext(ctx, sqlText)
	if err != nil {
		return protocol.DbQueryResponse{}, fmt.Errorf("MySQL 执行失败：%w", err)
	}
	affected := uint64(0)
	if n, err := res.RowsAffected(); err == nil && n > 0 {
		affected = uint64(n)
	}
	return protocol.DbQueryResponse{
		RiskLevel:    risk,
		Columns:      []string{},
		Rows:         [][]any{},
		RowsAffected: affected,
		Truncated:    false,
		ElapsedMs:    uint64(time.Since(started).Milliseconds()),
	}, nil
}

// PromptSummary returns a concise database list for AI prompt injection.
func (m *Manager) PromptSummary() string {
	list, err := m.ListDatabases()
	if err != nil || len(list) == 0 {
		return ""
	}
	if len(list) > 30 {
		list = list[:30]
	}
	items := make([]string, 0, len(list))
	for _, d := range list {
		ro := ""
		if d.ReadOnly {
			ro = ", 只读"
		}
		via := ""
		if d.SSHServerID != nil && *d.SSHServerID != "" {
			via = ", SSH隧道"
		}
		items = append(items, fmt.Sprintf("[%s] %s（id=%s, %s, %s:%d/%s%s%s）",
			d.Env, d.Name, d.ID, d.DBType, d.Host, d.Port, d.Database, via, ro))
	}
	return fmt.Sprintf("已同步的数据库（只读排查可用 `db_tables` / `db_schema` / `db_query`；写操作必须先征得用户同意）：%s\n", strings.Join(items, "；"))
}

// ---- Normalization & Value Conversion Helpers ----

func NormalizeDBType(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "pg", "postgres", "postgresql":
		return "postgres"
	default:
		return "mysql"
	}
}

func DefaultPortFor(dbType string) uint16 {
	if dbType == "postgres" {
		return 5432
	}
	return 3306
}

func normalizeSSLMode(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "disabled", "disable", "off", "false":
		return "disabled"
	case "required", "require", "on", "true":
		return "required"
	default:
		return "preferred"
	}
}

func mysqlValToJSON(val any, dbTypeName string) any {
	if val == nil {
		return nil
	}
	tname := strings.ToUpper(strings.TrimSpace(dbTypeName))
	switch v := val.(type) {
	case bool, int64, uint64, float64:
		return v
	case time.Time:
		switch tname {
		case "DATE":
			return v.Format("2006-01-02")
		case "DATETIME":
			return v.Format("2006-01-02 15:04:05")
		default:
			return v.UTC().Format(time.RFC3339)
		}
	case string:
		return v
	case []byte:
		s := string(v)
		switch {
		case tname == "BOOLEAN" || tname == "BOOL":
			if s == "1" || strings.EqualFold(s, "true") {
				return true
			}
			if s == "0" || strings.EqualFold(s, "false") {
				return false
			}
			return s
		case strings.Contains(tname, "UNSIGNED") && strings.Contains(tname, "INT"):
			if u, err := strconv.ParseUint(s, 10, 64); err == nil {
				return u
			}
			return s
		case tname == "TINYINT" || tname == "SMALLINT" || tname == "MEDIUMINT" || tname == "INT" || tname == "BIGINT":
			if n, err := strconv.ParseInt(s, 10, 64); err == nil {
				return n
			}
			return s
		case tname == "FLOAT" || tname == "DOUBLE":
			if f, err := strconv.ParseFloat(s, 64); err == nil {
				return f
			}
			return s
		case tname == "JSON":
			var parsed any
			if err := json.Unmarshal(v, &parsed); err == nil {
				return parsed
			}
			return s
		case tname == "BINARY" || tname == "VARBINARY" || tname == "TINYBLOB" || tname == "BLOB" || tname == "MEDIUMBLOB" || tname == "LONGBLOB":
			if utf8.Valid(v) {
				return s
			}
			return fmt.Sprintf("<blob %d bytes>", len(v))
		default:
			return strings.ToValidUTF8(s, "\uFFFD")
		}
	default:
		return fmt.Sprint(v)
	}
}

func pgValToJSON(val any, oid uint32) any {
	if val == nil {
		return nil
	}
	switch v := val.(type) {
	case bool, int16, int32, int64, uint32, uint64, float32, float64, string, map[string]any, []any:
		return v
	case [16]byte:
		return uuid.UUID(v).String()
	case time.Time:
		switch oid {
		case pgtype.DateOID:
			return v.Format("2006-01-02")
		case pgtype.TimestampOID:
			return v.Format("2006-01-02 15:04:05")
		default:
			return v.UTC().Format(time.RFC3339)
		}
	case pgtype.Time:
		if !v.Valid {
			return nil
		}
		us := v.Microseconds
		secs := us / 1_000_000
		remUs := us % 1_000_000
		h := secs / 3600
		m := (secs % 3600) / 60
		s := secs % 60
		if remUs > 0 {
			return fmt.Sprintf("%02d:%02d:%02d.%06d", h, m, s, remUs)
		}
		return fmt.Sprintf("%02d:%02d:%02d", h, m, s)
	case pgtype.Numeric:
		if !v.Valid {
			return nil
		}
		return pgNumericToString(v)
	case []byte:
		if oid == pgtype.ByteaOID {
			return fmt.Sprintf("<bytea %d bytes>", len(v))
		}
		if oid == pgtype.JSONOID || oid == pgtype.JSONBOID {
			var parsed any
			if err := json.Unmarshal(v, &parsed); err == nil {
				return parsed
			}
		}
		return strings.ToValidUTF8(string(v), "\uFFFD")
	default:
		return fmt.Sprint(v)
	}
}

func pgNumericToString(n pgtype.Numeric) string {
	if n.NaN {
		return "NaN"
	}
	if n.InfinityModifier == pgtype.Infinity {
		return "Infinity"
	}
	if n.InfinityModifier == pgtype.NegativeInfinity {
		return "-Infinity"
	}
	if n.Int == nil {
		return "0"
	}
	intStr := n.Int.String()
	neg := false
	if strings.HasPrefix(intStr, "-") {
		neg = true
		intStr = intStr[1:]
	}
	exp := int(n.Exp)
	var out string
	switch {
	case exp == 0:
		out = intStr
	case exp > 0:
		out = intStr + strings.Repeat("0", exp)
	default:
		scale := -exp
		if len(intStr) <= scale {
			out = "0." + strings.Repeat("0", scale-len(intStr)) + intStr
		} else {
			cut := len(intStr) - scale
			out = intStr[:cut] + "." + intStr[cut:]
		}
	}
	if neg && n.Int.Cmp(big.NewInt(0)) != 0 {
		return "-" + out
	}
	return out
}

func truncateRunes(s string, max int) string {
	runes := []rune(s)
	if len(runes) <= max {
		return s
	}
	return string(runes[:max])
}
