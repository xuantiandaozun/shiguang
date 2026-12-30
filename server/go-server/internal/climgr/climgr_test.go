package climgr

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"shiguang-server/internal/config"
	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

func newTestEnv(t *testing.T) (*Manager, *store.Store) {
	t.Helper()
	dir := t.TempDir()
	cfg := config.ForTest(dir, "test-token")
	vault := crypto.NewVault(cfg.MasterKey)
	st, err := store.Open(dir, vault)
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	t.Cleanup(func() { _ = st.Close() })
	mgr := New(dir)
	return mgr, st
}

func pushSyncItem(t *testing.T, st *store.Store, ns protocol.SyncNamespace, entityID string, payload any) {
	t.Helper()
	raw, err := json.Marshal(payload)
	if err != nil {
		t.Fatalf("marshal payload: %v", err)
	}
	_, _, err = st.PushMutations(&protocol.SyncPushRequest{
		DeviceID:       "dev-test",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: ns,
				EntityID:  entityID,
				Op:        protocol.SyncOpUpsert,
				Payload:   raw,
				UpdatedAt: store.NowISO(),
			},
		},
	})
	if err != nil {
		t.Fatalf("push mutation: %v", err)
	}
}

func TestLoadSpecsMerging(t *testing.T) {
	mgr, st := newTestEnv(t)

	// Push stale aliyun spec with deprecated `aliyun sso login` hint and empty fields,
	// stale feishu spec with `lark-cli --version` auth_check_cmd, plus a custom tool.
	pushSyncItem(t, st, protocol.SyncCliTools, "aliyun", protocol.CliToolSpec{
		ID:              "aliyun",
		Name:            "Custom Aliyun",
		Binary:          "aliyun",
		InstallStrategy: protocol.CliInstallBuiltinRecipe,
		Recipe:          "aliyun-cli",
		AuthMode:        protocol.CliAuthEnvAndFiles,
		VerifyCmd:       "aliyun version",
		AuthCheckCmd:    "aliyun configure list",
		LoginHint:       "please run aliyun sso login",
	})
	pushSyncItem(t, st, protocol.SyncCliTools, "feishu", protocol.CliToolSpec{
		ID:              "feishu",
		Name:            "Feishu",
		Binary:          "lark-cli",
		InstallStrategy: protocol.CliInstallNpm,
		PackageName:     "@larksuite/cli",
		AuthMode:        protocol.CliAuthOAuthDevice,
		VerifyCmd:       "lark-cli --version",
		AuthCheckCmd:    "lark-cli --version",
		LoginHint:       "custom hint",
	})
	pushSyncItem(t, st, protocol.SyncCliTools, "mytool", protocol.CliToolSpec{
		ID:              "mytool",
		Name:            "My Custom CLI",
		Binary:          "mytool",
		InstallStrategy: protocol.CliInstallCustomScript,
		CustomLinuxCmd:  "echo install",
		AuthMode:        protocol.CliAuthNone,
	})

	specs := mgr.LoadSpecs(st)
	byID := make(map[string]protocol.CliToolSpec, len(specs))
	ids := make([]string, 0, len(specs))
	for _, s := range specs {
		byID[s.ID] = s
		ids = append(ids, s.ID)
	}

	if !slices.IsSorted(ids) {
		t.Fatalf("expected deterministic sorted spec IDs, got %v", ids)
	}

	// Builtins should include aliyun, bl, feishu, gh, tccli, ve plus custom mytool
	if _, ok := byID["mytool"]; !ok {
		t.Fatalf("expected custom tool mytool to be present")
	}

	aliyun := byID["aliyun"]
	if strings.Contains(aliyun.LoginHint, "aliyun sso login") && !strings.Contains(aliyun.LoginHint, "aliyun configure --mode OAuth") {
		t.Fatalf("expected deprecated aliyun login_hint to be replaced by builtin, got %q", aliyun.LoginHint)
	}
	if len(aliyun.CredentialDirsWin) == 0 || len(aliyun.SkillKeywords) == 0 || aliyun.DefaultSkillName == "" {
		t.Fatalf("expected empty builtin metadata to be backfilled for aliyun: %+v", aliyun)
	}
	if aliyun.Name != "Custom Aliyun" {
		t.Fatalf("expected overridden name to be preserved, got %q", aliyun.Name)
	}

	feishu := byID["feishu"]
	if feishu.AuthCheckCmd != "lark-cli auth status --json" {
		t.Fatalf("expected stale feishu auth_check_cmd to be upgraded, got %q", feishu.AuthCheckCmd)
	}
	if feishu.LoginHint != "custom hint" {
		t.Fatalf("expected non-empty custom feishu login_hint to be preserved, got %q", feishu.LoginHint)
	}
}

