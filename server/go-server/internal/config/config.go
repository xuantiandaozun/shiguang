package config

import (
	"crypto/rand"
	"encoding/base64"
	"encoding/hex"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
)

const ServerVersion = "0.1.0"

type ServerConfig struct {
	Bind               string
	DataDir            string
	MasterKey          [32]byte
	BootstrapToken     string
	PublicURL          string
	Workers            int
	MaxConcurrentTasks int
}

func FromEnv() (ServerConfig, error) {
	bind := strings.TrimSpace(os.Getenv("SHIGUANG_BIND"))
	if bind == "" {
		bind = "0.0.0.0:18790"
	}
	dataDir := strings.TrimSpace(os.Getenv("SHIGUANG_DATA_DIR"))
	if dataDir == "" {
		dataDir = "./shiguang-data"
	}
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		return ServerConfig{}, fmt.Errorf("创建数据目录失败 %s: %w", dataDir, err)
	}

	masterKey, err := loadOrCreateMasterKey(dataDir)
	if err != nil {
		return ServerConfig{}, err
	}
	bootstrapToken, err := loadOrCreateBootstrapToken(dataDir)
	if err != nil {
		return ServerConfig{}, err
	}
	publicURL := strings.TrimRight(strings.TrimSpace(os.Getenv("SHIGUANG_PUBLIC_URL")), "/")

	workers := 2
	if raw := strings.TrimSpace(os.Getenv("SHIGUANG_WORKERS")); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil {
			workers = clampInt(n, 1, 8)
		}
	}
	maxConcurrent := 3
	if raw := strings.TrimSpace(os.Getenv("SHIGUANG_MAX_CONCURRENT_TASKS")); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil {
			maxConcurrent = clampInt(n, 1, 16)
		}
	}

	return ServerConfig{
		Bind:               bind,
		DataDir:            dataDir,
		MasterKey:          masterKey,
		BootstrapToken:     bootstrapToken,
		PublicURL:          publicURL,
		Workers:            workers,
		MaxConcurrentTasks: maxConcurrent,
	}, nil
}

func ForTest(dataDir string, bootstrapToken string) ServerConfig {
	var key [32]byte
	_, _ = rand.Read(key[:])
	return ServerConfig{
		Bind:               "127.0.0.1:0",
		DataDir:            dataDir,
		MasterKey:          key,
		BootstrapToken:     bootstrapToken,
		PublicURL:          "",
		Workers:            2,
		MaxConcurrentTasks: 2,
	}
}

func parseKey32(raw string) ([32]byte, error) {
	var out [32]byte
	trimmed := strings.TrimSpace(raw)
	if len(trimmed) == 64 {
		if b, err := hex.DecodeString(trimmed); err == nil && len(b) == 32 {
			copy(out[:], b)
			return out, nil
		}
	}
	if b, err := base64.StdEncoding.DecodeString(trimmed); err == nil && len(b) == 32 {
		copy(out[:], b)
		return out, nil
	}
	return out, fmt.Errorf("SHIGUANG_MASTER_KEY 必须是 64 位 hex 或 32 字节 base64")
}

func loadOrCreateMasterKey(dataDir string) ([32]byte, error) {
	if raw := strings.TrimSpace(os.Getenv("SHIGUANG_MASTER_KEY")); raw != "" {
		return parseKey32(raw)
	}
	keyFile := filepath.Join(dataDir, ".master.key")
	if b, err := os.ReadFile(keyFile); err == nil {
		return parseKey32(string(b))
	}
	var key [32]byte
	if _, err := rand.Read(key[:]); err != nil {
		return key, err
	}
	if err := os.WriteFile(keyFile, []byte(hex.EncodeToString(key[:])), 0o600); err != nil {
		return key, err
	}
	SetOwnerOnlyPerm(keyFile)
	return key, nil
}

func loadOrCreateBootstrapToken(dataDir string) (string, error) {
	if raw := strings.TrimSpace(os.Getenv("SHIGUANG_BOOTSTRAP_TOKEN")); raw != "" {
		return raw, nil
	}
	tokenFile := filepath.Join(dataDir, ".bootstrap.token")
	if b, err := os.ReadFile(tokenFile); err == nil {
		if s := strings.TrimSpace(string(b)); s != "" {
			return s, nil
		}
	}
	var buf [24]byte
	if _, err := rand.Read(buf[:]); err != nil {
		return "", err
	}
	tok := "sg_" + hex.EncodeToString(buf[:])
	if err := os.WriteFile(tokenFile, []byte(tok), 0o600); err != nil {
		return "", err
	}
	SetOwnerOnlyPerm(tokenFile)
	return tok, nil
}

func SetOwnerOnlyPerm(path string) {
	if runtime.GOOS != "windows" {
		_ = os.Chmod(path, 0o600)
	}
}

// CurrentRSSKB reads resident memory in KB from /proc/self/statm on Linux.
func CurrentRSSKB() *uint64 {
	if runtime.GOOS != "linux" {
		return nil
	}
	b, err := os.ReadFile("/proc/self/statm")
	if err != nil {
		return nil
	}
	fields := strings.Fields(string(b))
	if len(fields) < 2 {
		return nil
	}
	pages, err := strconv.ParseUint(fields[1], 10, 64)
	if err != nil {
		return nil
	}
	kb := pages * uint64(os.Getpagesize()) / 1024
	return &kb
}

func clampInt(v, lo, hi int) int {
	if v < lo {
		return lo
	}
	if v > hi {
		return hi
	}
	return v
}
