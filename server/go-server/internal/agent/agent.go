package agent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net/http"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"shiguang-server/internal/chatqueue"
	"shiguang-server/internal/climgr"
	"shiguang-server/internal/dbmgr"
	"shiguang-server/internal/feishu"
	"shiguang-server/internal/llm"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/scheduler"
	"shiguang-server/internal/sshmgr"
	"shiguang-server/internal/store"
)

const DirectChatMaxToolRounds = 64

type directTurnExit int

const (
	turnDone directTurnExit = iota
	turnDetached
	turnCancelled
)

type Runtime struct {
	store      *store.Store
	cli        *climgr.Manager
	ssh        *sshmgr.Manager
	db         *dbmgr.Manager
	ChatQueue  *chatqueue.Queue
	httpClient *http.Client
	llmClient  *http.Client
	wsBus      *protocol.EventBus
	slots      chan struct{}

	cancelMu sync.Mutex
	cancels  map[string]context.CancelFunc
}

var (
	_ feishu.AgentBridge = (*Runtime)(nil)
	_ scheduler.JobRunner = (*Runtime)(nil)
)

func New(
	st *store.Store,
	cli *climgr.Manager,
	ssh *sshmgr.Manager,
	db *dbmgr.Manager,
	wsBus *protocol.EventBus,
	maxConcurrentTasks int,
) *Runtime {
	if maxConcurrentTasks < 1 {
		maxConcurrentTasks = 2
	}
	httpClient := &http.Client{Timeout: 60 * time.Second}
	// Streaming LLM client uses ResponseHeaderTimeout rather than whole-request timeout.
	llmTransport := http.DefaultTransport.(*http.Transport).Clone()
	llmTransport.ResponseHeaderTimeout = 180 * time.Second
	llmClient := &http.Client{Transport: llmTransport}

	return &Runtime{
		store:      st,
		cli:        cli,
		ssh:        ssh,
		db:         db,
		ChatQueue:  chatqueue.New(wsBus),
		httpClient: httpClient,
		llmClient:  llmClient,
		wsBus:      wsBus,
		slots:      make(chan struct{}, maxConcurrentTasks),
		cancels:    make(map[string]context.CancelFunc),
	}
}

// ---- Interface adapters for scheduler.JobRunner & feishu.AgentBridge ----

func (r *Runtime) Store() *store.Store               { return r.store }
func (r *Runtime) EventBus() *protocol.EventBus      { return r.wsBus }
func (r *Runtime) HTTPClient() *http.Client          { return r.httpClient }
func (r *Runtime) PublishEvent(ev protocol.WsServerEvent) {
	if r.wsBus != nil {
		r.wsBus.Publish(ev)
	}
}
func (r *Runtime) MaterializeCliEnv() (map[string]string, error) {
	return r.cli.MaterializeSecretsEnv(r.store)
}
func (r *Runtime) BuildCliPathEnv() string { return r.cli.BuildPathEnv() }
func (r *Runtime) RunCliShell(ctx context.Context, cmd string, extraEnv map[string]string) (bool, string, string) {
	return r.cli.RunShell(ctx, cmd, extraEnv)
}
func (r *Runtime) ToolsBinDir() string  { return r.cli.ToolsBinDir() }
func (r *Runtime) ToolsHomeDir() string { return r.cli.ToolsHomeDir() }

func (r *Runtime) ActiveTaskCount() int {
	r.cancelMu.Lock()
	defer r.cancelMu.Unlock()
	return len(r.cancels)
}

func (r *Runtime) CancelTask(taskID string) bool {
	r.cancelMu.Lock()
	cancel, ok := r.cancels[taskID]
	delete(r.cancels, taskID)
	r.cancelMu.Unlock()
	if !ok {
		return false
	}
	cancel()
	msg := "任务已被用户取消"
	_ = r.store.SaveTaskState(taskID, "cancelled", nil, &msg, nil, nil)
	return true
}

// ---- Delegated Server Tasks ----

func (r *Runtime) SpawnDelegatedTask(taskID string) {
	ctx, cancel := context.WithCancel(context.Background())
	r.cancelMu.Lock()
	r.cancels[taskID] = cancel
	r.cancelMu.Unlock()

	go func() {
		defer func() {
			r.cancelMu.Lock()
			delete(r.cancels, taskID)
			r.cancelMu.Unlock()
		}()

		select {
		case <-ctx.Done():
			return
		case r.slots <- struct{}{}:
			defer func() { <-r.slots }()
		}

		if err := r.runDelegatedTask(ctx, taskID); err != nil {
			if ctx.Err() == nil {
				msg := err.Error()
				_ = r.store.SaveTaskState(taskID, "error", nil, &msg, nil, nil)
				_ = r.store.AppendTaskMessage(taskID, "system", "执行失败："+msg, "{}")
				if data, loadErr := r.store.LoadTaskRuntime(taskID); loadErr == nil {
					r.PublishEvent(protocol.NewWsTaskUpdated(
						data.Summary.ID, data.Summary.OriginDeviceID, data.Summary.OriginSessionID, "error", msg,
					))
				}
			}
		}
	}()
}

