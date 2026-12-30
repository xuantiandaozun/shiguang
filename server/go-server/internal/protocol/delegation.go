package protocol

import "encoding/json"

type ContextMessage struct {
	MsgID       int64   `json:"msg_id"`
	Role        string  `json:"role"`
	Content     string  `json:"content"`
	ToolSummary *string `json:"tool_summary,omitempty"`
	CreatedAt   string  `json:"created_at"`
}

type ContextAttachment struct {
	Name        string  `json:"name"`
	ContentType string  `json:"content_type"`
	TextContent *string `json:"text_content,omitempty"`
	BlobSHA256  *string `json:"blob_sha256,omitempty"`
}

type WorkspaceHint struct {
	Name    string `json:"name"`
	Summary string `json:"summary"`
}

type SessionContextSnapshot struct {
	OriginDeviceID   string              `json:"origin_device_id"`
	OriginSessionID  int64               `json:"origin_session_id"`
	SessionTitle     string              `json:"session_title"`
	CompactedSummary *string             `json:"compacted_summary,omitempty"`
	RecentMessages   []ContextMessage    `json:"recent_messages"`
	ActiveSkills     []string            `json:"active_skills"`
	WorkspaceHint    *WorkspaceHint      `json:"workspace_hint,omitempty"`
	Attachments      []ContextAttachment `json:"attachments"`
	LastMsgID        int64               `json:"last_msg_id"`
}

type ServerExecutionPolicy struct {
	AllowWeb         bool `json:"allow_web"`
	AllowShell       bool `json:"allow_shell"`
	AllowCliTools    bool `json:"allow_cli_tools"`
	AllowSkills      bool `json:"allow_skills"`
	CheckpointOnRisk bool `json:"checkpoint_on_risk"`
	MaxRounds        int  `json:"max_rounds"`
}

func DefaultExecutionPolicy() ServerExecutionPolicy {
	return ServerExecutionPolicy{
		AllowWeb:         true,
		AllowShell:       true,
		AllowCliTools:    true,
		AllowSkills:      true,
		CheckpointOnRisk: true,
		MaxRounds:        30,
	}
}

func (p *ServerExecutionPolicy) UnmarshalJSON(data []byte) error {
	*p = DefaultExecutionPolicy()
	type alias ServerExecutionPolicy
	return json.Unmarshal(data, (*alias)(p))
}

type CreateServerTaskRequest struct {
	Title           string                  `json:"title"`
	Goal            string                  `json:"goal"`
	ContextSnapshot *SessionContextSnapshot `json:"context_snapshot,omitempty"`
	ExecutionPolicy ServerExecutionPolicy   `json:"execution_policy"`
	ModelOverride   *string                 `json:"model_override,omitempty"`
}

func (r *CreateServerTaskRequest) UnmarshalJSON(data []byte) error {
	r.ExecutionPolicy = DefaultExecutionPolicy()
	type alias CreateServerTaskRequest
	return json.Unmarshal(data, (*alias)(r))
}

type ReplyServerTaskRequest struct {
	Message           string           `json:"message"`
	DeltaMessages     []ContextMessage `json:"delta_messages"`
	ApproveCheckpoint *bool            `json:"approve_checkpoint,omitempty"`
}

type ServerTaskSummary struct {
	ID              string  `json:"id"`
	Title           string  `json:"title"`
	Goal            string  `json:"goal"`
	OriginDeviceID  string  `json:"origin_device_id"`
	OriginSessionID int64   `json:"origin_session_id"`
	Status          string  `json:"status"`
	Question        *string `json:"question"`
	Result          *string `json:"result"`
	LastMsgID       int64   `json:"last_msg_id"`
	CreatedAt       string  `json:"created_at"`
	UpdatedAt       string  `json:"updated_at"`
}

type ServerTaskMessage struct {
	ID        int64  `json:"id"`
	TaskID    string `json:"task_id"`
	Role      string `json:"role"`
	Content   string `json:"content"`
	MetaJSON  string `json:"meta_json"`
	CreatedAt string `json:"created_at"`
}

type ServerTaskDetail struct {
	Task       ServerTaskSummary   `json:"task"`
	Messages   []ServerTaskMessage `json:"messages"`
	Checkpoint json.RawMessage     `json:"checkpoint"`
}

type ServerChatSession struct {
	ID        string `json:"id"`
	Title     string `json:"title"`
	CreatedAt string `json:"created_at"`
	UpdatedAt string `json:"updated_at"`
	MsgCount  int64  `json:"msg_count"`
}

type ServerChatMessage struct {
	ID        int64  `json:"id"`
	SessionID string `json:"session_id"`
	Role      string `json:"role"`
	Content   string `json:"content"`
	Reasoning string `json:"reasoning"`
	CreatedAt string `json:"created_at"`
}

type CreateServerChatRequest struct {
	Title *string `json:"title,omitempty"`
}

type SendServerChatRequest struct {
	Content       string  `json:"content"`
	ModelOverride *string `json:"model_override,omitempty"`
}
