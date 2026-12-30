package protocol

import "encoding/json"

type DatabaseProfileSummary struct {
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
	HasPassword bool    `json:"has_password"`
}

type DatabaseSyncBundle struct {
	Profile  json.RawMessage `json:"profile"`
	Password *string         `json:"password,omitempty"`
}

type UpsertDatabaseRequest struct {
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
	Password    *string `json:"password,omitempty"`
}

func (r *UpsertDatabaseRequest) UnmarshalJSON(data []byte) error {
	r.DBType = "mysql"
	r.Env = "dev"
	r.SSLMode = "preferred"
	type alias UpsertDatabaseRequest
	if err := json.Unmarshal(data, (*alias)(r)); err != nil {
		return err
	}
	if r.DBType == "" {
		r.DBType = "mysql"
	}
	if r.Env == "" {
		r.Env = "dev"
	}
	if r.SSLMode == "" {
		r.SSLMode = "preferred"
	}
	return nil
}

type TestDatabaseResponse struct {
	OK           bool   `json:"ok"`
	Version      string `json:"version"`
	LatencyMs    uint64 `json:"latency_ms"`
	ViaSSHTunnel bool   `json:"via_ssh_tunnel"`
	Message      string `json:"message"`
}

type SqlRiskLevel string

const (
	SqlRiskReadOnly  SqlRiskLevel = "read_only"
	SqlRiskWrite     SqlRiskLevel = "write"
	SqlRiskDangerous SqlRiskLevel = "dangerous"
)

type DbQueryRequest struct {
	SQL            string  `json:"sql"`
	Database       *string `json:"database,omitempty"`
	MaxRows        int     `json:"max_rows"`
	TimeoutSecs    uint64  `json:"timeout_secs"`
	AllowWrite     bool    `json:"allow_write"`
	AllowDangerous bool    `json:"allow_dangerous"`
}

func (r *DbQueryRequest) UnmarshalJSON(data []byte) error {
	r.MaxRows = 200
	r.TimeoutSecs = 15
	type alias DbQueryRequest
	if err := json.Unmarshal(data, (*alias)(r)); err != nil {
		return err
	}
	if r.MaxRows == 0 {
		r.MaxRows = 200
	}
	if r.TimeoutSecs == 0 {
		r.TimeoutSecs = 15
	}
	return nil
}

type DbQueryResponse struct {
	RiskLevel    SqlRiskLevel `json:"risk_level"`
	Columns      []string     `json:"columns"`
	Rows         [][]any      `json:"rows"`
	RowsAffected uint64       `json:"rows_affected"`
	Truncated    bool         `json:"truncated"`
	ElapsedMs    uint64       `json:"elapsed_ms"`
}

type DbTableInfo struct {
	Schema      string `json:"schema"`
	Name        string `json:"name"`
	TableType   string `json:"table_type"`
	RowEstimate *int64 `json:"row_estimate,omitempty"`
	Comment     string `json:"comment"`
}

type DbTablesResponse struct {
	Database string        `json:"database"`
	Tables   []DbTableInfo `json:"tables"`
}

type DbColumnInfo struct {
	Name         string  `json:"name"`
	DataType     string  `json:"data_type"`
	Nullable     bool    `json:"nullable"`
	IsPrimaryKey bool    `json:"is_primary_key"`
	DefaultValue *string `json:"default_value,omitempty"`
	Comment      string  `json:"comment"`
}

type DbIndexInfo struct {
	Name    string   `json:"name"`
	Unique  bool     `json:"unique"`
	Columns []string `json:"columns"`
}

type DbSchemaResponse struct {
	Schema  string         `json:"schema"`
	Table   string         `json:"table"`
	Columns []DbColumnInfo `json:"columns"`
	Indexes []DbIndexInfo  `json:"indexes"`
}