func (r *Runtime) runDelegatedTask(ctx context.Context, taskID string) error {
	data, err := r.store.LoadTaskRuntime(taskID)
	if err != nil {
		return err
	}
	task := data.Summary
	modelMsgs := data.ModelMessages

	llmCfg, err := llm.ResolveConfig(r.store, data.ModelOverride)
	if err != nil {
		return err
	}

	if err := r.store.SaveTaskState(taskID, "running", nil, nil, nil, nil); err != nil {
		return err
	}
	r.PublishEvent(protocol.NewWsTaskUpdated(
		task.ID, task.OriginDeviceID, task.OriginSessionID, "running", "开始执行："+task.Title,
	))

	if len(modelMsgs) == 0 {
		modelMsgs = append(modelMsgs, map[string]any{
			"role":    "system",
			"content": r.buildSystemPrompt(true, data.Context),
		})
		if data.Context != nil {
			modelMsgs = append(modelMsgs, map[string]any{
				"role":    "user",
				"content": renderContextSnapshot(data.Context, task.Goal),
			})
		} else {
			modelMsgs = append(modelMsgs, map[string]any{
				"role":    "user",
				"content": "任务目标：\n" + task.Goal,
			})
		}
	}

	tools := serverToolDefinitions(true, false, &data.Policy)
	maxRounds := data.Policy.MaxRounds
	if maxRounds < 1 {
		maxRounds = 1
	}
	if maxRounds > 64 {
		maxRounds = 64
	}

	for round := 0; round < maxRounds; round++ {
		if ctx.Err() != nil {
			return nil
		}
		if round >= 4 {
			pruneOldToolResults(modelMsgs)
		}
		resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, modelMsgs, tools, func(kind, text string) {
			r.PublishEvent(protocol.NewWsTaskStreamDelta(taskID, kind, text))
		})
		if err != nil {
			return err
		}
		if ctx.Err() != nil {
			return nil
		}

		if len(resp.ToolCalls) == 0 {
			finalText := strings.TrimSpace(resp.Content)
			msg := map[string]any{"role": "assistant", "content": finalText}
			if resp.Reasoning != "" {
				msg["reasoning_content"] = resp.Reasoning
			}
			modelMsgs = append(modelMsgs, msg)
			_ = r.store.AppendTaskMessage(taskID, "assistant", finalText, "{}")
			_ = r.store.SaveTaskState(taskID, "complete", nil, &finalText, nil, modelMsgs)
			r.PublishEvent(protocol.NewWsTaskUpdated(
				task.ID, task.OriginDeviceID, task.OriginSessionID, "complete", truncateRunes(finalText, 400),
			))
			return nil
		}

		modelMsgs = append(modelMsgs, buildAssistantToolMsg(resp))

		for _, call := range resp.ToolCalls {
			args := parseArgsMap(call.Arguments)
			if call.Name == "ask_peer" || call.Name == "report_checkpoint" {
				q, _ := args["question"].(string)
				if q == "" {
					q, _ = args["summary"].(string)
				}
				if q == "" {
					q = "需要你确认后继续"
				}
				metaBytes, _ := json.Marshal(map[string]any{"tool": call.Name, "call_id": call.ID})
				argsRaw, _ := json.Marshal(args)
				_ = r.store.AppendTaskMessage(taskID, "assistant", "[等待回复] "+q, string(metaBytes))
				_ = r.store.SaveTaskState(taskID, "waiting_peer", &q, nil, argsRaw, modelMsgs)
				r.PublishEvent(protocol.NewWsTaskNeedsPeer(
					task.ID, task.OriginDeviceID, task.OriginSessionID, q, argsRaw,
				))
				return nil
			}

			r.PublishEvent(protocol.NewWsTaskStreamDelta(taskID, "tool", "调用工具: "+call.Name))
			resultStr := r.executeServerToolCtx(ctx, call.Name, args, nil)
			metaBytes, _ := json.Marshal(map[string]any{"tool": call.Name})
			_ = r.store.AppendTaskMessage(taskID, "tool", truncateRunes(resultStr, 2000), string(metaBytes))
			modelMsgs = append(modelMsgs, map[string]any{
				"role":         "tool",
				"tool_call_id": call.ID,
				"content":      resultStr,
			})
		}
		_ = r.store.SaveTaskState(taskID, "running", nil, nil, nil, modelMsgs)
	}

	summary := "已达到服务端最大工具轮次，请查看中间过程或补充指令继续。"
	_ = r.store.SaveTaskState(taskID, "blocked", &summary, &summary, nil, modelMsgs)
	r.PublishEvent(protocol.NewWsTaskUpdated(
		task.ID, task.OriginDeviceID, task.OriginSessionID, "blocked", summary,
	))
	return nil
}

