package climgr

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/google/uuid"

	"shiguang-server/internal/config"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

var ghIdentityRe = regexp.MustCompile(`(?i)logged in to ([^\s]+) account ([^\s(]+)`)

type Manager struct {
	toolsDir    string
	binDir      string
	homeDir     string
	accountsDir string
	npmDir      string
	uvDir       string

	loginMu       sync.Mutex
	loginSessions map[string]*loginSessionHandle
}

func New(dataDir string) *Manager {
	toolsDir := filepath.Join(dataDir, "tools")
	binDir := filepath.Join(toolsDir, "bin")
	homeDir := filepath.Join(toolsDir, "home")
	accountsDir := filepath.Join(toolsDir, "accounts")
	npmDir := filepath.Join(toolsDir, "npm")
	uvDir := filepath.Join(toolsDir, "uv")

	for _, dir := range []string{binDir, homeDir, accountsDir, npmDir, uvDir} {
		_ = os.MkdirAll(dir, 0o755)
	}

	return &Manager{
		toolsDir:      toolsDir,
		binDir:        binDir,
		homeDir:       homeDir,
		accountsDir:   accountsDir,
		npmDir:        npmDir,
		uvDir:         uvDir,
		loginSessions: make(map[string]*loginSessionHandle),
	}
}

func (m *Manager) ToolsBinDir() string {
	return m.binDir
}

func (m *Manager) ToolsHomeDir() string {
	return m.homeDir
}

// ResolveAccountHome returns the isolated HOME directory for a tool+account:
// - primary home or "default" / empty accountID always uses $SHIGUANG_DATA/tools/home;
// - other accounts use $SHIGUANG_DATA/tools/accounts/<tool_id>/<account_id>/home.
func (m *Manager) ResolveAccountHome(toolID, accountID string, isPrimaryHome bool) string {
	aid := strings.TrimSpace(accountID)
	if isPrimaryHome || aid == "" || aid == "default" {
		return m.homeDir
	}
	safeTool := sanitizeSlug(toolID)
	if safeTool == "" {
		safeTool = "tool"
	}
	safeAcc := sanitizeSlug(aid)
	if safeAcc == "" {
		safeAcc = "account"
	}
	dir := filepath.Join(m.accountsDir, safeTool, safeAcc, "home")
	_ = os.MkdirAll(dir, 0o700)
	if runtime.GOOS != "windows" {
		_ = os.Chmod(dir, 0o700)
	}
	return dir
}

func (m *Manager) BuildPathEnv() string {
	existing := os.Getenv("PATH")
	npmBin := filepath.Join(m.npmDir, "bin")
	uvBin := filepath.Join(m.uvDir, "bin")
	sep := string(os.PathListSeparator)
	return m.binDir + sep + npmBin + sep + uvBin + sep + existing
}

// BuildEnvForTool builds the process environment slice for executing commands
// on behalf of toolID/accountID, with isolated HOME, tool PATH, materialized
// primary secrets (for primary home only), and OSS credentials stripped.
func (m *Manager) BuildEnvForTool(st *store.Store, toolID, accountID string) []string {
	aid := strings.TrimSpace(accountID)
	isPrimary := aid == "" || aid == "default"
	resolvedID := aid

	if st != nil && strings.TrimSpace(toolID) != "" {
		var hint *string
		if aid != "" {
			hint = &aid
		}
		if acc, err := m.resolveAccount(st, toolID, hint); err == nil {
			resolvedID = acc.ID
			isPrimary = acc.IsPrimaryHome
		}
	}

	home := m.ResolveAccountHome(toolID, resolvedID, isPrimary)
	var extra map[string]string
	if isPrimary && st != nil {
		if envs, err := m.materializeSecretsEnv(st); err == nil {
			extra = envs
		}
	}
	return m.buildEnvForHome(home, extra, false)
}

func (m *Manager) buildEnvForHome(home string, extraEnv map[string]string, interactive bool) []string {
	overrides := make(map[string]string, len(extraEnv)+6)
	overrides["PATH"] = m.BuildPathEnv()
	overrides["SHIGUANG_TOOLS_HOME"] = home
	overrides["SHIGUANG_TOOLS_DIR"] = m.toolsDir
	if interactive || runtime.GOOS != "windows" {
		overrides["HOME"] = home
	}
	if interactive && runtime.GOOS != "windows" {
		overrides["TERM"] = "xterm-256color"
		overrides["BROWSER"] = "echo"
	}
	for k, v := range extraEnv {
		if strings.TrimSpace(k) != "" {
			overrides[k] = v
		}
	}
	return mergeEnv(os.Environ(), overrides, "SHIGUANG_OSS_ACCESS_KEY_ID", "SHIGUANG_OSS_ACCESS_KEY_SECRET")
}

func mergeEnv(base []string, overrides map[string]string, removeKeys ...string) []string {
	caseInsensitive := runtime.GOOS == "windows"
	normKey := func(k string) string {
		if caseInsensitive {
			return strings.ToUpper(k)
		}
		return k
	}

	removed := make(map[string]struct{}, len(removeKeys))
	for _, k := range removeKeys {
		removed[normKey(k)] = struct{}{}
	}

	overrideNorm := make(map[string]struct{}, len(overrides))
	for k := range overrides {
		overrideNorm[normKey(k)] = struct{}{}
	}

	out := make([]string, 0, len(base)+len(overrides))
	for _, entry := range base {
		k, _, ok := strings.Cut(entry, "=")
		if !ok {
			continue
		}
		nk := normKey(k)
		if _, isRemoved := removed[nk]; isRemoved {
			continue
		}
		if _, isOverridden := overrideNorm[nk]; isOverridden {
			continue
		}
		out = append(out, entry)
	}

	overrideKeys := make([]string, 0, len(overrides))
	for k := range overrides {
		if _, isRemoved := removed[normKey(k)]; isRemoved {
			continue
		}
		overrideKeys = append(overrideKeys, k)
	}
	sort.Strings(overrideKeys)
	for _, k := range overrideKeys {
		out = append(out, k+"="+overrides[k])
	}
	return out
}

