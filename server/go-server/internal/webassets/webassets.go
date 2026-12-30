package webassets

import (
	"embed"
	"io/fs"
	"mime"
	"net/http"
	"path/filepath"
	"strings"
)

//go:embed all:dist
var embeddedDist embed.FS

func ServeHTTP(w http.ResponseWriter, r *http.Request) {
	sub, err := fs.Sub(embeddedDist, "dist")
	if err != nil {
		http.Error(w, "Web console not built", http.StatusNotFound)
		return
	}
	p := strings.TrimPrefix(r.URL.Path, "/")
	if p == "" {
		p = "index.html"
	}
	if data, err := fs.ReadFile(sub, p); err == nil {
		writeAsset(w, p, data)
		return
	}
	// SPA fallback
	if data, err := fs.ReadFile(sub, "index.html"); err == nil {
		writeAsset(w, "index.html", data)
		return
	}
	http.Error(w, "Web console not built", http.StatusNotFound)
}

func writeAsset(w http.ResponseWriter, name string, body []byte) {
	ct := mime.TypeByExtension(filepath.Ext(name))
	if ct == "" {
		ct = "application/octet-stream"
	}
	cache := "no-cache"
	if strings.HasPrefix(name, "assets/") {
		cache = "public, max-age=31536000, immutable"
	}
	w.Header().Set("Content-Type", ct)
	w.Header().Set("Cache-Control", cache)
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(body)
}