func (r *Runtime) ResumeDelegatedTask(taskID string, req *protocol.ReplyServerTaskRequest) error {
	data, err := r.store.LoadTaskRuntime(taskID)
	if err != nil {
		return err
	}
	modelMsgs := data.ModelMessages
	var combined strings.Builder
	if len(req.DeltaMessages) > 0 {
		combined.WriteString("【原会话新增上下文】\n")
		maxID := data.Summary.LastMsgID
		for _, m := range req.DeltaMessages {
			if m.MsgID > maxID {
				maxID = m.MsgID
			}
			fmt.Fprintf(&combined, "- %s: %s\n", m.Role, m.Content)
		}
		_ = r.store.UpdateTaskLastMsgID(taskID, maxID)
		combined.WriteByte('\n')
	}
	if req.ApproveCheckpoint != nil {
		if *req.ApproveCheckpoint {
			combined.WriteString("【检查点已批准】\n")
		} else {
			combined.WriteString("【检查点被驳回/需调整】\n")
		}
	}
	combined.WriteString(strings.TrimSpace(req.Message))
	replyText := combined.String()

	pendingCallID := lastPendingToolCallID(modelMsgs)
	if pendingCallID != "" {
		modelMsgs = append(modelMsgs, map[string]any{
			"role":         "tool",
			"tool_call_id": pendingCallID,
			"content":      replyText,
		})
	} else {
		modelMsgs = append(modelMsgs, map[string]any{
			"role":    "user",
			"content": replyText,
		})
	}

	if err := r.store.AppendTaskMessage(taskID, "user", replyText, "{}"); err != nil {
		return err
	}
	if err := r.store.SaveTaskState(taskID, "queued", nil, nil, nil, modelMsgs); err != nil {
		return err
	}
	r.SpawnDelegatedTask(taskID)
	return nil
}

// ---- Direct Chat (Async Queue + Legacy SSE) ----

func (r *Runtime) SubmitDirectChat(sessionID, userContent, modelOverride string) (map[string]any, error) {
	modelOV := strings.TrimSpace(modelOverride)
	out := r.ChatQueue.SubmitUser(sessionID, userContent, modelOV)
	if out.Started {
		msgID, err := r.store.AppendChatMessage(sessionID, "user", userContent, "")
		if err != nil {
			out.Cancel()
			r.ChatQueue.Release(sessionID)
			return nil, err
		}
		r.spawnSessionDriver(sessionID, modelOV, out.Ctx)
		return map[string]any{
			"status": "started",
			"msg_id": msgID,
			"cursor": out.Cursor,
			"queued": []chatqueue.QueuedUserItem{},
		}, nil
	}
	return map[string]any{
		"status":   "queued",
		"queue_id": out.QueueID,
		"cursor":   out.Cursor,
		"queued":   out.Queued,
	}, nil
}

func (r *Runtime) PostBgEvent(sessionID, text string) {
	if strings.TrimSpace(sessionID) == "" {
		return
	}
	ctx, cancel, item := r.ChatQueue.EnqueueBgEvent(sessionID, text)
	if item == nil {
		return
	}
	dbID, err := r.store.AppendChatMessage(sessionID, "user", item.Content, "")
	if err != nil {
		log.Printf("[agent] 后台通知入库失败(%s): %v", sessionID, err)
		cancel()
		r.ChatQueue.Release(sessionID)
		return
	}
	r.ChatQueue.Emit(sessionID, map[string]any{
		"type":      "queued_absorbed",
		"db_id":     dbID,
		"content":   item.Content,
		"event":     true,
		"answering": false,
	})
	r.spawnSessionDriver(sessionID, "", ctx)
}

func (r *Runtime) RunDirectChat(ctx context.Context, sessionID, userContent, modelOverride string, emit func(map[string]any)) (string, error) {
	_, ch, unsub := r.ChatQueue.Subscribe(sessionID, ^uint64(0))
	defer unsub()

	sub, err := r.SubmitDirectChat(sessionID, userContent, modelOverride)
	if err != nil {
		return "", err
	}
	if sub["status"] == "queued" {
		emit(map[string]any{
			"type":     "queued",
			"queue_id": sub["queue_id"],
			"queued":   sub["queued"],
		})
		emit(map[string]any{"type": "done", "content": ""})
		return "", nil
	}

	var finalText string
	for {
		select {
		case <-ctx.Done():
			return finalText, nil
		case env, ok := <-ch:
			if !ok {
				return finalText, nil
			}
			kind, _ := env.Event["type"].(string)
			switch kind {
			case "reasoning", "tool", "token":
				emit(env.Event)
			case "done", "detached_to_bg", "cancelled":
				finalText, _ = env.Event["content"].(string)
				emit(map[string]any{"type": "done", "content": finalText})
				return finalText, nil
			case "error":
				emit(env.Event)
				return finalText, nil
			}
		}
	}
}

func (r *Runtime) spawnSessionDriver(sessionID, initialModelOverride string, initialCtx context.Context) {
	go func() {
		ctx := initialCtx
		modelOV := initialModelOverride
		for {
			r.ChatQueue.Emit(sessionID, map[string]any{"type": "turn_started", "session_id": sessionID})
			exit, err := r.runDirectTurn(ctx, sessionID, modelOV)
			if err != nil {
				log.Printf("[agent] 服务端对话执行出错(%s): %v", sessionID, err)
				r.ChatQueue.Emit(sessionID, map[string]any{"type": "error", "message": err.Error()})
				r.ChatQueue.Release(sessionID)
				return
			}
			switch exit {
			case turnDone, turnDetached:
				nextCtx, _, batch := r.ChatQueue.NextOrIdle(sessionID)
				if len(batch) == 0 {
					return
				}
				modelOV = ""
				for i := len(batch) - 1; i >= 0; i-- {
					if batch[i].ModelOverride != "" {
						modelOV = batch[i].ModelOverride
						break
					}
				}
				for _, item := range batch {
					dbID, err := r.store.AppendChatMessage(sessionID, "user", item.Content, "")
					if err != nil {
						log.Printf("[agent] 排队消息入库失败(%s): %v", sessionID, err)
						continue
					}
					r.ChatQueue.Emit(sessionID, map[string]any{
						"type":      "queued_absorbed",
						"db_id":     dbID,
						"content":   item.Content,
						"event":     item.Event,
						"answering": false,
					})
				}
				ctx = nextCtx
			case turnCancelled:
				r.ChatQueue.Release(sessionID)
				return
			}
		}
	}()
}