// MaterializeSecrets writes server-stored static CLI config files into the
// primary tools home directory (without overwriting existing files).
func (m *Manager) MaterializeSecrets(st *store.Store) error {
	_, err := m.materializeSecretsEnv(st)
	return err
}

func (m *Manager) MaterializeSecretsEnv(st *store.Store) (map[string]string, error) {
	return m.materializeSecretsEnv(st)
}

func (m *Manager) BuildShellCommand(ctx context.Context, cmdStr string, extraEnv map[string]string) *exec.Cmd {
	return m.buildShellCommandForHome(ctx, cmdStr, extraEnv, m.homeDir)
}

func (m *Manager) RunShell(ctx context.Context, cmdStr string, extraEnv map[string]string) (bool, string, string) {
	return m.runShellForHome(ctx, cmdStr, extraEnv, m.homeDir, 120*time.Second)
}

func (m *Manager) materializeSecretsEnv(st *store.Store) (map[string]string, error) {
	mergedEnv := make(map[string]string)
	if st == nil {
		return mergedEnv, nil
	}
	specs := m.LoadSpecs(st)
	specMap := make(map[string]protocol.CliToolSpec, len(specs))
	for _, s := range specs {
		specMap[s.ID] = s
	}

	rows, err := st.ListNamespaceActive(protocol.SyncCliSecrets)
	if err != nil {
		return nil, err
	}
	for _, row := range rows {
		var secret protocol.CliToolSecrets
		if err := json.Unmarshal(row.Payload, &secret); err != nil {
			continue
		}
		for k, v := range secret.EnvValues {
			if strings.TrimSpace(k) != "" && v != "" {
				mergedEnv[k] = v
			}
		}
		if spec, ok := specMap[row.EntityID]; ok {
			for _, mapping := range spec.ConfigFiles {
				content, exists := secret.ConfigFiles[mapping.Key]
				if !exists {
					continue
				}
				dest, ok := m.resolveIsolatedPath(m.homeDir, mapping.LinuxPath)
				if !ok {
					continue
				}
				if _, err := os.Stat(dest); os.IsNotExist(err) {
					_ = os.MkdirAll(filepath.Dir(dest), 0o755)
					_ = os.WriteFile(dest, []byte(content), 0o600)
					config.SetOwnerOnlyPerm(dest)
				}
			}
		}
	}
	return mergedEnv, nil
}

func (m *Manager) resolveIsolatedPath(home, rawLinuxPath string) (string, bool) {
	trimmed := strings.TrimSpace(rawLinuxPath)
	if strings.Contains(trimmed, "..") {
		return "", false
	}
	if rel, ok := strings.CutPrefix(trimmed, "~/"); ok {
		return filepath.Join(home, filepath.FromSlash(rel)), true
	}
	if rel, ok := strings.CutPrefix(trimmed, "$HOME/"); ok {
		return filepath.Join(home, filepath.FromSlash(rel)), true
	}
	return "", false
}

func (m *Manager) LoadSpecs(st *store.Store) []protocol.CliToolSpec {
	builtins := make(map[string]protocol.CliToolSpec)
	merged := make(map[string]protocol.CliToolSpec)
	for _, r := range protocol.BuiltinCliRecipes() {
		builtins[r.ID] = r
		merged[r.ID] = r
	}

	if st != nil {
		if rows, err := st.ListNamespaceActive(protocol.SyncCliTools); err == nil {
			for _, row := range rows {
				var spec protocol.CliToolSpec
				if err := json.Unmarshal(row.Payload, &spec); err != nil {
					continue
				}
				if base, ok := builtins[spec.ID]; ok {
					if strings.TrimSpace(spec.LoginHint) == "" ||
						(spec.ID == "aliyun" && strings.Contains(spec.LoginHint, "aliyun sso login")) {
						spec.LoginHint = base.LoginHint
					}
					if len(spec.CredentialDirsWin) == 0 {
						spec.CredentialDirsWin = base.CredentialDirsWin
					}
					if len(spec.SkillKeywords) == 0 {
						spec.SkillKeywords = base.SkillKeywords
					}
					if strings.TrimSpace(spec.DefaultSkillName) == "" {
						spec.DefaultSkillName = base.DefaultSkillName
					}
					if spec.ID == "feishu" && spec.AuthCheckCmd == "lark-cli --version" {
						spec.AuthCheckCmd = base.AuthCheckCmd
					}
				}
				merged[spec.ID] = spec
			}
		}
	}

	keys := make([]string, 0, len(merged))
	for k := range merged {
		keys = append(keys, k)
	}
	sort.Strings(keys)

	out := make([]protocol.CliToolSpec, 0, len(keys))
	for _, k := range keys {
		out = append(out, merged[k])
	}
	return out
}

// ---- Multi-Account Management ----