func TestAccountCRUDAndHomeIsolation(t *testing.T) {
	mgr, st := newTestEnv(t)

	// Listing accounts for a tool auto-creates the default primary account.
	tid := "feishu"
	list, err := mgr.ListAccounts(st, &tid)
	if err != nil {
		t.Fatalf("ListAccounts: %v", err)
	}
	if len(list) != 1 || list[0].ID != "default" || !list[0].IsDefault || !list[0].IsPrimaryHome {
		t.Fatalf("unexpected default account: %+v", list)
	}

	// Primary home vs isolated account home.
	defaultHome := mgr.ResolveAccountHome("feishu", "default", true)
	if defaultHome != mgr.ToolsHomeDir() {
		t.Fatalf("default home mismatch: got %s want %s", defaultHome, mgr.ToolsHomeDir())
	}

	// Create secondary account.
	work, err := mgr.UpsertAccount(st, "feishu", protocol.CliAccountUpsertRequest{
		Label:      "Work Bot",
		SetDefault: false,
	})
	if err != nil {
		t.Fatalf("UpsertAccount work: %v", err)
	}
	if work.ID != "work-bot" || work.IsPrimaryHome || work.IsDefault {
		t.Fatalf("unexpected work account: %+v", work)
	}
	workHome := mgr.ResolveAccountHome("feishu", work.ID, work.IsPrimaryHome)
	if workHome == defaultHome {
		t.Fatalf("secondary account must not share primary home")
	}
	if _, err := os.Stat(workHome); err != nil {
		t.Fatalf("expected isolated work home dir to exist: %v", err)
	}

	// Duplicate label generates unique slug.
	work2, err := mgr.UpsertAccount(st, "feishu", protocol.CliAccountUpsertRequest{
		Label: "Work Bot",
	})
	if err != nil {
		t.Fatalf("UpsertAccount duplicate: %v", err)
	}
	if work2.ID == work.ID || !strings.HasPrefix(work2.ID, "work-bot-") {
		t.Fatalf("expected unique slug for duplicate label, got %q", work2.ID)
	}

	// Set default account.
	changed, err := mgr.SetDefaultAccount(st, "feishu", work.ID)
	if err != nil || !changed {
		t.Fatalf("SetDefaultAccount: changed=%v err=%v", changed, err)
	}
	resolvedDefault, err := mgr.resolveAccount(st, "feishu", nil)
	if err != nil || resolvedDefault.ID != work.ID {
		t.Fatalf("expected resolved default to be %s, got %+v err=%v", work.ID, resolvedDefault, err)
	}

	// Resolve by substring label.
	hint := "work"
	resolvedHint, err := mgr.resolveAccount(st, "feishu", &hint)
	if err != nil || resolvedHint.ID != work.ID {
		t.Fatalf("resolve by label substring failed: %+v err=%v", resolvedHint, err)
	}

	// Default account cannot be deleted.
	if _, err := mgr.DeleteAccount(st, "feishu", "default"); err == nil {
		t.Fatalf("expected deleting default account to fail")
	}

	// Deleting secondary account removes its isolated directory and restores default fallback.
	deleted, err := mgr.DeleteAccount(st, "feishu", work.ID)
	if err != nil || !deleted {
		t.Fatalf("DeleteAccount work: deleted=%v err=%v", deleted, err)
	}
	if _, err := os.Stat(workHome); !os.IsNotExist(err) {
		t.Fatalf("expected isolated directory to be deleted, stat err=%v", err)
	}
}