func (r *Runtime) runDirectTurn(ctx context.Context, sessionID, modelOverride string) (directTurnExit, error) {
	history, err := r.store.LoadChatMessages(sessionID, 40)
	if err != nil {
		return turnCancelled, err
	}
	sysPrompt := r.buildSystemPrompt(false, nil)
	runningBg := r.ChatQueue.RunningBgLabels(r.ssh)
	if len(runningBg) > 0 {
		sysPrompt += fmt.Sprintf(
			"\n<active_background_tasks>\n当前有 %d 个后台任务正在运行：%s\n（如用户询问进度或继续提新问题，直接自然回应，不要重复启动同一任务。）\n</active_background_tasks>\n",
			len(runningBg), strings.Join(runningBg, "；"),
		)
	}

	modelMsgs := []map[string]any{{"role": "system", "content": sysPrompt}}
	for _, m := range history {
		if len(modelMsgs) > 0 && modelMsgs[len(modelMsgs)-1]["role"] == "user" && m.Role == "user" {
			old, _ := modelMsgs[len(modelMsgs)-1]["content"].(string)
			modelMsgs[len(modelMsgs)-1]["content"] = old + "\n\n" + m.Content
		} else {
			modelMsgs = append(modelMsgs, map[string]any{"role": m.Role, "content": m.Content})
		}
	}

	llmCfg, err := llm.ResolveConfig(r.store, modelOverride)
	if err != nil {
		return turnCancelled, err
	}
	policy := protocol.DefaultExecutionPolicy()
	tools := serverToolDefinitions(false, false, &policy)
	detachBase := r.ChatQueue.DetachSeq(sessionID)
	var finalContent, finalReasoning string
	hitRoundLimit := true
	var executedTools []string

	taskTitle := "后台排查任务"
	for i := len(modelMsgs) - 1; i >= 0; i-- {
		if modelMsgs[i]["role"] == "user" {
			if s, _ := modelMsgs[i]["content"].(string); s != "" {
				parts := strings.Split(s, "---\n")
				tail := strings.TrimSpace(parts[len(parts)-1])
				if tail != "" {
					taskTitle = truncateRunes(tail, 36)
				}
			}
			break
		}
	}

	handleCancelled := func() (directTurnExit, error) {
		partial := "（已中断）"
		if strings.TrimSpace(finalContent) != "" {
			partial = strings.TrimSpace(finalContent) + "\n\n（已中断）"
		}
		dbID, err := r.store.AppendChatMessage(sessionID, "assistant", partial, finalReasoning)
		if err != nil {
			return turnCancelled, err
		}
		r.ChatQueue.Emit(sessionID, map[string]any{"type": "cancelled", "db_id": dbID, "content": partial})
		return turnCancelled, nil
	}

	for round := 0; round < DirectChatMaxToolRounds; round++ {
		if ctx.Err() != nil {
			return handleCancelled()
		}

		if round > 0 {
			if r.ChatQueue.DetachSeq(sessionID) != detachBase {
				initialBlocks := r.ChatQueue.ActiveBlocksClone(sessionID)
				stepDesc := fmt.Sprintf("后台继续排查（已执行 %d 步）", round)
				bgID, bgCtx, _ := r.ChatQueue.RegisterBgInvestigation(sessionID, taskTitle, stepDesc, initialBlocks, r.ssh)
				notice := fmt.Sprintf(
					"已按你的要求将该任务转入后台持续执行（已完成 %d 步，task_id=%s，可在顶部「后台运行中」查看或停止）。现在你可以随时继续提问，完成后会自动汇报结果。",
					round, bgID,
				)
				dbID, err := r.store.AppendChatMessage(sessionID, "assistant", notice, finalReasoning)
				if err != nil {
					return turnCancelled, err
				}
				r.ChatQueue.Emit(sessionID, map[string]any{
					"type":    "detached_to_bg",
					"task_id": bgID,
					"title":   taskTitle,
					"db_id":   dbID,
					"content": notice,
				})
				r.spawnBgInvestigation(bgID, sessionID, taskTitle, modelMsgs, modelOverride, round, executedTools, finalReasoning, bgCtx)
				return turnDetached, nil
			}

			batch := r.ChatQueue.TakePending(sessionID)
			if len(batch) > 0 {
				hasUser := false
				for _, p := range batch {
					if !p.Event {
						hasUser = true
						break
					}
				}
				if hasUser && (len(executedTools) > 0 || strings.TrimSpace(finalContent) != "") {
					cpText := strings.TrimSpace(finalContent)
					if cpText == "" {
						start := len(executedTools) - 4
						if start < 0 {
							start = 0
						}
						cpText = fmt.Sprintf("（正在排查中，已完成 %d 步操作：%s，下面先回应你的新消息）",
							len(executedTools), strings.Join(executedTools[start:], " → "))
					}
					cpID, err := r.store.AppendChatMessage(sessionID, "assistant", cpText, finalReasoning)
					if err != nil {
						return turnCancelled, err
					}
					finalContent = ""
					finalReasoning = ""
					r.ChatQueue.Emit(sessionID, map[string]any{
						"type":    "turn_checkpoint",
						"db_id":   cpID,
						"content": cpText,
					})
				}
				for _, item := range batch {
					dbID, err := r.store.AppendChatMessage(sessionID, "user", item.Content, "")
					if err != nil {
						return turnCancelled, err
					}
					r.ChatQueue.Emit(sessionID, map[string]any{
						"type":      "queued_absorbed",
						"db_id":     dbID,
						"content":   item.Content,
						"event":     item.Event,
						"answering": true,
					})
					modelMsgs = append(modelMsgs, map[string]any{"role": "user", "content": item.Content})
				}
				if hasUser {
					modelMsgs = append(modelMsgs, map[string]any{
						"role":    "system",
						"content": "用户在你工作期间发来了上面的新消息。先在回复里简短回应（一两句即可），然后结合新消息继续或调整原任务；如果用户要求停下、改方向或补充条件，立刻照做。",
					})
				}
			}
		}

		if round >= 4 {
			pruneOldToolResults(modelMsgs)
		}

		resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, modelMsgs, tools, func(kind, text string) {
			r.ChatQueue.Emit(sessionID, map[string]any{"type": kind, "text": text})
		})
		if err != nil {
			if ctx.Err() != nil {
				return handleCancelled()
			}
			return turnCancelled, err
		}

		if resp.Reasoning != "" {
			finalReasoning += resp.Reasoning
		}
		if len(resp.ToolCalls) == 0 {
			finalContent = resp.Content
			hitRoundLimit = false
			break
		}

		modelMsgs = append(modelMsgs, buildAssistantToolMsg(resp))

		for _, call := range resp.ToolCalls {
			if ctx.Err() != nil {
				break
			}
			executedTools = append(executedTools, call.Name)
			r.ChatQueue.Emit(sessionID, map[string]any{"type": "tool", "name": call.Name, "status": "running"})
			args := parseArgsMap(call.Arguments)
			var res string
			if call.Name == "server_shell" {
				cmdStr, _ := args["command"].(string)
				res = r.runShellInterruptible(ctx, strings.TrimSpace(cmdStr), sessionID, detachBase)
			} else {
				res = r.executeServerToolCtx(ctx, call.Name, args, &chatToolCtx{sessionID: sessionID, detachBase: detachBase})
			}
			if strings.Contains(res, `"background": true`) || strings.Contains(res, `"background":true`) {
				detachBase = r.ChatQueue.DetachSeq(sessionID)
			}
			r.ChatQueue.Emit(sessionID, map[string]any{
				"type":    "tool",
				"name":    call.Name,
				"status":  "done",
				"preview": truncateRunes(res, 240),
			})
			modelMsgs = append(modelMsgs, map[string]any{
				"role":         "tool",
				"tool_call_id": call.ID,
				"content":      res,
			})
		}
	}

	if hitRoundLimit && strings.TrimSpace(finalContent) == "" {
		finalContent = r.summarizeRoundLimit(ctx, llmCfg, &modelMsgs, executedTools, &finalReasoning, sessionID, "")
	}

	dbID, err := r.store.AppendChatMessage(sessionID, "assistant", finalContent, finalReasoning)
	if err != nil {
		return turnCancelled, err
	}
	r.ChatQueue.Emit(sessionID, map[string]any{"type": "done", "db_id": dbID, "content": finalContent})
	return turnDone, nil
}

