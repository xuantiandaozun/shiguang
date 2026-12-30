package agent

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"shiguang-server/internal/chatqueue"
	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
	"shiguang-server/internal/workspaces"
)

type chatToolCtx struct {
	sessionID  string
	detachBase uint64
}

var htmlTagRe = regexp.MustCompile(`(?is)<(script|style)[^>]*>.*?</(script|style)>|<[^>]+>`)

func (r *Runtime) buildSystemPrompt(isDelegation bool, snapshot *protocol.SessionContextSnapshot) string {
	var prompt strings.Builder
	prompt.WriteString(
		"你是「拾光（ShiGuang）」服务端常驻 AI 助手，运行在用户自部署的个人服务器上。\n" +
			"你能直接使用用户同步到服务端的模型配置、Skills、服务器清单与外部 CLI 工具（如 aliyun / lark-cli / ve / gh 等）。\n" +
			"工作原则：\n" +
			"1. 回复简洁、结构化、先给结论再给细节；查清核心结论后立即给出结论收尾，不要为了凑步数无休止深挖；\n" +
			"2. 调用外部 CLI 或执行脚本时直接通过 `server_shell` 执行，服务端已自动注入同步后的 PATH 与加密凭据环境变量；\n" +
			"3. 沉淀可复用经验时可用 `create_skill`，它会自动同步回用户的本地拾光；\n" +
			"4. 耗时较长的远程服务器命令（`ssh_exec`）或服务端命令/脚本（`server_shell`）超过 8 秒会自动转为后台异步任务并在结束后自动发【后台通知】唤醒你，如返回 `background: true`，请简短告知用户并直接结束本轮回复，不要循环轮询阻塞聊天；\n" +
			"5. 查询、查看日志或停止任何后台任务（远程命令、服务端脚本、后台排查）必须直接调用 `list_background_tasks` / `get_background_task` / `stop_background_task`，严禁用 `server_shell` 去搜进程；当用户说「停了 / 取消 / 算了 / 不用查了」时，立刻调用 `stop_background_task(all=true)` 停止所有运行中后台任务并简短确认已停止，严禁继续执行任何排查。\n",
	)
	if isDelegation {
		prompt.WriteString(
			"\n当前处于【委托执行模式】：你正在执行来自用户桌面拾光的委托任务，并已继承原会话上下文。\n" +
				"如遇高风险操作（删除线上数据/付费变更）或缺少仅存在于用户本机的信息，请调用 `ask_peer` 或 `report_checkpoint` 暂停并向用户/桌面拾光询问，不要猜测。\n",
		)
	}

	if rows, err := r.store.ListNamespaceActive(protocol.SyncSkills); err == nil {
		var enabled []string
		for _, row := range rows {
			var m protocol.SkillSyncManifest
			if json.Unmarshal(row.Payload, &m) == nil && m.Enabled && !m.InternalOnly {
				enabled = append(enabled, m.Name)
			}
		}
		if len(enabled) > 0 {
			fmt.Fprintf(&prompt, "\n已同步的可用 Skills（需要时用 `load_skill` 读取正文）：%s\n", strings.Join(enabled, "、"))
		}
	}

	if statuses, err := r.store.ListCliStatus(); err == nil {
		allAccounts, _ := r.store.ListCliAccounts(nil)
		var serverClis []string
		for _, s := range statuses {
			if s.HostKind != "server" || !s.Installed {
				continue
			}
			var accs []string
			for _, a := range allAccounts {
				if a.ToolID != s.ToolID || !a.AuthOK {
					continue
				}
				home := r.cli.ResolveAccountHome(a.ToolID, a.ID, a.IsPrimaryHome)
				defTag := ""
				if a.IsDefault {
					defTag = "默认,"
				}
				ident := ""
				if a.Identity != "" {
					ident = "|" + a.Identity
				}
				accs = append(accs, fmt.Sprintf("%s[%sid=%s%s,HOME=%s]", a.Label, defTag, a.ID, ident, home))
			}
			if len(accs) == 0 {
				authStr := "未鉴权"
				if s.AuthOK {
					authStr = "已鉴权"
				}
				serverClis = append(serverClis, fmt.Sprintf("%s(%s)", s.ToolID, authStr))
			} else {
				serverClis = append(serverClis, fmt.Sprintf("%s(已登录账户: %s)", s.ToolID, strings.Join(accs, "; ")))
			}
		}
		if len(serverClis) > 0 {
			fmt.Fprintf(&prompt, "服务端已就绪的外部 CLI：%s\n", strings.Join(serverClis, "、"))
		}
	}

	if srvSummary := r.ssh.PromptSummary(); srvSummary != "" {
		prompt.WriteString(srvSummary)
	}
	if dbSummary := r.db.PromptSummary(); dbSummary != "" {
		prompt.WriteString(dbSummary)
	}

	srvs, _ := r.ssh.ListServers()
	dbs, _ := r.db.ListDatabases()
	wsList := workspaces.BuildOverviews(r.store, srvs, dbs)
	if len(wsList) > 0 {
		prompt.WriteString(
			"\n已关联的项目工作区（用户提到项目名或别名排查问题时，优先按对应关联的服务器与数据库进行只读排查；若需重启服务或修改数据库数据，先给出原因与精确命令/SQL，待用户确认后再执行）：\n",
		)
		limit := len(wsList)
		if limit > 20 {
			limit = 20
		}
		for _, ws := range wsList[:limit] {
			aliasStr := ""
			if len(ws.Aliases) > 0 {
				aliasStr = fmt.Sprintf("（别名：%s）", strings.Join(ws.Aliases, "、"))
			}
			fmt.Fprintf(&prompt, "- %s%s", ws.Name, aliasStr)
			if ws.Summary != "" {
				fmt.Fprintf(&prompt, "：%s", ws.Summary)
			}
			prompt.WriteByte('\n')
			for _, s := range ws.Servers {
				parts := []string{fmt.Sprintf("%s (server_id=%s)", s.ServerName, s.ServerID)}
				if s.Role != "" {
					parts = append(parts, "角色="+s.Role)
				}
				if s.ServiceName != "" {
					parts = append(parts, "服务="+s.ServiceName)
				}
				if s.LogPath != "" {
					parts = append(parts, "日志="+s.LogPath)
				}
				if s.RestartCmd != "" {
					parts = append(parts, "重启="+s.RestartCmd)
				}
				fmt.Fprintf(&prompt, "    · 服务器：%s\n", strings.Join(parts, "，"))
			}
			for _, d := range ws.Databases {
				parts := []string{fmt.Sprintf("%s (database_id=%s, %s, %s)", d.DatabaseName, d.DatabaseID, d.DBType, d.Env)}
				if d.Role != "" {
					parts = append(parts, "角色="+d.Role)
				}
				if d.ReadOnly {
					parts = append(parts, "只读")
				}
				if d.Note != "" {
					parts = append(parts, d.Note)
				}
				fmt.Fprintf(&prompt, "    · 数据库：%s\n", strings.Join(parts, "，"))
			}
		}
	}

	if snapshot != nil && len(snapshot.ActiveSkills) > 0 {
		fmt.Fprintf(&prompt, "原会话推荐关注的 Skills：%s\n", strings.Join(snapshot.ActiveSkills, "、"))
	}
	return prompt.String()
}