func (m *Manager) ensureDefaultAccount(st *store.Store, toolID string) (protocol.CliAccountProfile, error) {
	tid := toolID
	list, err := st.ListCliAccounts(&tid)
	if err != nil {
		return protocol.CliAccountProfile{}, err
	}
	hasAnyDefault := false
	for _, a := range list {
		if a.ID == "default" {
			return a, nil
		}
		if a.IsDefault {
			hasAnyDefault = true
		}
	}
	acc := protocol.CliAccountProfile{
		ID:            "default",
		ToolID:        toolID,
		Label:         "默认账户",
		IsDefault:     !hasAnyDefault,
		IsPrimaryHome: true,
		AuthOK:        false,
		Identity:      "",
		Message:       "",
		CheckedAt:     "",
		UpdatedAt:     store.NowISO(),
	}
	if err := st.UpsertCliAccount(&acc); err != nil {
		return protocol.CliAccountProfile{}, err
	}
	return acc, nil
}

func (m *Manager) resolveAccount(st *store.Store, toolID string, accountHint *string) (protocol.CliAccountProfile, error) {
	defaultAcc, err := m.ensureDefaultAccount(st, toolID)
	if err != nil {
		return protocol.CliAccountProfile{}, err
	}
	tid := toolID
	list, err := st.ListCliAccounts(&tid)
	if err != nil {
		return protocol.CliAccountProfile{}, err
	}
	if accountHint != nil {
		hint := strings.TrimSpace(*accountHint)
		if hint != "" {
			for _, a := range list {
				if strings.EqualFold(a.ID, hint) {
					return a, nil
				}
			}
			lower := strings.ToLower(hint)
			for _, a := range list {
				if strings.ToLower(a.Label) == lower {
					return a, nil
				}
			}
			for _, a := range list {
				if strings.Contains(strings.ToLower(a.Label), lower) {
					return a, nil
				}
			}
			return protocol.CliAccountProfile{}, fmt.Errorf("未找到 %s 对应的云端账户「%s」", toolID, hint)
		}
	}
	for _, a := range list {
		if a.IsDefault {
			return a, nil
		}
	}
	return defaultAcc, nil
}

func (m *Manager) ListAccounts(st *store.Store, toolID *string) ([]protocol.CliAccountProfile, error) {
	if toolID != nil && strings.TrimSpace(*toolID) != "" {
		_, _ = m.ensureDefaultAccount(st, *toolID)
	}
	return st.ListCliAccounts(toolID)
}

func (m *Manager) UpsertAccount(st *store.Store, toolID string, req protocol.CliAccountUpsertRequest) (protocol.CliAccountProfile, error) {
	label := strings.TrimSpace(req.Label)
	if label == "" {
		return protocol.CliAccountProfile{}, errors.New("账户名称不能为空")
	}
	if _, err := m.ensureDefaultAccount(st, toolID); err != nil {
		return protocol.CliAccountProfile{}, err
	}
	tid := toolID
	existingList, err := st.ListCliAccounts(&tid)
	if err != nil {
		return protocol.CliAccountProfile{}, err
	}

	now := store.NowISO()
	if req.ID != nil {
		if reqID := strings.TrimSpace(*req.ID); reqID != "" {
			cleanID := "default"
			if reqID != "default" {
				cleanID = sanitizeSlug(reqID)
				if cleanID == "" {
					cleanID = "acc-" + shortUUID(6)
				}
			}
			for _, cur := range existingList {
				if cur.ID == cleanID {
					cur.Label = label
					if req.SetDefault {
						cur.IsDefault = true
					}
					cur.UpdatedAt = now
					if err := st.UpsertCliAccount(&cur); err != nil {
						return protocol.CliAccountProfile{}, err
					}
					return cur, nil
				}
			}
			acc := protocol.CliAccountProfile{
				ID:            cleanID,
				ToolID:        toolID,
				Label:         label,
				IsDefault:     req.SetDefault,
				IsPrimaryHome: cleanID == "default",
				AuthOK:        false,
				Identity:      "",
				Message:       "已创建，待云端登录",
				CheckedAt:     "",
				UpdatedAt:     now,
			}
			_ = m.ResolveAccountHome(toolID, acc.ID, acc.IsPrimaryHome)
			if err := st.UpsertCliAccount(&acc); err != nil {
				return protocol.CliAccountProfile{}, err
			}
			return acc, nil
		}
	}

	slug := sanitizeSlug(label)
	if slug == "" || slug == "default" || slug == "item" {
		slug = "acc-" + shortUUID(6)
	}
	for hasAccountID(existingList, slug) {
		slug = slug + "-" + shortUUID(4)
	}
	acc := protocol.CliAccountProfile{
		ID:            slug,
		ToolID:        toolID,
		Label:         label,
		IsDefault:     req.SetDefault,
		IsPrimaryHome: false,
		AuthOK:        false,
		Identity:      "",
		Message:       "已创建，待云端登录",
		CheckedAt:     "",
		UpdatedAt:     now,
	}
	_ = m.ResolveAccountHome(toolID, acc.ID, false)
	if err := st.UpsertCliAccount(&acc); err != nil {
		return protocol.CliAccountProfile{}, err
	}
	return acc, nil
}

func (m *Manager) SetDefaultAccount(st *store.Store, toolID, accountID string) (bool, error) {
	return st.SetDefaultCliAccount(toolID, accountID)
}