func (r *Runtime) spawnBgInvestigation(
	bgID, sessionID, title string,
	modelMsgs []map[string]any,
	modelOverride string,
	startRound int,
	executedTools []string,
	finalReasoning string,
	ctx context.Context,
) {
	go func() {
		llmCfg, err := llm.ResolveConfig(r.store, modelOverride)
		if err != nil {
			r.ChatQueue.FinishBgInvestigation(bgID, "failed", "初始化失败："+err.Error(), err.Error(), r.ssh)
			r.PostBgEvent(sessionID, fmt.Sprintf("后台排查「%s」失败：%v", title, err))
			return
		}
		policy := protocol.DefaultExecutionPolicy()
		tools := serverToolDefinitions(false, false, &policy)
		var finalContent string
		hitRoundLimit := true

		for round := startRound; round < DirectChatMaxToolRounds; round++ {
			if ctx.Err() != nil {
				r.ChatQueue.FinishBgInvestigation(bgID, "cancelled", "已手动停止", "", r.ssh)
				return
			}
			if round >= 4 {
				pruneOldToolResults(modelMsgs)
			}
			step := fmt.Sprintf("已执行第 %d 步 · 整理分析中…", round+1)
			r.ChatQueue.UpdateBgInvestigationEvent(bgID, &step, nil)

			resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, modelMsgs, tools, func(kind, text string) {
				r.ChatQueue.UpdateBgInvestigationEvent(bgID, nil, map[string]any{"type": kind, "text": text})
			})
			if err != nil {
				if ctx.Err() != nil {
					r.ChatQueue.FinishBgInvestigation(bgID, "cancelled", "已手动停止", "", r.ssh)
					return
				}
				log.Printf("[agent] 后台排查任务失败(%s): %v", bgID, err)
				r.ChatQueue.FinishBgInvestigation(bgID, "failed", "执行失败："+err.Error(), err.Error(), r.ssh)
				r.PostBgEvent(sessionID, fmt.Sprintf("后台排查「%s」执行出错：%v", title, err))
				return
			}
			if resp.Reasoning != "" {
				finalReasoning += resp.Reasoning
			}
			if len(resp.ToolCalls) == 0 {
				finalContent = resp.Content
				hitRoundLimit = false
				break
			}
			modelMsgs = append(modelMsgs, buildAssistantToolMsg(resp))
			for _, call := range resp.ToolCalls {
				if ctx.Err() != nil {
					break
				}
				executedTools = append(executedTools, call.Name)
				stepStr := fmt.Sprintf("已执行第 %d 步 · %s", round+1, call.Name)
				r.ChatQueue.UpdateBgInvestigationEvent(bgID, &stepStr, map[string]any{"type": "tool", "name": call.Name, "status": "running"})
				args := parseArgsMap(call.Arguments)
				res := r.executeServerToolCtx(ctx, call.Name, args, nil)
				r.ChatQueue.UpdateBgInvestigationEvent(bgID, nil, map[string]any{
					"type": "tool", "name": call.Name, "status": "done", "preview": truncateRunes(res, 240),
				})
				modelMsgs = append(modelMsgs, map[string]any{
					"role": "tool", "tool_call_id": call.ID, "content": res,
				})
			}
		}

		if ctx.Err() != nil {
			r.ChatQueue.FinishBgInvestigation(bgID, "cancelled", "已手动停止", "", r.ssh)
			return
		}
		if hitRoundLimit && strings.TrimSpace(finalContent) == "" {
			finalContent = r.summarizeRoundLimit(ctx, llmCfg, &modelMsgs, executedTools, &finalReasoning, sessionID, bgID)
		}
		finishedText := strings.TrimSpace(finalContent)
		if finishedText == "" {
			finishedText = buildRoundLimitFallback(executedTools)
		}
		r.ChatQueue.FinishBgInvestigation(bgID, "succeeded", fmt.Sprintf("已完成（共 %d 步）", len(executedTools)), finishedText, r.ssh)

		if !r.ChatQueue.IsRunning(sessionID) {
			report := fmt.Sprintf("✅ **后台任务已完成**（%s）\n\n%s", title, finishedText)
			if dbID, err := r.store.AppendChatMessage(sessionID, "assistant", report, finalReasoning); err == nil {
				r.ChatQueue.Emit(sessionID, map[string]any{
					"type": "done", "db_id": dbID, "content": report, "from_bg_task": bgID,
				})
				return
			}
		}
		r.PostBgEvent(sessionID, fmt.Sprintf("后台排查任务「%s」（%s）已完成，结果如下：\n\n%s", title, bgID, truncateRunes(finishedText, 1800)))
	}()
}