func (r *Runtime) runShellInterruptible(ctx context.Context, cmdStr, sessionID string, detachBase uint64) string {
	if cmdStr == "" {
		return "错误：command 不能为空"
	}
	envs, _ := r.cli.MaterializeSecretsEnv(r.store)
	procCtx, procCancel := context.WithCancel(context.Background())
	cmd := r.cli.BuildShellCommand(procCtx, cmdStr, envs)
	stdoutPipe, err := cmd.StdoutPipe()
	if err != nil {
		procCancel()
		return fmt.Sprintf("命令启动失败: %v", err)
	}
	stderrPipe, err := cmd.StderrPipe()
	if err != nil {
		procCancel()
		return fmt.Sprintf("命令启动失败: %v", err)
	}
	if err := cmd.Start(); err != nil {
		procCancel()
		return fmt.Sprintf("命令启动失败: %v", err)
	}

	var bufMu sync.Mutex
	var outBuf, errBuf strings.Builder
	var bgID string

	readPipe := func(pipe io.ReadCloser, dst *strings.Builder, maxLen int) {
		buf := make([]byte, 4096)
		for {
			n, rerr := pipe.Read(buf)
			if n > 0 {
				chunk := string(buf[:n])
				bufMu.Lock()
				if dst.Len() < maxLen {
					dst.WriteString(chunk)
				}
				tid := bgID
				bufMu.Unlock()
				if tid != "" {
					r.ChatQueue.UpdateBgShellOutput(tid, chunk)
				}
			}
			if rerr != nil {
				break
			}
		}
	}
	go readPipe(stdoutPipe, &outBuf, 64*1024)
	go readPipe(stderrPipe, &errBuf, 32*1024)

	waitCh := make(chan error, 1)
	go func() { waitCh <- cmd.Wait() }()

	intCtx, intCancel := context.WithCancel(ctx)
	intCh := make(chan struct{}, 1)
	go func() {
		if _, ok := r.ChatQueue.WaitInterrupted(intCtx, sessionID, detachBase); ok {
			select {
			case intCh <- struct{}{}:
			default:
			}
		}
	}()

	timer := time.NewTimer(chatqueue.ShellFastWaitMs * time.Millisecond)
	defer timer.Stop()

	var fastDone bool
	var waitErr error
	select {
	case waitErr = <-waitCh:
		fastDone = true
	case <-timer.C:
	case <-intCh:
	}
	intCancel()

	if fastDone {
		procCancel()
		time.Sleep(40 * time.Millisecond)
		bufMu.Lock()
		stdout := outBuf.String()
		stderr := errBuf.String()
		bufMu.Unlock()
		ok := waitErr == nil
		var out strings.Builder
		fmt.Fprintf(&out, "exit_ok: %v\n", ok)
		if strings.TrimSpace(stdout) != "" {
			out.WriteString("stdout:\n")
			out.WriteString(truncateRunes(stdout, 6000))
			out.WriteByte('\n')
		}
		if strings.TrimSpace(stderr) != "" {
			out.WriteString("stderr:\n")
			out.WriteString(truncateRunes(stderr, 2000))
		}
		return out.String()
	}

	firstLine := cmdStr
	if idx := strings.IndexByte(firstLine, '\n'); idx >= 0 {
		firstLine = firstLine[:idx]
	}
	shortCmd := truncateRunes(firstLine, 60)
	taskID, bgCtx, _ := r.ChatQueue.RegisterBgShell(sessionID, shortCmd, r.ssh)
	bufMu.Lock()
	bgID = taskID
	partial := outBuf.String()
	if errBuf.Len() > 0 {
		if partial != "" {
			partial += "\n"
		}
		partial += errBuf.String()
	}
	bufMu.Unlock()
	if partial != "" {
		r.ChatQueue.UpdateBgShellOutput(taskID, partial)
	}

	go func() {
		defer procCancel()
		timeout := time.NewTimer(600 * time.Second)
		defer timeout.Stop()
		var bgErr error
		timedOut := false
		select {
		case <-bgCtx.Done():
			procCancel()
			if cmd.Process != nil {
				_ = cmd.Process.Kill()
			}
			r.ChatQueue.FinishBgInvestigation(taskID, "cancelled", "已手动停止", "", r.ssh)
			return
		case bgErr = <-waitCh:
		case <-timeout.C:
			timedOut = true
			procCancel()
			if cmd.Process != nil {
				_ = cmd.Process.Kill()
			}
		}
		time.Sleep(50 * time.Millisecond)
		bufMu.Lock()
		stdout := outBuf.String()
		stderr := errBuf.String()
		bufMu.Unlock()
		combined := stdout
		if strings.TrimSpace(stderr) != "" {
			combined += "\n[stderr]\n" + stderr
		}
		tail := tailRunes(combined, 3000)
		if timedOut {
			r.ChatQueue.FinishBgInvestigation(taskID, "timeout", "执行超时 (600s)", tail, r.ssh)
			r.PostBgEvent(sessionID, fmt.Sprintf("服务端后台命令/脚本超时（task_id=%s，600s）\n已有输出：\n```\n%s\n```", taskID, strings.TrimSpace(tail)))
			return
		}
		ok := bgErr == nil
		statusStr := "succeeded"
		statusCN := "执行成功"
		var exitCode any = 0
		if !ok {
			statusStr = "failed"
			statusCN = "执行失败"
			if cmd.ProcessState != nil {
				exitCode = cmd.ProcessState.ExitCode()
			} else {
				exitCode = bgErr.Error()
			}
		}
		r.ChatQueue.FinishBgInvestigation(taskID, statusStr, fmt.Sprintf("结束 (exit=%v)", exitCode), tail, r.ssh)
		r.PostBgEvent(sessionID, fmt.Sprintf(
			"服务端后台命令/脚本%s（task_id=%s，命令：`%s`，exit=%v）\n输出尾部：\n```\n%s\n```",
			statusCN, taskID, shortCmd, exitCode, strings.TrimSpace(tail),
		))
	}()

	b, _ := json.MarshalIndent(map[string]any{
		"task_id":    taskID,
		"status":     "running",
		"background": true,
		"notify":     true,
		"output":     truncateRunes(partial, 2000),
		"note":       "服务端命令/脚本耗时较长，已自动转入后台异步执行，完成后系统会自动发【后台通知】唤醒你汇报结果。现在请简短告知用户并结束本轮回复，不要循环等待。",
	}, "", "  ")
	return string(b)
}