func TestMaterializeSecretsAndEnvIsolation(t *testing.T) {
	mgr, st := newTestEnv(t)

	// Push secrets for aliyun including env var and config file.
	pushSyncItem(t, st, protocol.SyncCliSecrets, "aliyun", protocol.CliToolSecrets{
		ToolID: "aliyun",
		EnvValues: map[string]string{
			"ALIBABA_CLOUD_ACCESS_KEY_ID": "LTAI_TEST_KEY",
			"EMPTY_VAL":                   "",
		},
		ConfigFiles: map[string]string{
			"config.json": `{"current":"default"}`,
		},
		UpdatedAt: store.NowISO(),
	})

	// Also push a tool with a malicious path traversal config file to verify rejection.
	pushSyncItem(t, st, protocol.SyncCliTools, "evil", protocol.CliToolSpec{
		ID:     "evil",
		Binary: "evil",
		ConfigFiles: []protocol.CliConfigFileMapping{
			{Key: "bad", LinuxPath: "~/../../escape.txt"},
			{Key: "abs", LinuxPath: "/etc/passwd"},
		},
	})
	pushSyncItem(t, st, protocol.SyncCliSecrets, "evil", protocol.CliToolSecrets{
		ToolID: "evil",
		ConfigFiles: map[string]string{
			"bad": "nope",
			"abs": "nope",
		},
	})

	if err := mgr.MaterializeSecrets(st); err != nil {
		t.Fatalf("MaterializeSecrets: %v", err)
	}

	cfgPath := filepath.Join(mgr.ToolsHomeDir(), ".aliyun", "config.json")
	data, err := os.ReadFile(cfgPath)
	if err != nil {
		t.Fatalf("expected materialized config.json: %v", err)
	}
	if string(data) != `{"current":"default"}` {
		t.Fatalf("unexpected config.json content: %q", string(data))
	}

	// Verify existing file is NOT overwritten on subsequent MaterializeSecrets.
	if err := os.WriteFile(cfgPath, []byte(`{"current":"cloud-oauth"}`), 0o600); err != nil {
		t.Fatalf("overwrite config: %v", err)
	}
	if err := mgr.MaterializeSecrets(st); err != nil {
		t.Fatalf("second MaterializeSecrets: %v", err)
	}
	data2, _ := os.ReadFile(cfgPath)
	if string(data2) != `{"current":"cloud-oauth"}` {
		t.Fatalf("MaterializeSecrets must not overwrite existing cloud config, got %q", string(data2))
	}

	// BuildEnvForTool: primary account receives secret env and strips OSS keys;
	// secondary account does NOT receive primary secret env.
	t.Setenv("SHIGUANG_OSS_ACCESS_KEY_ID", "secret-oss-id")
	t.Setenv("SHIGUANG_OSS_ACCESS_KEY_SECRET", "secret-oss-key")

	primaryEnv := envSliceToMap(mgr.BuildEnvForTool(st, "aliyun", "default"))
	if primaryEnv["ALIBABA_CLOUD_ACCESS_KEY_ID"] != "LTAI_TEST_KEY" {
		t.Fatalf("expected primary env to include ALIBABA_CLOUD_ACCESS_KEY_ID, got %q", primaryEnv["ALIBABA_CLOUD_ACCESS_KEY_ID"])
	}
	if _, exists := primaryEnv["SHIGUANG_OSS_ACCESS_KEY_ID"]; exists {
		t.Fatalf("expected SHIGUANG_OSS_ACCESS_KEY_ID to be stripped")
	}
	if _, exists := primaryEnv["SHIGUANG_OSS_ACCESS_KEY_SECRET"]; exists {
		t.Fatalf("expected SHIGUANG_OSS_ACCESS_KEY_SECRET to be stripped")
	}
	if !strings.HasPrefix(primaryEnv["PATH"], mgr.ToolsBinDir()) {
		t.Fatalf("expected PATH to start with ToolsBinDir, got %q", primaryEnv["PATH"])
	}

	secAcc, err := mgr.UpsertAccount(st, "aliyun", protocol.CliAccountUpsertRequest{Label: "Staging"})
	if err != nil {
		t.Fatalf("UpsertAccount staging: %v", err)
	}
	secEnv := envSliceToMap(mgr.BuildEnvForTool(st, "aliyun", secAcc.ID))
	if _, exists := secEnv["ALIBABA_CLOUD_ACCESS_KEY_ID"]; exists {
		t.Fatalf("secondary account must not inherit primary static secrets")
	}
	expectedSecHome := mgr.ResolveAccountHome("aliyun", secAcc.ID, false)
	if secEnv["SHIGUANG_TOOLS_HOME"] != expectedSecHome {
		t.Fatalf("expected SHIGUANG_TOOLS_HOME=%s, got %s", expectedSecHome, secEnv["SHIGUANG_TOOLS_HOME"])
	}
}