func (r *Runtime) summarizeRoundLimit(
	ctx context.Context,
	llmCfg llm.ActiveLlmConfig,
	modelMsgs *[]map[string]any,
	executedTools []string,
	finalReasoning *string,
	sessionID, bgID string,
) string {
	pruneOldToolResults(*modelMsgs)
	*modelMsgs = append(*modelMsgs, map[string]any{
		"role": "user",
		"content": fmt.Sprintf(
			"系统提示：本次任务已达到单轮最大工具调用步数（%d 轮），请立即停止继续执行，直接用简洁中文向用户汇报：\n"+
				"1. 已完成的操作与关键结果（如涉及文件写入、命令变更或外部接口提交，请明确列出状态）；\n"+
				"2. 尚未完成的部分与下一步计划；\n"+
				"3. 询问用户是否需要接着继续执行。",
			DirectChatMaxToolRounds,
		),
	})
	resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, *modelMsgs, nil, func(kind, text string) {
		ev := map[string]any{"type": kind, "text": text}
		if bgID != "" {
			r.ChatQueue.UpdateBgInvestigationEvent(bgID, nil, ev)
		} else if sessionID != "" {
			r.ChatQueue.Emit(sessionID, ev)
		}
	})
	if err != nil {
		log.Printf("[agent] 达到工具轮次上限后生成收尾总结失败: %v", err)
		return buildRoundLimitFallback(executedTools)
	}
	if resp.Reasoning != "" {
		*finalReasoning += resp.Reasoning
	}
	text := strings.TrimSpace(resp.Content)
	if text == "" {
		return buildRoundLimitFallback(executedTools)
	}
	if !strings.Contains(text, "继续") {
		text += fmt.Sprintf("\n\n---\n已达到单轮最大执行步数（%d 轮）。是否需要我接着继续执行？请直接回复「继续」。", DirectChatMaxToolRounds)
	}
	return text
}

