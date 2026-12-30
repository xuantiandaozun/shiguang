package protocol

import "encoding/json"

type RemoteServerSummary struct {
	ID                  string   `json:"id"`
	Name                string   `json:"name"`
	Host                string   `json:"host"`
	Port                uint16   `json:"port"`
	Username            string   `json:"username"`
	Group               string   `json:"group"`
	Tags                []string `json:"tags"`
	Note                string   `json:"note"`
	Auth                string   `json:"auth"`
	PrivateKey          string   `json:"private_key"`
	Fingerprint         *string  `json:"fingerprint"`
	AllowHostKeyChanges bool     `json:"allow_host_key_changes"`
	LastUsedAt          *int64   `json:"last_used_at,omitempty"`
	HasSecret           bool     `json:"has_secret"`
	HasPrivateKey       bool     `json:"has_private_key"`
}

type UpsertServerRequest struct {
	Name                string   `json:"name"`
	Host                string   `json:"host"`
	Port                uint16   `json:"port"`
	Username            string   `json:"username"`
	Group               string   `json:"group"`
	Tags                []string `json:"tags"`
	Note                string   `json:"note"`
	Auth                string   `json:"auth"`
	PrivateKey          string   `json:"private_key"`
	AllowHostKeyChanges bool     `json:"allow_host_key_changes"`
	Secret              *string  `json:"secret,omitempty"`
	PrivateKeyContent   *string  `json:"private_key_content,omitempty"`
}

func (r *UpsertServerRequest) UnmarshalJSON(data []byte) error {
	r.Port = 22
	r.Auth = "password"
	type alias UpsertServerRequest
	if err := json.Unmarshal(data, (*alias)(r)); err != nil {
		return err
	}
	if r.Port == 0 {
		r.Port = 22
	}
	if r.Auth == "" {
		r.Auth = "password"
	}
	if r.Tags == nil {
		r.Tags = []string{}
	}
	return nil
}

type TestServerResponse struct {
	Status              string  `json:"status"`
	Fingerprint         *string `json:"fingerprint,omitempty"`
	ExpectedFingerprint *string `json:"expected_fingerprint,omitempty"`
	Message             string  `json:"message"`
}

type TrustHostKeyRequest struct {
	Fingerprint string `json:"fingerprint"`
}

type SshExecRequest struct {
	Command     string  `json:"command"`
	Workdir     *string `json:"workdir,omitempty"`
	TimeoutSecs uint64  `json:"timeout_secs"`
	WaitMs      uint64  `json:"wait_ms"`
}

func (r *SshExecRequest) UnmarshalJSON(data []byte) error {
	r.TimeoutSecs = 600
	type alias SshExecRequest
	if err := json.Unmarshal(data, (*alias)(r)); err != nil {
		return err
	}
	if r.TimeoutSecs == 0 {
		r.TimeoutSecs = 600
	}
	return nil
}

type RemoteExecTask struct {
	ID          string  `json:"id"`
	ServerID    string  `json:"server_id"`
	ServerName  string  `json:"server_name"`
	Command     string  `json:"command"`
	Workdir     *string `json:"workdir,omitempty"`
	Status      string  `json:"status"`
	ExitCode    *int32  `json:"exit_code,omitempty"`
	Error       *string `json:"error,omitempty"`
	OutputBytes uint64  `json:"output_bytes"`
	StartedAt   string  `json:"started_at"`
	FinishedAt  *string `json:"finished_at,omitempty"`
}

type RemoteExecTaskOutputResponse struct {
	Task       RemoteExecTask `json:"task"`
	Output     string         `json:"output"`
	NextOffset uint64         `json:"next_offset"`
	HasMore    bool           `json:"has_more"`
}

type SftpEntry struct {
	Name        string `json:"name"`
	Path        string `json:"path"`
	IsDir       bool   `json:"is_dir"`
	Size        uint64 `json:"size"`
	Modified    *int64 `json:"modified,omitempty"`
	Permissions string `json:"permissions"`
}

type SftpListResponse struct {
	Path      string      `json:"path"`
	Entries   []SftpEntry `json:"entries"`
	Truncated bool        `json:"truncated"`
}

type SftpReadTextResponse struct {
	Path      string `json:"path"`
	Content   string `json:"content"`
	Size      uint64 `json:"size"`
	Truncated bool   `json:"truncated"`
	FromTail  bool   `json:"from_tail"`
}

type TerminalWsClientMsg struct {
	Type     string  `json:"type"`
	Data     string  `json:"data,omitempty"`
	Encoding *string `json:"encoding,omitempty"`
	Cols     uint32  `json:"cols,omitempty"`
	Rows     uint32  `json:"rows,omitempty"`
}

type TerminalWsServerMsg struct {
	Type       string `json:"type"`
	ServerID   string `json:"server_id,omitempty"`
	ServerName string `json:"server_name,omitempty"`
	Data       string `json:"data,omitempty"`
	Code       *int32 `json:"code,omitempty"`
	Reason     string `json:"reason,omitempty"`
	Message    string `json:"message,omitempty"`
}