func (m *Manager) DeleteAccount(st *store.Store, toolID, accountID string) (bool, error) {
	if strings.TrimSpace(accountID) == "default" {
		return false, errors.New("默认主账户（default）不支持删除，可重命名或重新登录")
	}
	deleted, err := st.DeleteCliAccount(toolID, accountID)
	if err != nil {
		return false, err
	}
	if deleted {
		safeTool := sanitizeSlug(toolID)
		safeAcc := sanitizeSlug(accountID)
		if safeTool != "" && safeAcc != "" {
			dir := filepath.Join(m.accountsDir, safeTool, safeAcc)
			if isSubDir(m.accountsDir, dir) {
				if info, statErr := os.Stat(dir); statErr == nil && info.IsDir() {
					_ = os.RemoveAll(dir)
				}
			}
		}
	}
	return deleted, nil
}

// ---- Probing, Installing, Executing ----

func (m *Manager) ProbeAccount(ctx context.Context, st *store.Store, spec protocol.CliToolSpec, accountID string) (protocol.CliAccountProfile, error) {
	acc, err := m.resolveAccount(st, spec.ID, &accountID)
	if err != nil {
		return protocol.CliAccountProfile{}, err
	}
	home := m.ResolveAccountHome(spec.ID, acc.ID, acc.IsPrimaryHome)
	var envs map[string]string
	if acc.IsPrimaryHome {
		envs, _ = m.materializeSecretsEnv(st)
	} else {
		envs = make(map[string]string)
	}

	verify := spec.VerifyCmd
	if strings.TrimSpace(verify) == "" {
		verify = fmt.Sprintf("%s --version", spec.Binary)
	}

	hasSecretEnv := false
	if acc.IsPrimaryHome {
		for _, k := range spec.EnvKeys {
			if _, ok := envs[k]; ok {
				hasSecretEnv = true
				break
			}
		}
	}
	hasConfigFile := false
	for _, mapping := range spec.ConfigFiles {
		if p, ok := m.resolveIsolatedPath(home, mapping.LinuxPath); ok {
			if _, statErr := os.Stat(p); statErr == nil {
				hasConfigFile = true
				break
			}
		}
	}

	var authOK bool
	var identity string
	var message string

	if spec.AuthMode == protocol.CliAuthNone {
		authOK = true
		identity = "免登录工具"
		message = "已就绪（免登录）"
	} else if strings.TrimSpace(spec.AuthCheckCmd) != "" && spec.AuthCheckCmd != verify {
		aok, aout, aerr := m.runShellForHome(ctx, spec.AuthCheckCmd, envs, home, 20*time.Second)
		ok := evaluateAuthOutput(spec.ID, aok, aout, aerr, hasSecretEnv, hasConfigFile)
		ident := ""
		if ok {
			ident = extractAccountIdentity(spec.ID, aout, aerr)
		}
		if ok && spec.ID == "aliyun" && ident == "" {
			sok, sout, _ := m.runShellForHome(ctx, "aliyun sts GetCallerIdentity", envs, home, 6*time.Second)
			if sok {
				var v map[string]any
				if json.Unmarshal([]byte(strings.TrimSpace(sout)), &v) == nil {
					if arn, ok := v["Arn"].(string); ok && arn != "" {
						ident = arn
					} else if uid, ok := v["AccountId"].(string); ok && uid != "" {
						ident = "AccountId:" + uid
					}
				}
			}
		}
		var msg string
		if ok {
			if ident == "" {
				msg = "已登录"
			} else {
				msg = "已登录 · " + ident
			}
		} else {
			hint := "尚未登录"
			if t := strings.TrimSpace(aerr); t != "" {
				hint = t
			} else if t := strings.TrimSpace(aout); t != "" {
				hint = t
			}
			firstLine := ""
			if idx := strings.IndexByte(hint, '\n'); idx >= 0 {
				firstLine = strings.TrimRight(hint[:idx], "\r")
			} else {
				firstLine = hint
			}
			msg = fmt.Sprintf("未登录（%s）", takeRunes(firstLine, 80))
		}
		authOK, identity, message = ok, ident, msg
	} else {
		ok := hasSecretEnv || hasConfigFile
		authOK = ok
		if ok {
			identity = "凭据已配置"
			message = "已登录"
		} else {
			identity = ""
			message = "尚未登录"
		}
	}

	now := store.NowISO()
	acc.AuthOK = authOK
	acc.Identity = identity
	acc.Message = message
	acc.CheckedAt = now
	acc.UpdatedAt = now
	if err := st.UpsertCliAccount(&acc); err != nil {
		return protocol.CliAccountProfile{}, err
	}
	return acc, nil
}

func (m *Manager) ProbeTool(ctx context.Context, st *store.Store, spec protocol.CliToolSpec) protocol.CliRuntimeStatus {
	envs, _ := m.materializeSecretsEnv(st)
	verify := spec.VerifyCmd
	if strings.TrimSpace(verify) == "" {
		verify = fmt.Sprintf("%s --version", spec.Binary)
	}
	ok, stdout, stderr := m.runShellForHome(ctx, verify, envs, m.homeDir, 20*time.Second)

	version := ""
	for _, line := range append(strings.Split(stdout, "\n"), strings.Split(stderr, "\n")...) {
		t := strings.TrimSpace(line)
		if t != "" && !strings.HasPrefix(t, "(node:") && !strings.HasPrefix(t, "(Use `node") {
			version = takeRunes(t, 120)
			break
		}
	}

	authOK := false
	message := "已安装"
	if !ok {
		message = fmt.Sprintf("未安装或不可执行: %s", takeRunes(strings.TrimSpace(stderr), 120))
	} else {
		_, _ = m.ensureDefaultAccount(st, spec.ID)
		tid := spec.ID
		accounts, _ := st.ListCliAccounts(&tid)
		var loggedLabels []string
		for _, acc := range accounts {
			if probed, err := m.ProbeAccount(ctx, st, spec, acc.ID); err == nil && probed.AuthOK {
				loggedLabels = append(loggedLabels, probed.Label)
			}
		}
		if len(loggedLabels) > 0 {
			authOK = true
			message = fmt.Sprintf("已登录 %d 个账户（%s）", len(loggedLabels), strings.Join(loggedLabels, "、"))
		} else {
			authOK = false
			message = "已安装，待云端登录"
		}
	}

	status := protocol.CliRuntimeStatus{
		ToolID:    spec.ID,
		HostKind:  "server",
		Installed: ok,
		Version:   version,
		AuthOK:    authOK,
		Message:   message,
		CheckedAt: store.NowISO(),
	}
	_ = st.SaveCliStatus(&status)
	return status
}

