package dbmgr

import (
	"net/http"
	"strings"

	"github.com/go-chi/chi/v5"

	"shiguang-server/internal/httpx"
	"shiguang-server/internal/protocol"
)

// RegisterRoutes mounts all database CRUD, test, schema inspection, and SQL query endpoints on r.
func (m *Manager) RegisterRoutes(r chi.Router, auth httpx.Authenticator) {
	requireAuth := func(w http.ResponseWriter, req *http.Request) bool {
		if auth == nil {
			return true
		}
		if _, ok := auth.Authenticate(req, ""); !ok {
			httpx.WriteError(w, http.StatusUnauthorized, "未授权或令牌无效")
			return false
		}
		return true
	}

	r.Get("/databases", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		list, err := m.ListDatabases()
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, list)
	})

	r.Post("/databases", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		var body protocol.UpsertDatabaseRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		db, err := m.CreateDatabase(body)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, db)
	})

	r.Get("/databases/{id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		db, err := m.GetDatabase(id)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		if db == nil {
			httpx.WriteError(w, http.StatusNotFound, "未找到指定数据库连接")
			return
		}
		httpx.WriteJSON(w, http.StatusOK, db)
	})

	r.Put("/databases/{id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		var body protocol.UpsertDatabaseRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		db, err := m.UpdateDatabase(id, body)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, db)
	})

	r.Delete("/databases/{id}", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		if err := m.DeleteDatabase(id); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, map[string]bool{"ok": true})
	})

	r.Post("/databases/{id}/test", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		res := m.TestConnection(req.Context(), id)
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Get("/databases/{id}/tables", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		var dbPtr *string
		if raw := strings.TrimSpace(req.URL.Query().Get("database")); raw != "" {
			dbPtr = &raw
		}
		res, err := m.ListTables(req.Context(), id, dbPtr)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Get("/databases/{id}/schema", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		q := req.URL.Query()
		table := q.Get("table")
		if strings.TrimSpace(table) == "" {
			httpx.WriteError(w, http.StatusBadRequest, "table 不能为空")
			return
		}
		var schemaPtr *string
		if raw := strings.TrimSpace(q.Get("schema")); raw != "" {
			schemaPtr = &raw
		}
		res, err := m.GetTableSchema(req.Context(), id, table, schemaPtr)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})

	r.Post("/databases/{id}/query", func(w http.ResponseWriter, req *http.Request) {
		if !requireAuth(w, req) {
			return
		}
		id := chi.URLParam(req, "id")
		var body protocol.DbQueryRequest
		if err := httpx.DecodeJSON(req, &body); err != nil {
			httpx.WriteError(w, http.StatusBadRequest, "无效的 JSON 请求体: "+err.Error())
			return
		}
		res, err := m.ExecuteSQL(req.Context(), id, body)
		if err != nil {
			httpx.WriteError(w, http.StatusBadRequest, err.Error())
			return
		}
		httpx.WriteJSON(w, http.StatusOK, res)
	})
}
