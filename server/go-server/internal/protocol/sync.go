package protocol

import "encoding/json"

type SyncNamespace string

const (
	SyncSettings       SyncNamespace = "settings"
	SyncProfileEntries SyncNamespace = "profile_entries"
	SyncSkills         SyncNamespace = "skills"
	SyncServers        SyncNamespace = "servers"
	SyncDatabases      SyncNamespace = "databases"
	SyncWorkspaces     SyncNamespace = "workspaces"
	SyncTodos          SyncNamespace = "todos"
	SyncBrowserRecipes SyncNamespace = "browser_recipes"
	SyncPluginSettings SyncNamespace = "plugin_settings"
	SyncUserPlugins    SyncNamespace = "user_plugins"
	SyncPluginData     SyncNamespace = "plugin_data"
	SyncCliTools       SyncNamespace = "cli_tools"
	SyncCliSecrets     SyncNamespace = "cli_secrets"
	SyncScheduledJobs  SyncNamespace = "scheduled_jobs"
)

func ParseSyncNamespace(s string) (SyncNamespace, bool) {
	switch SyncNamespace(s) {
	case SyncSettings, SyncProfileEntries, SyncSkills, SyncServers, SyncDatabases,
		SyncWorkspaces, SyncTodos, SyncBrowserRecipes, SyncPluginSettings,
		SyncUserPlugins, SyncPluginData, SyncCliTools, SyncCliSecrets, SyncScheduledJobs:
		return SyncNamespace(s), true
	default:
		return "", false
	}
}

func (n SyncNamespace) IsSensitive() bool {
	switch n {
	case SyncSettings, SyncServers, SyncDatabases, SyncCliSecrets, SyncPluginSettings, SyncPluginData:
		return true
	default:
		return false
	}
}

type SyncOp string

const (
	SyncOpUpsert SyncOp = "upsert"
	SyncOpDelete SyncOp = "delete"
)

type SyncMutation struct {
	Namespace SyncNamespace   `json:"namespace"`
	EntityID  string          `json:"entity_id"`
	Op        SyncOp          `json:"op"`
	Payload   json.RawMessage `json:"payload,omitempty"`
	UpdatedAt string          `json:"updated_at"`
}

type SyncPushRequest struct {
	DeviceID       string         `json:"device_id"`
	ForceOverwrite bool           `json:"force_overwrite"`
	Mutations      []SyncMutation `json:"mutations"`
}

type SyncConflict struct {
	Namespace       SyncNamespace `json:"namespace"`
	EntityID        string        `json:"entity_id"`
	ServerUpdatedAt string        `json:"server_updated_at"`
	ClientUpdatedAt string        `json:"client_updated_at"`
}

type SyncPushResponse struct {
	LatestRev int64          `json:"latest_rev"`
	Applied   int            `json:"applied"`
	Conflicts []SyncConflict `json:"conflicts"`
}

type SyncRecord struct {
	Rev            int64           `json:"rev"`
	Namespace      SyncNamespace   `json:"namespace"`
	EntityID       string          `json:"entity_id"`
	Op             SyncOp          `json:"op"`
	Payload        json.RawMessage `json:"payload"`
	UpdatedAt      string          `json:"updated_at"`
	SourceDeviceID string          `json:"source_device_id"`
}

type SyncPullResponse struct {
	LatestRev int64        `json:"latest_rev"`
	Items     []SyncRecord `json:"items"`
	HasMore   bool         `json:"has_more"`
}

type SyncSummaryResponse struct {
	LatestRev int64            `json:"latest_rev"`
	Counts    map[string]int64 `json:"counts"`
}

type SkillFileEntry struct {
	RelPath string `json:"rel_path"`
	SHA256  string `json:"sha256"`
	Size    uint64 `json:"size"`
}

type SkillSyncManifest struct {
	Name         string           `json:"name"`
	Enabled      bool             `json:"enabled"`
	SyncedFrom   string           `json:"synced_from"`
	InternalOnly bool             `json:"internal_only"`
	Files        []SkillFileEntry `json:"files"`
	UpdatedAt    string           `json:"updated_at"`
}

type PluginSyncManifest struct {
	ID        string           `json:"id"`
	Name      string           `json:"name"`
	Version   string           `json:"version"`
	Files     []SkillFileEntry `json:"files"`
	UpdatedAt string           `json:"updated_at"`
}

type BlobCheckRequest struct {
	Hashes []string `json:"hashes"`
}

type BlobCheckResponse struct {
	Missing []string `json:"missing"`
}

type ServerSyncBundle struct {
	Server            json.RawMessage `json:"server"`
	Secret            *string         `json:"secret,omitempty"`
	PrivateKeyContent *string         `json:"private_key_content,omitempty"`
}