// ---- Feishu Bridge ----

func (r *Runtime) RunFeishuTurn(
	ctx context.Context,
	sessionID string,
	history []protocol.ServerChatMessage,
	prompt string,
	systemExtra string,
	recallFn func(date *string, segmentSeq *int64, keyword *string, limit int) (string, error),
	onProgress func(feishu.FeishuProgressEvent),
) (feishu.FeishuTurnResult, error) {
	sysPrompt := r.buildSystemPrompt(false, nil) + systemExtra
	modelMsgs := []map[string]any{{"role": "system", "content": sysPrompt}}
	for _, m := range history {
		modelMsgs = append(modelMsgs, map[string]any{"role": m.Role, "content": m.Content})
	}
	modelMsgs = append(modelMsgs, map[string]any{"role": "user", "content": prompt})

	llmCfg, err := llm.ResolveConfig(r.store, "")
	if err != nil {
		return feishu.FeishuTurnResult{}, err
	}
	policy := protocol.DefaultExecutionPolicy()
	tools := serverToolDefinitions(false, recallFn != nil, &policy)

	var finalContent, finalReasoning string
	hitRoundLimit := true
	var executedTools []string

	for round := 0; round < DirectChatMaxToolRounds; round++ {
		if round >= 4 {
			pruneOldToolResults(modelMsgs)
		}
		resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, modelMsgs, tools, func(kind, text string) {
			if onProgress != nil {
				onProgress(feishu.FeishuProgressEvent{Type: kind, Text: text})
			}
		})
		if err != nil {
			return feishu.FeishuTurnResult{}, err
		}
		if resp.Reasoning != "" {
			finalReasoning += resp.Reasoning
		}
		if len(resp.ToolCalls) == 0 {
			finalContent = resp.Content
			hitRoundLimit = false
			break
		}
		modelMsgs = append(modelMsgs, buildAssistantToolMsg(resp))

		for _, call := range resp.ToolCalls {
			executedTools = append(executedTools, call.Name)
			if onProgress != nil {
				label := strings.TrimSuffix(feishu.ToolStatus(call.Name), "…")
				onProgress(feishu.FeishuProgressEvent{
					Type:    "tool",
					Name:    call.Name,
					Status:  "running",
					Summary: fmt.Sprintf("%s（第 %d/%d 步）…", label, round+1, DirectChatMaxToolRounds),
				})
			}
			args := parseArgsMap(call.Arguments)
			var res string
			if call.Name == "recall_feishu_history" {
				if recallFn != nil {
					var datePtr, kwPtr *string
					var seqPtr *int64
					if s, ok := args["date"].(string); ok && strings.TrimSpace(s) != "" {
						datePtr = &s
					}
					if s, ok := args["keyword"].(string); ok && strings.TrimSpace(s) != "" {
						kwPtr = &s
					}
					if f, ok := args["segment_seq"].(float64); ok {
						v := int64(f)
						seqPtr = &v
					}
					limit := 12
					if f, ok := args["limit"].(float64); ok && f > 0 {
						limit = int(f)
					}
					var rerr error
					res, rerr = recallFn(datePtr, seqPtr, kwPtr, limit)
					if rerr != nil {
						res = "检索飞书历史失败: " + rerr.Error()
					}
				} else {
					res = "当前会话不支持飞书历史检索"
				}
			} else {
				res = r.executeServerToolCtx(ctx, call.Name, args, nil)
			}
			if onProgress != nil {
				onProgress(feishu.FeishuProgressEvent{
					Type: "tool", Name: call.Name, Status: "done", Summary: truncateRunes(res, 240),
				})
			}
			modelMsgs = append(modelMsgs, map[string]any{
				"role": "tool", "tool_call_id": call.ID, "content": res,
			})
		}
	}

	pausedForContinue := false
	if hitRoundLimit && strings.TrimSpace(finalContent) == "" {
		pausedForContinue = true
		if onProgress != nil {
			onProgress(feishu.FeishuProgressEvent{
				Type: "tool", Status: "running", Summary: "已达到本轮最大步数，正在整理阶段性进展…",
			})
		}
		pruneOldToolResults(modelMsgs)
		modelMsgs = append(modelMsgs, map[string]any{
			"role": "user",
			"content": fmt.Sprintf(
				"系统提示：本次任务已达到单轮最大工具调用步数（%d 轮），请立即停止继续执行，直接用简洁中文向用户汇报：\n"+
					"1. 已完成的操作与关键结果（如涉及文件写入、命令变更或外部接口提交，请明确列出状态）；\n"+
					"2. 尚未完成的部分与下一步计划；\n"+
					"3. 询问用户是否需要接着继续执行。",
				DirectChatMaxToolRounds,
			),
		})
		resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, modelMsgs, nil, func(kind, text string) {
			if onProgress != nil {
				onProgress(feishu.FeishuProgressEvent{Type: kind, Text: text})
			}
		})
		if err != nil {
			finalContent = buildRoundLimitFallback(executedTools)
		} else {
			if resp.Reasoning != "" {
				finalReasoning += resp.Reasoning
			}
			text := strings.TrimSpace(resp.Content)
			if text == "" {
				text = buildRoundLimitFallback(executedTools)
			} else if !strings.Contains(text, "继续") {
				text += fmt.Sprintf("\n\n---\n已达到单轮最大执行步数（%d 轮）。是否需要我接着继续执行？请直接回复「继续」（或引用本条消息回复）。", DirectChatMaxToolRounds)
			}
			finalContent = text
		}
	}

	if strings.TrimSpace(finalContent) == "" {
		return feishu.FeishuTurnResult{}, errors.New("未生成最终答复")
	}
	return feishu.FeishuTurnResult{
		Answer:            finalContent,
		Reasoning:         finalReasoning,
		PausedForContinue: pausedForContinue,
	}, nil
}