func (r *Runtime) executeServerToolCtx(ctx context.Context, name string, args map[string]any, chatCtx *chatToolCtx) string {
	switch name {
	case "list_background_tasks":
		sid := ""
		if chatCtx != nil {
			sid = chatCtx.sessionID
		}
		b, _ := json.MarshalIndent(r.ChatQueue.ListBgTasks(r.ssh, sid), "", "  ")
		return string(b)

	case "get_background_task":
		tid := strings.TrimSpace(strArg(args, "task_id"))
		if tid == "" {
			return "错误：task_id 不能为空"
		}
		detail := r.ChatQueue.GetBgTaskDetail(tid, r.ssh)
		if detail == nil {
			return fmt.Sprintf("未找到后台任务（task_id=%s）", tid)
		}
		b, _ := json.MarshalIndent(detail, "", "  ")
		return string(b)

	case "stop_background_task":
		stopAll, _ := args["all"].(bool)
		tid := strings.TrimSpace(strArg(args, "task_id"))
		if stopAll || tid == "" {
			sid := ""
			if chatCtx != nil {
				sid = chatCtx.sessionID
			}
			stopped := r.ChatQueue.CancelAllBgTasks(r.ssh, sid)
			note := "已全部停止"
			if len(stopped) == 0 {
				note = "当前已无运行中的后台任务"
			}
			b, _ := json.MarshalIndent(map[string]any{
				"ok": true, "stopped_count": len(stopped), "stopped": stopped, "note": note,
			}, "", "  ")
			return string(b)
		}
		cancelled := r.ChatQueue.CancelBgTask(tid, r.ssh)
		note := "该任务已结束或不存在"
		if cancelled {
			note = "已停止该后台任务"
		}
		b, _ := json.MarshalIndent(map[string]any{
			"ok": cancelled, "task_id": tid, "cancelled": cancelled, "note": note,
		}, "", "  ")
		return string(b)

	case "server_shell":
		cmdStr := strings.TrimSpace(strArg(args, "command"))
		if cmdStr == "" {
			return "错误：command 不能为空"
		}
		envs, _ := r.cli.MaterializeSecretsEnv(r.store)
		ok, stdout, stderr := r.cli.RunShell(ctx, cmdStr, envs)
		var out strings.Builder
		fmt.Fprintf(&out, "exit_ok: %v\n", ok)
		if strings.TrimSpace(stdout) != "" {
			out.WriteString("stdout:\n")
			out.WriteString(truncateRunes(stdout, 6000))
			out.WriteByte('\n')
		}
		if strings.TrimSpace(stderr) != "" {
			out.WriteString("stderr:\n")
			out.WriteString(truncateRunes(stderr, 2000))
		}
		return out.String()

	case "web_fetch":
		u := strings.TrimSpace(strArg(args, "url"))
		if !strings.HasPrefix(u, "http://") && !strings.HasPrefix(u, "https://") {
			return "错误：url 必须以 http:// 或 https:// 开头"
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, u, nil)
		if err != nil {
			return fmt.Sprintf("抓取失败: %v", err)
		}
		resp, err := r.httpClient.Do(req)
		if err != nil {
			return fmt.Sprintf("抓取失败: %v", err)
		}
		defer resp.Body.Close()
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 512*1024))
		return fmt.Sprintf("HTTP %s\n%s", resp.Status, truncateRunes(stripHTMLTags(string(body)), 8000))

	case "load_skill":
		skillName := strings.TrimSpace(strArg(args, "name"))
		if skillName == "" || strings.Contains(skillName, "..") || strings.Contains(skillName, "/") {
			return "错误：无效的技能名称"
		}
		_ = r.store.MaterializeSkills()
		p := filepath.Join(r.store.DataDir(), "skills", skillName, "SKILL.md")
		b, err := os.ReadFile(p)
		if err != nil {
			return fmt.Sprintf("未找到已同步的技能 `%s`", skillName)
		}
		return fmt.Sprintf("<skill_content name=\"%s\">\n%s\n</skill_content>", skillName, string(b))

	case "create_skill":
		skillName := strings.TrimSpace(strArg(args, "name"))
		content := strArg(args, "content")
		if skillName == "" || strings.Contains(skillName, "..") || strings.Contains(skillName, "/") {
			return "错误：技能名称不合法"
		}
		data := []byte(content)
		hash := crypto.SHA256Hex(data)
		if err := r.store.PutBlob(hash, data); err != nil {
			return fmt.Sprintf("写入技能文件失败: %v", err)
		}
		now := store.NowISO()
		manifest := protocol.SkillSyncManifest{
			Name:       skillName,
			Enabled:    true,
			SyncedFrom: "server",
			Files: []protocol.SkillFileEntry{
				{RelPath: "SKILL.md", SHA256: hash, Size: uint64(len(data))},
			},
			UpdatedAt: now,
		}
		raw, _ := json.Marshal(manifest)
		resp, dirty, err := r.store.PushMutations(&protocol.SyncPushRequest{
			DeviceID:       "server",
			ForceOverwrite: true,
			Mutations: []protocol.SyncMutation{
				{
					Namespace: protocol.SyncSkills,
					EntityID:  skillName,
					Op:        protocol.SyncOpUpsert,
					Payload:   json.RawMessage(raw),
					UpdatedAt: now,
				},
			},
		})
		if err != nil {
			return fmt.Sprintf("同步新技能失败: %v", err)
		}
		_ = r.store.MaterializeSkills()
		if len(dirty) > 0 {
			r.PublishEvent(protocol.NewWsSyncDirty(resp.LatestRev, dirty, "server"))
		}
		return fmt.Sprintf("已创建技能 `%s` 并自动加入同步队列（rev=%d）", skillName, resp.LatestRev)

	case "list_cli_tools":
		specs := r.cli.LoadSpecs(r.store)
		statuses, _ := r.store.ListCliStatus()
		rows := make([]map[string]any, 0, len(specs))
		for _, s := range specs {
			var installed, authOK bool
			var ver string
			for _, st := range statuses {
				if st.ToolID == s.ID && st.HostKind == "server" {
					installed, authOK, ver = st.Installed, st.AuthOK, st.Version
					break
				}
			}
			rows = append(rows, map[string]any{
				"id": s.ID, "name": s.Name, "binary": s.Binary,
				"installed": installed, "auth_ok": authOK, "version": ver,
			})
		}
		b, _ := json.MarshalIndent(rows, "", "  ")
		return string(b)

	case "install_cli_tool":
		toolID := strings.TrimSpace(strArg(args, "tool_id"))
		res, err := r.cli.InstallTool(ctx, r.store, toolID)
		if err != nil {
			return fmt.Sprintf("安装 CLI 失败: %v", err)
		}
		r.PublishEvent(protocol.NewWsCliStatusUpdated(res.Status))
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "list_synced_servers":
		list, err := r.ssh.ListServers()
		if err != nil {
			return fmt.Sprintf("读取服务器列表失败: %v", err)
		}
		b, _ := json.MarshalIndent(list, "", "  ")
		return string(b)

	case "ssh_exec":
		serverID := strings.TrimSpace(strArg(args, "server_id"))
		command := strings.TrimSpace(strArg(args, "command"))
		if serverID == "" || command == "" {
			return "错误：server_id 和 command 不能为空"
		}
		var workdir *string
		if w := strings.TrimSpace(strArg(args, "workdir")); w != "" {
			workdir = &w
		}
		timeoutSecs := uint64(120)
		if f, ok := args["timeout_secs"].(float64); ok && f > 0 {
			timeoutSecs = uint64(f)
			if timeoutSecs < 5 {
				timeoutSecs = 5
			}
			if timeoutSecs > 3600 {
				timeoutSecs = 3600
			}
		}
		waitMs := uint64(25000)
		if chatCtx != nil {
			waitMs = chatqueue.SSHFastWaitMs
		}
		req := protocol.SshExecRequest{
			Command:     command,
			Workdir:     workdir,
			TimeoutSecs: timeoutSecs,
			WaitMs:      waitMs,
		}
		var res protocol.RemoteExecTaskOutputResponse
		var movedToBg bool
		var err error
		if chatCtx != nil {
			intCtx, intCancel := context.WithCancel(ctx)
			intCh := make(chan struct{}, 1)
			go func() {
				if _, ok := r.ChatQueue.WaitInterrupted(intCtx, chatCtx.sessionID, chatCtx.detachBase); ok {
					select {
					case intCh <- struct{}{}:
					default:
					}
				}
			}()
			res, movedToBg, err = r.ssh.ExecCommandInterruptible(ctx, serverID, req, chatCtx.sessionID, intCh)
			intCancel()
		} else {
			res, err = r.ssh.ExecCommand(ctx, serverID, req, "")
		}
		if err != nil {
			return fmt.Sprintf("SSH 执行失败: %v", err)
		}
		payload := map[string]any{
			"task_id":     res.Task.ID,
			"status":      res.Task.Status,
			"exit_code":   res.Task.ExitCode,
			"error":       res.Task.Error,
			"output":      truncateRunes(res.Output, 8000),
			"next_offset": res.NextOffset,
			"has_more":    res.HasMore,
		}
		if movedToBg {
			payload["background"] = true
			payload["notify"] = true
			payload["note"] = "远程命令耗时较长或收到新消息，已自动转入后台异步执行，完成后系统会自动发【后台通知】唤醒你并汇报结果。现在请简短告知用户并结束本轮回复，不要循环 ssh_task_output 阻塞聊天。"
		}
		b, _ := json.MarshalIndent(payload, "", "  ")
		return string(b)

	case "ssh_task_output":
		tid := strings.TrimSpace(strArg(args, "task_id"))
		if tid == "" {
			return "错误：task_id 不能为空"
		}
		var offset *uint64
		if f, ok := args["offset"].(float64); ok && f >= 0 {
			v := uint64(f)
			offset = &v
		}
		res, err := r.ssh.GetTaskOutput(tid, offset, 16*1024)
		if err != nil {
			return fmt.Sprintf("读取任务输出失败: %v", err)
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "sftp_list":
		serverID := strings.TrimSpace(strArg(args, "server_id"))
		p := strArg(args, "path")
		if p == "" {
			p = "."
		}
		if serverID == "" {
			return "错误：server_id 不能为空"
		}
		res, err := r.ssh.SftpList(ctx, serverID, p)
		if err != nil {
			return fmt.Sprintf("SFTP 列出目录失败: %v", err)
		}
		if len(res.Entries) > 200 {
			res.Entries = res.Entries[:200]
			res.Truncated = true
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "sftp_read_text":
		serverID := strings.TrimSpace(strArg(args, "server_id"))
		p := strings.TrimSpace(strArg(args, "path"))
		if serverID == "" || p == "" {
			return "错误：server_id 和 path 不能为空"
		}
		maxBytes := uint64(32 * 1024)
		if f, ok := args["max_bytes"].(float64); ok && f > 0 {
			maxBytes = uint64(f)
		}
		fromTail, _ := args["from_tail"].(bool)
		res, err := r.ssh.SftpReadText(ctx, serverID, p, maxBytes, fromTail)
		if err != nil {
			return fmt.Sprintf("SFTP 读取文件失败: %v", err)
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "db_list":
		list, err := r.db.ListDatabases()
		if err != nil {
			return fmt.Sprintf("读取数据库列表失败: %v", err)
		}
		b, _ := json.MarshalIndent(list, "", "  ")
		return string(b)

	case "workspace_list":
		srvs, _ := r.ssh.ListServers()
		dbs, _ := r.db.ListDatabases()
		b, _ := json.MarshalIndent(workspaces.BuildOverviews(r.store, srvs, dbs), "", "  ")
		return string(b)

	case "db_tables":
		dbID := strings.TrimSpace(strArg(args, "database_id"))
		if dbID == "" {
			return "错误：database_id 不能为空"
		}
		var database *string
		if d := strings.TrimSpace(strArg(args, "database")); d != "" {
			database = &d
		}
		res, err := r.db.ListTables(ctx, dbID, database)
		if err != nil {
			return fmt.Sprintf("查询表列表失败: %v", err)
		}
		if len(res.Tables) > 200 {
			res.Tables = res.Tables[:200]
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "db_schema":
		dbID := strings.TrimSpace(strArg(args, "database_id"))
		table := strings.TrimSpace(strArg(args, "table"))
		if dbID == "" || table == "" {
			return "错误：database_id 和 table 不能为空"
		}
		var schema *string
		if s := strings.TrimSpace(strArg(args, "schema")); s != "" {
			schema = &s
		}
		res, err := r.db.GetTableSchema(ctx, dbID, table, schema)
		if err != nil {
			return fmt.Sprintf("查询表结构失败: %v", err)
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "db_query":
		dbID := strings.TrimSpace(strArg(args, "database_id"))
		sqlStr := strings.TrimSpace(strArg(args, "sql"))
		if dbID == "" || sqlStr == "" {
			return "错误：database_id 和 sql 不能为空"
		}
		var database *string
		if d := strings.TrimSpace(strArg(args, "database")); d != "" {
			database = &d
		}
		maxRows := 100
		if f, ok := args["max_rows"].(float64); ok && f > 0 {
			maxRows = int(f)
			if maxRows > 500 {
				maxRows = 500
			}
		}
		timeoutSecs := uint64(15)
		if f, ok := args["timeout_secs"].(float64); ok && f > 0 {
			timeoutSecs = uint64(f)
			if timeoutSecs > 60 {
				timeoutSecs = 60
			}
		}
		res, err := r.db.ExecuteSQL(ctx, dbID, protocol.DbQueryRequest{
			SQL: sqlStr, Database: database, MaxRows: maxRows, TimeoutSecs: timeoutSecs,
		})
		if err != nil {
			return fmt.Sprintf("SQL 只读查询失败: %v", err)
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	case "db_execute":
		dbID := strings.TrimSpace(strArg(args, "database_id"))
		sqlStr := strings.TrimSpace(strArg(args, "sql"))
		approved, _ := args["user_approved"].(bool)
		if dbID == "" || sqlStr == "" {
			return "错误：database_id 和 sql 不能为空"
		}
		if !approved {
			return "拒绝执行：写操作 SQL 必须先向用户展示精确 SQL 与影响范围，待用户明确同意后才能传入 user_approved=true 执行"
		}
		var database *string
		if d := strings.TrimSpace(strArg(args, "database")); d != "" {
			database = &d
		}
		res, err := r.db.ExecuteSQL(ctx, dbID, protocol.DbQueryRequest{
			SQL: sqlStr, Database: database, MaxRows: 100, TimeoutSecs: 30, AllowWrite: true,
		})
		if err != nil {
			return fmt.Sprintf("SQL 写操作失败: %v", err)
		}
		b, _ := json.MarshalIndent(res, "", "  ")
		return string(b)

	default:
		return "未知服务端工具: " + name
	}
}

func renderContextSnapshot(snap *protocol.SessionContextSnapshot, goal string) string {
	var out strings.Builder
	fmt.Fprintf(&out, "【来自设备 %s · 会话 #%d（%s）的上下文继承】\n", snap.OriginDeviceID, snap.OriginSessionID, snap.SessionTitle)
	if snap.CompactedSummary != nil && strings.TrimSpace(*snap.CompactedSummary) != "" {
		out.WriteString("\n## 历史压缩摘要\n")
		out.WriteString(strings.TrimSpace(*snap.CompactedSummary))
		out.WriteByte('\n')
	}
	if snap.WorkspaceHint != nil {
		fmt.Fprintf(&out, "\n## 关联项目说明（%s）\n%s\n", snap.WorkspaceHint.Name, snap.WorkspaceHint.Summary)
	}
	if len(snap.RecentMessages) > 0 {
		out.WriteString("\n## 近期对话记录\n")
		for _, m := range snap.RecentMessages {
			fmt.Fprintf(&out, "- [%s] %s\n", m.Role, m.Content)
			if m.ToolSummary != nil && strings.TrimSpace(*m.ToolSummary) != "" {
				fmt.Fprintf(&out, "  (工具过程摘要: %s)\n", strings.TrimSpace(*m.ToolSummary))
			}
		}
	}
	if len(snap.Attachments) > 0 {
		out.WriteString("\n## 附带文本资料\n")
		for _, a := range snap.Attachments {
			if a.TextContent != nil {
				fmt.Fprintf(&out, "### %s\n%s\n", a.Name, truncateRunes(*a.TextContent, 4000))
			}
		}
	}
	out.WriteString("\n## 本次委托目标\n")
	out.WriteString(goal)
	return out.String()
}

func stripHTMLTags(raw string) string {
	cleaned := htmlTagRe.ReplaceAllString(raw, " ")
	return strings.Join(strings.Fields(cleaned), " ")
}

func buildRoundLimitFallback(executedTools []string) string {
	start := len(executedTools) - 6
	if start < 0 {
		start = 0
	}
	recent := executedTools[start:]
	toolsNote := ""
	if len(recent) > 0 {
		toolsNote = fmt.Sprintf("最近执行的工具：%s。\n", strings.Join(recent, " → "))
	}
	return fmt.Sprintf(
		"本次任务已执行满 %d 轮工具调用，暂未自动收尾。\n%s若涉及文件写入或外部变更，请先核实当前状态；如需我接着往下执行，请直接回复「继续」（或引用本条消息回复）。",
		DirectChatMaxToolRounds, toolsNote,
	)
}

func pruneOldToolResults(modelMsgs []map[string]any) {
	const keepTail = 6
	const maxOldToolChars = 1600
	if len(modelMsgs) <= keepTail {
		return
	}
	cutoff := len(modelMsgs) - keepTail
	for i := 0; i < cutoff; i++ {
		if modelMsgs[i]["role"] != "tool" {
			continue
		}
		content, ok := modelMsgs[i]["content"].(string)
		if !ok {
			continue
		}
		count := utf8.RuneCountInString(content)
		if count <= maxOldToolChars {
			continue
		}
		head := truncateRunes(content, 1000)
		tail := tailRunes(content, 400)
		modelMsgs[i]["content"] = fmt.Sprintf("%s\n...[较早工具输出已裁剪，原长 %d 字符]...\n%s", head, count, tail)
	}
}

func tailRunes(s string, maxChars int) string {
	runes := []rune(s)
	if len(runes) <= maxChars {
		return s
	}
	return string(runes[len(runes)-maxChars:])
}

func strArg(args map[string]any, key string) string {
	s, _ := args[key].(string)
	return s
}

func fnTool(name, desc string, props map[string]any, required []string) map[string]any {
	params := map[string]any{
		"type":       "object",
		"properties": props,
	}
	if len(required) > 0 {
		params["required"] = required
	}
	return map[string]any{
		"type": "function",
		"function": map[string]any{
			"name":        name,
			"description": desc,
			"parameters":  params,
		},
	}
}

func serverToolDefinitions(isDelegation, includeFeishuRecall bool, policy *protocol.ServerExecutionPolicy) []any {
	var tools []any
	if policy.AllowShell {
		tools = append(tools, fnTool("server_shell",
			"在服务端执行 Shell 命令（已自动注入同步的 CLI PATH 与凭据环境变量，如 aliyun/lark-cli/ve/gh）",
			map[string]any{"command": map[string]any{"type": "string", "description": "要执行的命令"}},
			[]string{"command"},
		))
	}
	if policy.AllowWeb {
		tools = append(tools, fnTool("web_fetch", "抓取指定网页或接口的文本内容",
			map[string]any{"url": map[string]any{"type": "string"}}, []string{"url"}))
	}
	if policy.AllowSkills {
		tools = append(tools,
			fnTool("load_skill", "读取已同步的外部 Skill 正文",
				map[string]any{"name": map[string]any{"type": "string"}}, []string{"name"}),
			fnTool("create_skill", "创建或更新外部 Skill（会自动同步回所有桌面端拾光）",
				map[string]any{
					"name":    map[string]any{"type": "string"},
					"content": map[string]any{"type": "string", "description": "完整 SKILL.md 内容"},
				}, []string{"name", "content"}),
		)
	}
	if policy.AllowCliTools {
		tools = append(tools,
			fnTool("list_cli_tools", "查看服务端外部 CLI 工具清单与安装/鉴权状态", map[string]any{}, nil),
			fnTool("install_cli_tool", "在服务端隔离目录安装指定外部 CLI 工具（如 aliyun / feishu / ve / gh）",
				map[string]any{"tool_id": map[string]any{"type": "string"}}, []string{"tool_id"}),
		)
	}
	tools = append(tools, fnTool("list_synced_servers", "查看已同步的服务器清单（脱敏，不含密码）", map[string]any{}, nil))
	if policy.AllowShell {
		tools = append(tools,
			fnTool("ssh_exec", "通过服务端 SSH 在指定目标服务器上执行命令（默认等待最多 25 秒返回输出；耗时任务会返回 task_id 供 ssh_task_output 继续读取）",
				map[string]any{
					"server_id":    map[string]any{"type": "string", "description": "目标服务器 ID"},
					"command":      map[string]any{"type": "string", "description": "要在远程服务器执行的 POSIX Shell 命令"},
					"workdir":      map[string]any{"type": "string", "description": "可选工作目录"},
					"timeout_secs": map[string]any{"type": "integer", "description": "超时秒数，默认 120"},
				}, []string{"server_id", "command"}),
			fnTool("ssh_task_output", "读取尚未结束的远程 SSH 命令任务的最新状态和增量输出",
				map[string]any{
					"task_id": map[string]any{"type": "string", "description": "ssh_exec 返回的任务 ID"},
					"offset":  map[string]any{"type": "integer", "description": "可选读取字节偏移，省略则读取尾部"},
				}, []string{"task_id"}),
			fnTool("sftp_list", "通过 SFTP 列出目标服务器指定目录的文件和子目录",
				map[string]any{
					"server_id": map[string]any{"type": "string", "description": "目标服务器 ID"},
					"path":      map[string]any{"type": "string", "description": "远程目录路径，默认当前用户主目录"},
				}, []string{"server_id"}),
			fnTool("sftp_read_text", "通过 SFTP 读取目标服务器上的文本配置文件或日志（大日志建议传 from_tail=true 读取尾部）",
				map[string]any{
					"server_id": map[string]any{"type": "string", "description": "目标服务器 ID"},
					"path":      map[string]any{"type": "string", "description": "远程文件绝对路径"},
					"max_bytes": map[string]any{"type": "integer", "description": "最大读取字节数，默认 32768"},
					"from_tail": map[string]any{"type": "boolean", "description": "是否从文件末尾读取（适合查日志尾部）"},
				}, []string{"server_id", "path"}),
		)
	}
	tools = append(tools,
		fnTool("workspace_list", "查看已同步的项目工作区清单及其关联的服务器、数据库、日志路径、重启命令与项目规则", map[string]any{}, nil),
		fnTool("db_list", "查看已同步的数据库连接清单（脱敏，不含密码；支持 MySQL / PostgreSQL 及 SSH 隧道）", map[string]any{}, nil),
		fnTool("db_tables", "列出指定数据库的表、视图与估算行数",
			map[string]any{
				"database_id": map[string]any{"type": "string", "description": "数据库连接 ID"},
				"database":    map[string]any{"type": "string", "description": "可选，覆盖默认数据库名"},
			}, []string{"database_id"}),
		fnTool("db_schema", "查询指定表的字段定义、主键、默认值、注释与索引信息",
			map[string]any{
				"database_id": map[string]any{"type": "string", "description": "数据库连接 ID"},
				"table":       map[string]any{"type": "string", "description": "表名"},
				"schema":      map[string]any{"type": "string", "description": "可选 schema / 数据库名"},
			}, []string{"database_id", "table"}),
		fnTool("db_query", "对指定数据库执行只读 SQL 查询（仅限 SELECT/SHOW/DESCRIBE/EXPLAIN，自动限行与超时保护）",
			map[string]any{
				"database_id": map[string]any{"type": "string", "description": "数据库连接 ID"},
				"sql":         map[string]any{"type": "string", "description": "只读 SQL 语句"},
				"database":    map[string]any{"type": "string", "description": "可选覆盖默认数据库名"},
				"max_rows":    map[string]any{"type": "integer", "description": "最大返回行数，默认 100，上限 500"},
			}, []string{"database_id", "sql"}),
		fnTool("db_execute", "对指定数据库执行带 WHERE 条件的写操作 SQL（INSERT/UPDATE/DELETE）。严禁未经用户明确同意擅自调用；必须先展示精确 SQL 并获得用户批准后再传 user_approved=true",
			map[string]any{
				"database_id":   map[string]any{"type": "string", "description": "数据库连接 ID"},
				"sql":           map[string]any{"type": "string", "description": "要执行的写操作 SQL（UPDATE/DELETE 必须含 WHERE）"},
				"database":      map[string]any{"type": "string", "description": "可选覆盖默认数据库名"},
				"user_approved": map[string]any{"type": "boolean", "description": "用户是否已明确审批同意此 SQL"},
			}, []string{"database_id", "sql", "user_approved"}),
		fnTool("list_background_tasks", "查看当前所有运行中及最近的后台任务（包括远程 SSH 命令、服务端脚本、手动转后台的排查任务）及其 task_id、状态与进度", map[string]any{}, nil),
		fnTool("get_background_task", "查看指定后台任务的详细进度、已执行步骤与日志尾部输出",
			map[string]any{"task_id": map[string]any{"type": "string", "description": "后台任务 ID（如 rt_... / sh_... / bgi_...）"}}, []string{"task_id"}),
		fnTool("stop_background_task", "立即停止指定的后台任务，或传 all=true 一键停止当前所有运行中的后台任务（用户说「停了/取消/不用查了」时必须直接调用本工具）",
			map[string]any{
				"task_id": map[string]any{"type": "string", "description": "要停止的后台任务 ID；若传 all=true 可省略"},
				"all":     map[string]any{"type": "boolean", "description": "设为 true 时立刻停止所有运行中的后台任务"},
			}, nil),
	)
	if includeFeishuRecall {
		tools = append(tools, fnTool("recall_feishu_history",
			"按需检索当前用户的飞书历史对话记录。可查今日更早话题详情（传 segment_seq）、查昨天或指定日期的话题列表/详情（传 date，格式 YYYY-MM-DD）、或跨天按关键词搜索（传 keyword）。仅在用户提及更早内容或要求续接时调用。",
			map[string]any{
				"date":        map[string]any{"type": "string", "description": "可选，日期 YYYY-MM-DD，默认今天"},
				"segment_seq": map[string]any{"type": "integer", "description": "可选，指定日期内的话题序号（如 1、2）"},
				"keyword":     map[string]any{"type": "string", "description": "可选，按关键词模糊搜索飞书历史消息"},
				"limit":       map[string]any{"type": "integer", "description": "可选，返回条数上限（默认 12，最大 30）"},
			}, nil))
	}
	if isDelegation {
		tools = append(tools,
			fnTool("ask_peer", "向本地拾光或用户提问/请求补充本机信息并暂停等待回复",
				map[string]any{"question": map[string]any{"type": "string"}}, []string{"question"}),
			fnTool("report_checkpoint", "高风险操作前或到达关键节点时提交检查点并暂停等待确认",
				map[string]any{
					"summary":   map[string]any{"type": "string"},
					"next_step": map[string]any{"type": "string"},
				}, []string{"summary"}),
		)
	}
	return tools
}