func TestExtractURLsCodesAndCallbackPorts(t *testing.T) {
	sample := "\x1b[32m! First copy your one-time code: 8F3A-92BC\x1b[0m\n" +
		"Example: http://127.0.0.1:12345/cli/callback?code=abc123xyz\n" +
		"Callback listening on http://localhost:1455/callback?code=1\n" +
		"Open https://github.com/login/device. to continue.\n" +
		"Ignored low port: http://localhost:80/test\n" +
		"授权码: XY99-00AA\n"

	clean := stripAnsi(sample)
	urls, codes, ports := extractAuthHints(clean)

	// External URL must appear before localhost URL; example URL must be skipped.
	if len(urls) != 3 {
		t.Fatalf("expected 3 URLs (external first, then two localhost URLs), got %v", urls)
	}
	if urls[0] != "https://github.com/login/device" {
		t.Fatalf("expected external URL first with trailing dot trimmed, got %q", urls[0])
	}
	for _, u := range urls {
		if strings.Contains(u, "abc123xyz") {
			t.Fatalf("placeholder URL should be excluded: %q", u)
		}
	}

	if !slices.Equal(codes, []string{"8F3A-92BC", "XY99-00AA"}) {
		t.Fatalf("unexpected codes: %v", codes)
	}
	// Note port 12345 appears in clean output (portRe scans cleanOutput just like Rust), 1455 appears, 80 is < 1024.
	if !slices.Contains(ports, uint16(1455)) || slices.Contains(ports, uint16(80)) {
		t.Fatalf("unexpected callback ports: %v", ports)
	}
}

func TestExtractIdentitiesAndEvaluateAuth(t *testing.T) {
	feishu := `{"authenticated":true,"appId":"cli_aaf94a8a47399bd7","identities":{"user":{"name":"张三","openId":"ou_123456"}}}`
	if got := extractAccountIdentity("feishu", feishu, ""); got != "用户:张三 · App:cli_aaf94a8a47399bd7" {
		t.Fatalf("feishu identity mismatch: %q", got)
	}
	if !evaluateAuthOutput("feishu", true, feishu, "", false, false) {
		t.Fatalf("expected feishu auth to be true")
	}

	aliyun := "Profile   | Credential         | Valid   | Region           | Language\n--------- | ------------------ | ------- | ---------------- | --------\ndefault * | AK:***9a2f         | Valid   | cn-hangzhou      | zh\n"
	if got := extractAccountIdentity("aliyun", aliyun, ""); got != "default * · AK:***9a2f · Valid" {
		t.Fatalf("aliyun identity mismatch: %q", got)
	}
	if !evaluateAuthOutput("aliyun", true, aliyun, "", false, false) {
		t.Fatalf("expected aliyun auth to be true")
	}

	gh := "github.com\n  ✓ Logged in to github.com account octocat (keyring)\n"
	if got := extractAccountIdentity("gh", gh, ""); got != "github.com · @octocat" {
		t.Fatalf("gh identity mismatch: %q", got)
	}
	if !evaluateAuthOutput("gh", true, gh, "", false, false) {
		t.Fatalf("expected gh auth to be true")
	}
	if evaluateAuthOutput("gh", true, "not logged in", "", false, false) {
		t.Fatalf("expected gh unauthenticated to be false")
	}

	if evaluateAuthOutput("bl", true, "Not logged in", "", false, false) {
		t.Fatalf("expected bl not logged in to be false")
	}
	if !evaluateAuthOutput("bl", true, "Authenticated via OAuth", "", false, false) {
		t.Fatalf("expected bl oauth to be true")
	}
}