// ListAllAccountsHydrated discovers existing default accounts for installed tools
// that have not yet been initialized, and returns all accounts grouped by tool_id.
func (m *Manager) ListAllAccountsHydrated(ctx context.Context, st *store.Store) map[string][]protocol.CliAccountProfile {
	specs := m.LoadSpecs(st)
	statuses, _ := st.ListCliStatus()
	for _, spec := range specs {
		var isInstalled *bool
		for i := range statuses {
			if statuses[i].ToolID == spec.ID && statuses[i].HostKind == "server" {
				v := statuses[i].Installed
				isInstalled = &v
				break
			}
		}
		tid := spec.ID
		existing, _ := st.ListCliAccounts(&tid)
		if len(existing) == 0 && (isInstalled == nil || *isInstalled) {
			_ = m.ProbeTool(ctx, st, spec)
		}
	}
	all, _ := st.ListCliAccounts(nil)
	grouped := make(map[string][]protocol.CliAccountProfile)
	for _, acc := range all {
		grouped[acc.ToolID] = append(grouped[acc.ToolID], acc)
	}
	return grouped
}

func (m *Manager) InstallTool(ctx context.Context, st *store.Store, toolID string) (protocol.CliInstallResult, error) {
	specs := m.LoadSpecs(st)
	var found *protocol.CliToolSpec
	for i := range specs {
		if specs[i].ID == toolID {
			found = &specs[i]
			break
		}
	}
	if found == nil {
		return protocol.CliInstallResult{}, fmt.Errorf("未找到 CLI 配方: %s", toolID)
	}
	envs, _ := m.materializeSecretsEnv(st)
	script, err := m.buildInstallCommand(*found)
	if err != nil {
		return protocol.CliInstallResult{}, err
	}
	ok, stdout, stderr := m.runShellForHome(ctx, script, envs, m.homeDir, 180*time.Second)
	status := m.ProbeTool(ctx, st, *found)
	return protocol.CliInstallResult{
		ToolID:  found.ID,
		Success: ok && status.Installed,
		Stdout:  takeRunes(stdout, 4000),
		Stderr:  takeRunes(stderr, 4000),
		Status:  status,
	}, nil
}

func (m *Manager) ExecTool(ctx context.Context, st *store.Store, toolID string, req protocol.CliExecRequest) (protocol.CliExecResponse, error) {
	cmdStr := strings.TrimSpace(req.Command)
	if cmdStr == "" {
		return protocol.CliExecResponse{}, errors.New("command 不能为空")
	}
	acc, err := m.resolveAccount(st, toolID, req.Account)
	if err != nil {
		return protocol.CliExecResponse{}, err
	}
	home := m.ResolveAccountHome(toolID, acc.ID, acc.IsPrimaryHome)
	var envs map[string]string
	if acc.IsPrimaryHome {
		envs, _ = m.materializeSecretsEnv(st)
	}
	if envs == nil {
		envs = make(map[string]string)
	}
	for k, v := range req.Env {
		if strings.TrimSpace(k) != "" {
			envs[k] = v
		}
	}

	timeoutSecs := uint64(60)
	if req.TimeoutSecs != nil {
		timeoutSecs = *req.TimeoutSecs
		if timeoutSecs < 5 {
			timeoutSecs = 5
		}
		if timeoutSecs > 180 {
			timeoutSecs = 180
		}
	}

	runCtx, cancel := context.WithTimeout(ctx, time.Duration(timeoutSecs)*time.Second)
	defer cancel()

	command := m.buildShellCommandForHome(runCtx, cmdStr, envs, home)
	var stdoutBuf, stderrBuf bytes.Buffer
	command.Stdout = &stdoutBuf
	command.Stderr = &stderrBuf

	runErr := command.Run()
	if runErr == nil {
		code := 0
		return protocol.CliExecResponse{
			ToolID:    toolID,
			AccountID: acc.ID,
			Success:   true,
			ExitCode:  &code,
			Stdout:    takeRunes(stdoutBuf.String(), 16000),
			Stderr:    takeRunes(stderrBuf.String(), 8000),
		}, nil
	}
	if errors.Is(runCtx.Err(), context.DeadlineExceeded) {
		return protocol.CliExecResponse{
			ToolID:    toolID,
			AccountID: acc.ID,
			Success:   false,
			ExitCode:  nil,
			Stdout:    "",
			Stderr:    fmt.Sprintf("命令执行超时 (%ds)", timeoutSecs),
		}, nil
	}
	var exitErr *exec.ExitError
	if errors.As(runErr, &exitErr) {
		code := exitErr.ExitCode()
		return protocol.CliExecResponse{
			ToolID:    toolID,
			AccountID: acc.ID,
			Success:   false,
			ExitCode:  &code,
			Stdout:    takeRunes(stdoutBuf.String(), 16000),
			Stderr:    takeRunes(stderrBuf.String(), 8000),
		}, nil
	}
	return protocol.CliExecResponse{
		ToolID:    toolID,
		AccountID: acc.ID,
		Success:   false,
		ExitCode:  nil,
		Stdout:    "",
		Stderr:    fmt.Sprintf("命令启动失败: %v", runErr),
	}, nil
}

