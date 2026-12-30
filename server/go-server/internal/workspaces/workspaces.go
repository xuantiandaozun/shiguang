package workspaces

import (
	"encoding/json"
	"sort"
	"strings"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

func BuildOverviews(
	st *store.Store,
	servers []protocol.RemoteServerSummary,
	dbs []protocol.DatabaseProfileSummary,
) []protocol.WorkspaceOverview {
	rows, err := st.ListNamespaceActive(protocol.SyncWorkspaces)
	if err != nil {
		return []protocol.WorkspaceOverview{}
	}
	srvMap := make(map[string]protocol.RemoteServerSummary, len(servers))
	for _, s := range servers {
		srvMap[s.ID] = s
	}
	dbMap := make(map[string]protocol.DatabaseProfileSummary, len(dbs))
	for _, d := range dbs {
		dbMap[d.ID] = d
	}

	out := make([]protocol.WorkspaceOverview, 0, len(rows))
	for _, row := range rows {
		var ws protocol.SyncedWorkspace
		if err := json.Unmarshal(row.Payload, &ws); err != nil {
			continue
		}
		if strings.TrimSpace(ws.Name) == "" {
			ws.Name = row.EntityID
		}
		if ws.Aliases == nil {
			ws.Aliases = []string{}
		}
		if ws.Rules == nil {
			ws.Rules = []string{}
		}
		if ws.Notes == nil {
			ws.Notes = []string{}
		}
		srvViews := make([]protocol.WorkspaceServerView, 0, len(ws.Servers))
		for _, link := range ws.Servers {
			if s, ok := srvMap[link.ServerID]; ok {
				srvViews = append(srvViews, protocol.WorkspaceServerView{
					WorkspaceServerLink: link,
					ServerName:          s.Name,
					Host:                s.Host,
					Port:                s.Port,
					Group:               s.Group,
				})
			} else {
				srvViews = append(srvViews, protocol.WorkspaceServerView{
					WorkspaceServerLink: link,
					ServerName:          link.ServerID,
					Port:                22,
				})
			}
		}
		dbViews := make([]protocol.WorkspaceDatabaseView, 0, len(ws.Databases))
		for _, link := range ws.Databases {
			if d, ok := dbMap[link.DatabaseID]; ok {
				dbViews = append(dbViews, protocol.WorkspaceDatabaseView{
					WorkspaceDatabaseLink: link,
					DatabaseName:          d.Name,
					DBType:                d.DBType,
					Env:                   d.Env,
					ReadOnly:              d.ReadOnly,
				})
			} else {
				dbViews = append(dbViews, protocol.WorkspaceDatabaseView{
					WorkspaceDatabaseLink: link,
					DatabaseName:          link.DatabaseID,
				})
			}
		}
		out = append(out, protocol.WorkspaceOverview{
			Name:      ws.Name,
			Aliases:   ws.Aliases,
			Summary:   ws.Summary,
			Deploy:    ws.Deploy,
			Rules:     ws.Rules,
			Notes:     ws.Notes,
			Servers:   srvViews,
			Databases: dbViews,
		})
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}
