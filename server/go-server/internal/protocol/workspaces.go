package protocol

type WorkspaceServerLink struct {
	ServerID    string `json:"server_id"`
	Role        string `json:"role"`
	ServiceName string `json:"service_name"`
	LogPath     string `json:"log_path"`
	RestartCmd  string `json:"restart_cmd"`
}

type WorkspaceDatabaseLink struct {
	DatabaseID string `json:"database_id"`
	Role       string `json:"role"`
	Note       string `json:"note"`
}

type SyncedWorkspace struct {
	Name      string                  `json:"name"`
	Aliases   []string                `json:"aliases"`
	Summary   string                  `json:"summary"`
	Deploy    string                  `json:"deploy"`
	Rules     []string                `json:"rules"`
	Notes     []string                `json:"notes"`
	Servers   []WorkspaceServerLink   `json:"servers"`
	Databases []WorkspaceDatabaseLink `json:"databases"`
}

type WorkspaceServerView struct {
	WorkspaceServerLink
	ServerName string `json:"server_name"`
	Host       string `json:"host"`
	Port       uint16 `json:"port"`
	Group      string `json:"group"`
}

type WorkspaceDatabaseView struct {
	WorkspaceDatabaseLink
	DatabaseName string `json:"database_name"`
	DBType       string `json:"db_type"`
	Env          string `json:"env"`
	ReadOnly     bool   `json:"read_only"`
}

type WorkspaceOverview struct {
	Name      string                  `json:"name"`
	Aliases   []string                `json:"aliases"`
	Summary   string                  `json:"summary"`
	Deploy    string                  `json:"deploy"`
	Rules     []string                `json:"rules"`
	Notes     []string                `json:"notes"`
	Servers   []WorkspaceServerView   `json:"servers"`
	Databases []WorkspaceDatabaseView `json:"databases"`
}