func (m *Manager) buildInstallCommand(spec protocol.CliToolSpec) (string, error) {
	return m.buildInstallCommandForOS(spec, runtime.GOOS)
}

func (m *Manager) buildInstallCommandForOS(spec protocol.CliToolSpec, targetOS string) (string, error) {
	if targetOS == "windows" {
		if strings.TrimSpace(spec.CustomWinCmd) != "" {
			return spec.CustomWinCmd, nil
		}
		if spec.InstallStrategy == protocol.CliInstallNpm {
			return fmt.Sprintf(`npm install -g --prefix "%s" %s`, m.npmDir, spec.PackageName), nil
		}
		return "", errors.New("Windows 测试模式下请配置 custom_win_cmd 或使用 Linux 服务端安装")
	}

	bin := m.binDir
	npm := m.npmDir
	uv := m.uvDir

	switch spec.InstallStrategy {
	case protocol.CliInstallBuiltinRecipe:
		switch spec.Recipe {
		case "aliyun-cli":
			return fmt.Sprintf(`set -e
ARCH=$(uname -m)
case "$ARCH" in x86_64|amd64) A=amd64 ;; aarch64|arm64) A=arm64 ;; *) echo "Unsupported arch: $ARCH" >&2; exit 1 ;; esac
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
curl -fsSL "https://aliyuncli.alicdn.com/aliyun-cli-linux-latest-$A.tgz" -o "$TMP/aliyun.tgz"
tar -xzf "$TMP/aliyun.tgz" -C "$TMP"
install -m 755 "$TMP/aliyun" "%s/aliyun"
"%s/aliyun" version`, bin, bin), nil
		case "volcengine-cli":
			return fmt.Sprintf(`set -e
if command -v npm >/dev/null 2>&1; then
  npm install -g --prefix "%s" "@volcengine/cli"
  exit 0
fi
ARCH=$(uname -m)
case "$ARCH" in x86_64|amd64) A=amd64 ;; aarch64|arm64) A=arm64 ;; *) echo "Unsupported arch: $ARCH" >&2; exit 1 ;; esac
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
URL=$(curl -fsSL https://api.github.com/repos/volcengine/volcengine-cli/releases/latest | grep -oE "https://[^\"]+linux[_-]$A[^\"]*\.(tar\.gz|tgz)" | head -n 1)
test -n "$URL" || (echo "未找到匹配的火山 CLI 安装包" >&2; exit 1)
curl -fsSL "$URL" -o "$TMP/ve.tgz"
tar -xzf "$TMP/ve.tgz" -C "$TMP"
BIN=$(find "$TMP" -type f -name "ve" | head -n 1)
install -m 755 "$BIN" "%s/ve"
"%s/ve" version`, npm, bin, bin), nil
		default:
			if strings.TrimSpace(spec.CustomLinuxCmd) != "" {
				return spec.CustomLinuxCmd, nil
			}
			return "", fmt.Errorf("未知内置配方: %s", spec.Recipe)
		}

	case protocol.CliInstallGithubRelease:
		if strings.TrimSpace(spec.GithubRepo) == "" {
			return "", errors.New("github_repo 不能为空")
		}
		return fmt.Sprintf(`set -e
ARCH=$(uname -m)
case "$ARCH" in x86_64|amd64) A="amd64|x86_64" ;; aarch64|arm64) A="arm64|aarch64" ;; *) echo "Unsupported arch: $ARCH" >&2; exit 1 ;; esac
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
URL=$(curl -fsSL "https://api.github.com/repos/%s/releases/latest" | grep -oE "https://[^\"]+linux[^\"]*($A)[^\"]*\.(tar\.gz|tgz)" | head -n 1)
test -n "$URL" || (echo "未找到匹配的 GitHub Release 资源" >&2; exit 1)
curl -fsSL "$URL" -o "$TMP/pkg.tgz"
tar -xzf "$TMP/pkg.tgz" -C "$TMP"
BIN=$(find "$TMP" -type f -name "%s" | head -n 1)
test -n "$BIN" || (echo "压缩包内未找到可执行文件 %s" >&2; exit 1)
install -m 755 "$BIN" "%s/%s"`, spec.GithubRepo, spec.Binary, spec.Binary, bin, spec.Binary), nil

	case protocol.CliInstallNpm:
		if strings.TrimSpace(spec.PackageName) == "" {
			return "", errors.New("npm package_name 不能为空")
		}
		return fmt.Sprintf(`set -e
command -v npm >/dev/null 2>&1 || (echo "服务端未安装 Node.js/npm，请先安装 nodejs" >&2; exit 1)
npm install -g --prefix "%s" "%s"`, npm, spec.PackageName), nil

	case protocol.CliInstallUvTool:
		if strings.TrimSpace(spec.PackageName) == "" {
			return "", errors.New("Python package_name 不能为空")
		}
		return fmt.Sprintf(`set -e
if command -v uv >/dev/null 2>&1; then
  UV_TOOL_DIR="%s/tools" UV_TOOL_BIN_DIR="%s/bin" uv tool install --force "%s"
elif command -v pipx >/dev/null 2>&1; then
  PIPX_HOME="%s/pipx" PIPX_BIN_DIR="%s/bin" pipx install --force "%s"
else
  python3 -m venv "%s/venv-%s"
  "%s/venv-%s/bin/pip" install --upgrade "%s"
  ln -sf "%s/venv-%s/bin/%s" "%s/%s"
fi`, uv, uv, spec.PackageName, uv, uv, spec.PackageName, uv, spec.ID, uv, spec.ID, spec.PackageName, uv, spec.ID, spec.Binary, bin, spec.Binary), nil

	case protocol.CliInstallCustomScript:
		if strings.TrimSpace(spec.CustomLinuxCmd) == "" {
			return "", errors.New("custom_linux_cmd 不能为空")
		}
		return spec.CustomLinuxCmd, nil

	default:
		return "", fmt.Errorf("未知安装策略: %s", spec.InstallStrategy)
	}
}