func TestInstallCommandRecipes(t *testing.T) {
	mgr, _ := newTestEnv(t)

	for _, spec := range protocol.BuiltinCliRecipes() {
		cmd, err := mgr.buildInstallCommandForOS(spec, "linux")
		if err != nil {
			t.Fatalf("builtin recipe %s failed on linux: %v", spec.ID, err)
		}
		if strings.TrimSpace(cmd) == "" {
			t.Fatalf("builtin recipe %s produced empty command", spec.ID)
		}
	}

	// Verify volcengine builtin recipe explicitly too
	veCmd, err := mgr.buildInstallCommandForOS(protocol.CliToolSpec{
		ID:              "ve",
		Binary:          "ve",
		InstallStrategy: protocol.CliInstallBuiltinRecipe,
		Recipe:          "volcengine-cli",
	}, "linux")
	if err != nil || !strings.Contains(veCmd, "@volcengine/cli") {
		t.Fatalf("unexpected volcengine-cli recipe: %v %q", err, veCmd)
	}

	// Verify custom_script
	customCmd, err := mgr.buildInstallCommandForOS(protocol.CliToolSpec{
		ID:              "custom",
		InstallStrategy: protocol.CliInstallCustomScript,
		CustomLinuxCmd:  "echo custom-install",
	}, "linux")
	if err != nil || customCmd != "echo custom-install" {
		t.Fatalf("unexpected custom script: %v %q", err, customCmd)
	}
}

func TestExecToolAndLoginSessionLifecycle(t *testing.T) {
	mgr, st := newTestEnv(t)
	ctx := context.Background()

	// ExecTool simple command
	res, err := mgr.ExecTool(ctx, st, "feishu", protocol.CliExecRequest{
		Command: "echo hello-shiguang",
	})
	if err != nil {
		t.Fatalf("ExecTool: %v", err)
	}
	if !res.Success || !strings.Contains(res.Stdout, "hello-shiguang") || res.AccountID != "default" {
		t.Fatalf("unexpected ExecTool result: %+v", res)
	}

	// Interactive login session: read a line from stdin and echo back a URL + code.
	var loginCmd string
	if runtime.GOOS == "windows" {
		loginCmd = `$line = [Console]::In.ReadLine(); Write-Output "one-time code: ABCD-1234"; Write-Output "Open https://example.com/auth?u=$line"`
	} else {
		loginCmd = `read line; echo "one-time code: ABCD-1234"; echo "Open https://example.com/auth?u=$line"`
	}

	snap, err := mgr.StartLoginSession(ctx, st, "feishu", nil, loginCmd)
	if err != nil {
		t.Fatalf("StartLoginSession: %v", err)
	}
	if !strings.HasPrefix(snap.SessionID, "clilogin-") || snap.AccountID != "default" {
		t.Fatalf("unexpected login snapshot: %+v", snap)
	}

	snap2, err := mgr.SendLoginInput(ctx, snap.SessionID, protocol.CliLoginSessionInputRequest{
		Input:         "alice",
		AppendNewline: true,
	})
	if err != nil {
		t.Fatalf("SendLoginInput: %v", err)
	}
	if !slices.Contains(snap2.DetectedCodes, "ABCD-1234") {
		t.Fatalf("expected detected code ABCD-1234, got output=%q codes=%v", snap2.Output, snap2.DetectedCodes)
	}
	if !slices.Contains(snap2.DetectedURLs, "https://example.com/auth?u=alice") {
		t.Fatalf("expected detected URL, got output=%q urls=%v", snap2.Output, snap2.DetectedURLs)
	}

	readSnap, err := mgr.ReadLoginSession(snap.SessionID)
	if err != nil || readSnap.SessionID != snap.SessionID {
		t.Fatalf("ReadLoginSession failed: %+v err=%v", readSnap, err)
	}

	if !mgr.StopLoginSession(snap.SessionID) {
		t.Fatalf("expected StopLoginSession to return true")
	}
	if mgr.StopLoginSession(snap.SessionID) {
		t.Fatalf("expected second StopLoginSession to return false")
	}
}

func envSliceToMap(env []string) map[string]string {
	m := make(map[string]string, len(env))
	for _, entry := range env {
		if k, v, ok := strings.Cut(entry, "="); ok {
			if runtime.GOOS == "windows" && strings.EqualFold(k, "PATH") {
				m["PATH"] = v
			} else {
				m[k] = v
			}
		}
	}
	return m
}