// ---- Scheduled Jobs ----

func (r *Runtime) RunScheduledPrompt(ctx context.Context, job protocol.ScheduledJob, run protocol.JobRunRecord) (string, string, string) {
	llmCfg, err := llm.ResolveConfig(r.store, "")
	if err != nil {
		return "error", err.Error(), err.Error()
	}
	modelMsgs := []map[string]any{
		{"role": "system", "content": r.buildSystemPrompt(false, nil) + feishu.Instructions},
		{
			"role": "user",
			"content": fmt.Sprintf(
				"【服务端定时任务触发】\n任务名：%s\n说明：%s\n请直接执行并输出简明中文结果摘要：\n%s",
				job.Name, job.Description, job.Prompt,
			),
		},
	}
	policy := protocol.DefaultExecutionPolicy()
	tools := append(serverToolDefinitions(false, false, &policy), feishu.ToolDefinition())
	var transcript []string

	for round := 0; round < 32; round++ {
		if round >= 4 {
			pruneOldToolResults(modelMsgs)
		}
		resp, err := llm.StreamChatCompletion(ctx, r.llmClient, llmCfg, modelMsgs, tools, nil)
		if err != nil {
			msg := err.Error()
			return "error", msg, msg
		}
		if len(resp.ToolCalls) == 0 {
			text := strings.TrimSpace(resp.Content)
			transcript = append(transcript, text)
			return "success", truncateRunes(text, 320), strings.Join(transcript, "\n\n")
		}
		modelMsgs = append(modelMsgs, buildAssistantToolMsg(resp))
		asking := false
		for _, c := range resp.ToolCalls {
			if c.Name == "ask_feishu" {
				asking = true
				break
			}
		}
		for _, call := range resp.ToolCalls {
			args := parseArgsMap(call.Arguments)
			var res string
			if asking && len(resp.ToolCalls) != 1 {
				res = "本轮未执行，请合并问题单独调用 ask_feishu，确认后再继续。"
			} else if asking {
				q, _ := args["question"].(string)
				q = strings.TrimSpace(q)
				ans, askErr := feishu.Ask(ctx, r, &run, q)
				if askErr != nil {
					msg := fmt.Sprintf("%v。待确认：%s", askErr, q)
					transcript = append(transcript, msg)
					return "error", msg, strings.Join(transcript, "\n\n")
				}
				b, _ := json.Marshal(map[string]any{"question": q, "reply": ans})
				res = string(b)
			} else {
				res = r.executeServerToolCtx(ctx, call.Name, args, nil)
			}
			transcript = append(transcript, fmt.Sprintf("[工具 %s]\n%s", call.Name, truncateRunes(res, 1200)))
			modelMsgs = append(modelMsgs, map[string]any{
				"role": "tool", "tool_call_id": call.ID, "content": res,
			})
		}
	}
	return "error", "定时任务超出最大工具轮次", strings.Join(transcript, "\n\n")
}

// ---- Helpers ----

func buildAssistantToolMsg(resp llm.LlmTurnResponse) map[string]any {
	tc := make([]map[string]any, 0, len(resp.ToolCalls))
	for _, c := range resp.ToolCalls {
		tc = append(tc, map[string]any{
			"id":   c.ID,
			"type": "function",
			"function": map[string]any{
				"name":      c.Name,
				"arguments": c.Arguments,
			},
		})
	}
	msg := map[string]any{
		"role":       "assistant",
		"content":    resp.Content,
		"tool_calls": tc,
	}
	if resp.Reasoning != "" {
		msg["reasoning_content"] = resp.Reasoning
	}
	return msg
}

func parseArgsMap(raw string) map[string]any {
	var m map[string]any
	if err := json.Unmarshal([]byte(raw), &m); err != nil || m == nil {
		return map[string]any{}
	}
	return m
}

func lastPendingToolCallID(msgs []map[string]any) string {
	if len(msgs) == 0 {
		return ""
	}
	last := msgs[len(msgs)-1]
	tcs, ok := last["tool_calls"].([]any)
	if !ok || len(tcs) == 0 {
		return ""
	}
	if m, ok := tcs[len(tcs)-1].(map[string]any); ok {
		id, _ := m["id"].(string)
		return id
	}
	return ""
}

func truncateRunes(s string, maxChars int) string {
	if utf8.RuneCountInString(s) <= maxChars {
		return s
	}
	var b strings.Builder
	n := 0
	for _, r := range s {
		if n >= maxChars {
			break
		}
		b.WriteRune(r)
		n++
	}
	return b.String()
}