func (m *Manager) buildShellCommandForHome(ctx context.Context, cmdStr string, extraEnv map[string]string, home string) *exec.Cmd {
	var cmd *exec.Cmd
	if runtime.GOOS == "windows" {
		cmd = exec.CommandContext(ctx, "powershell", "-NoProfile", "-Command", cmdStr)
	} else {
		cmd = exec.CommandContext(ctx, "bash", "-lc", cmdStr)
	}
	cmd.Env = m.buildEnvForHome(home, extraEnv, false)
	return cmd
}

func (m *Manager) runShellForHome(ctx context.Context, cmdStr string, extraEnv map[string]string, home string, timeout time.Duration) (bool, string, string) {
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	cmd := m.buildShellCommandForHome(runCtx, cmdStr, extraEnv, home)
	var stdoutBuf, stderrBuf bytes.Buffer
	cmd.Stdout = &stdoutBuf
	cmd.Stderr = &stderrBuf

	err := cmd.Run()
	if err == nil {
		return true, stdoutBuf.String(), stderrBuf.String()
	}
	if errors.Is(runCtx.Err(), context.DeadlineExceeded) {
		return false, "", fmt.Sprintf("命令执行超时 (%ds)", int(timeout.Seconds()))
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return false, stdoutBuf.String(), stderrBuf.String()
	}
	return false, "", fmt.Sprintf("命令启动失败: %v", err)
}

// ---- Auth Evaluation & Identity Extraction ----

func evaluateAuthOutput(toolID string, ok bool, stdout, stderr string, hasSecretEnv, hasConfigFile bool) bool {
	combined := stdout + "\n" + stderr
	lower := strings.ToLower(combined)

	switch toolID {
	case "aliyun":
		if !ok {
			return false
		}
		if hasSecretEnv {
			return true
		}
		for _, line := range strings.Split(stdout, "\n") {
			t := strings.TrimSpace(line)
			if t != "" &&
				!strings.HasPrefix(t, "Profile") &&
				!strings.HasPrefix(t, "---") &&
				!strings.Contains(strings.ToLower(t), "invalid") &&
				(strings.Contains(t, "*") ||
					strings.Contains(t, "AK") ||
					strings.Contains(t, "SSO") ||
					strings.Contains(t, "OAuth")) {
				return true
			}
		}
		return false

	case "feishu":
		if !ok {
			return false
		}
		var v map[string]any
		if json.Unmarshal([]byte(strings.TrimSpace(stdout)), &v) == nil && v != nil {
			hasIdentity := false
			if idMap, ok := v["identities"].(map[string]any); ok && len(idMap) > 0 {
				hasIdentity = true
			}
			authenticated, _ := v["authenticated"].(bool)
			loggedIn, _ := v["loggedIn"].(bool)
			appID, _ := v["appId"].(string)
			appIDSnake, _ := v["app_id"].(string)
			hasApp := appID != "" || appIDSnake != ""
			return authenticated || loggedIn || hasIdentity || hasApp
		}
		return !strings.Contains(lower, "not logged in") &&
			!strings.Contains(lower, "not authenticated") &&
			!strings.Contains(lower, "未登录") &&
			(hasSecretEnv || hasConfigFile || strings.TrimSpace(stdout) != "")

	case "bl":
		if !ok {
			return false
		}
		if hasSecretEnv {
			return true
		}
		neg := strings.Contains(lower, "not logged in") ||
			strings.Contains(lower, "not authenticated") ||
			strings.Contains(lower, "unauthenticated") ||
			strings.Contains(lower, "no credentials") ||
			strings.Contains(lower, "未登录") ||
			strings.Contains(lower, "未配置")
		if neg {
			return false
		}
		return strings.Contains(lower, "authenticated") ||
			strings.Contains(lower, "logged in") ||
			strings.Contains(lower, "api key") ||
			strings.Contains(lower, "oauth") ||
			strings.Contains(lower, "ak/sk") ||
			strings.Contains(lower, "已登录") ||
			strings.Contains(lower, "已认证") ||
			hasConfigFile

	case "gh":
		return ok && (strings.Contains(lower, "logged in to") || hasSecretEnv)

	case "ve", "tccli":
		if !ok {
			return false
		}
		if hasSecretEnv {
			return true
		}
		neg := strings.Contains(lower, "not configured") ||
			strings.Contains(lower, "empty") ||
			strings.Contains(lower, "none") ||
			strings.Contains(lower, "未配置")
		return !neg && strings.TrimSpace(stdout) != ""

	default:
		if !ok {
			return false
		}
		neg := strings.Contains(lower, "not logged in") ||
			strings.Contains(lower, "not authenticated") ||
			strings.Contains(lower, "unauthorized") ||
			strings.Contains(lower, "未登录")
		return !neg && (hasSecretEnv || hasConfigFile || strings.TrimSpace(stdout) != "")
	}
}

func extractAccountIdentity(toolID, stdout, stderr string) string {
	cleanOut := stripAnsi(stdout)
	cleanErr := stripAnsi(stderr)

	switch toolID {
	case "feishu":
		var v map[string]any
		if json.Unmarshal([]byte(strings.TrimSpace(cleanOut)), &v) == nil && v != nil {
			var parts []string
			if name := firstNonEmptyJSONString(v, []string{"identities", "user", "name"}, []string{"user", "name"}); name != "" {
				parts = append(parts, "用户:"+name)
			} else if oid := firstNonEmptyJSONString(v, []string{"identities", "user", "openId"}, []string{"identities", "user", "open_id"}); oid != "" {
				parts = append(parts, "OpenID:"+takeRunes(oid, 14)+"…")
			}
			if app := firstNonEmptyJSONString(v,
				[]string{"appId"},
				[]string{"app_id"},
				[]string{"identities", "bot", "appId"},
				[]string{"profile", "appId"},
			); app != "" {
				parts = append(parts, "App:"+app)
			}
			if tenant := firstNonEmptyJSONString(v, []string{"tenantName"}, []string{"identities", "user", "tenantName"}); tenant != "" {
				parts = append(parts, tenant)
			}
			if len(parts) > 0 {
				return strings.Join(parts, " · ")
			}
		}
		return firstUsefulLine(cleanOut)

	case "aliyun":
		for _, line := range strings.Split(cleanOut, "\n") {
			t := strings.TrimSpace(line)
			if t == "" ||
				strings.HasPrefix(t, "Profile") ||
				strings.HasPrefix(t, "---") ||
				strings.Contains(strings.ToLower(t), "invalid") {
				continue
			}
			rawCols := strings.Split(t, "|")
			var cols []string
			for _, c := range rawCols {
				if ct := strings.TrimSpace(c); ct != "" {
					cols = append(cols, ct)
				}
			}
			if len(cols) >= 2 {
				if len(cols) > 3 {
					cols = cols[:3]
				}
				return strings.Join(cols, " · ")
			}
		}
		return firstUsefulLine(cleanOut)

	case "gh":
		combined := cleanOut + "\n" + cleanErr
		if m := ghIdentityRe.FindStringSubmatch(combined); len(m) == 3 {
			return fmt.Sprintf("%s · @%s", m[1], m[2])
		}
		return firstUsefulLine(combined)

	case "bl":
		var lines []string
		for _, line := range strings.Split(cleanOut, "\n") {
			t := strings.TrimSpace(line)
			if t == "" || strings.HasPrefix(t, "(node:") || strings.HasPrefix(t, "(Use `node") {
				continue
			}
			lines = append(lines, t)
			if len(lines) >= 2 {
				break
			}
		}
		return takeRunes(strings.Join(lines, " · "), 100)

	default:
		return firstUsefulLine(cleanOut)
	}
}

func firstNonEmptyJSONString(root map[string]any, paths ...[]string) string {
	for _, path := range paths {
		var cur any = root
		ok := true
		for _, seg := range path {
			m, isMap := cur.(map[string]any)
			if !isMap {
				ok = false
				break
			}
			cur, ok = m[seg]
			if !ok {
				break
			}
		}
		if ok {
			if s, isStr := cur.(string); isStr && strings.TrimSpace(s) != "" {
				return s
			}
		}
	}
	return ""
}

func firstUsefulLine(text string) string {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if t != "" && !strings.HasPrefix(t, "(node:") && !strings.HasPrefix(t, "(Use `node") {
			return takeRunes(t, 100)
		}
	}
	return ""
}

// ---- Small Utilities ----

func sanitizeSlug(raw string) string {
	trimmedInput := strings.TrimSpace(raw)
	var b strings.Builder
	b.Grow(len(trimmedInput))
	for _, r := range trimmedInput {
		switch {
		case r >= 'A' && r <= 'Z':
			b.WriteByte(byte(r - 'A' + 'a'))
		case (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '-' || r == '_':
			b.WriteByte(byte(r))
		default:
			b.WriteByte('-')
		}
	}
	trimmed := strings.Trim(b.String(), "-_")
	if trimmed == "" {
		return ""
	}
	if len(trimmed) > 40 {
		return trimmed[:40]
	}
	return trimmed
}

func shortUUID(n int) string {
	s := strings.ReplaceAll(uuid.NewString(), "-", "")
	if n >= len(s) {
		return s
	}
	return s[:n]
}

func hasAccountID(list []protocol.CliAccountProfile, id string) bool {
	for _, a := range list {
		if a.ID == id {
			return true
		}
	}
	return false
}

func isSubDir(parent, target string) bool {
	rel, err := filepath.Rel(parent, target)
	if err != nil {
		return false
	}
	return rel != "." && rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator))
}

func takeRunes(s string, maxChars int) string {
	if maxChars <= 0 || s == "" {
		return ""
	}
	if utf8.RuneCountInString(s) <= maxChars {
		return s
	}
	count := 0
	for i := range s {
		if count == maxChars {
			return s[:i]
		}
		count++
	}
	return s
}
