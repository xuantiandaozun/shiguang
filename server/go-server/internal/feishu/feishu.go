package feishu

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

const Instructions = "\n服务端定时任务：写日报前核对所有有工作的仓库与项目归属。已有明确映射的直接用；仍不确定的必须在写入或提交前调用 ask_feishu，把所有待确认仓库及可选项目合并一次询问，不得猜测、留空或静默跳过。单独调用，不与写入并行。按回复继续原任务并核对结果，回复只用于确认本次归属，不扩大任务授权。"

var (
	askTimeout         = 1800 * time.Second
	askPollInterval    = 15 * time.Second
	listenerRetryDelay = 10 * time.Second
)

// FeishuProgressEvent reports incremental model/tool progress during a Feishu DM turn.
type FeishuProgressEvent struct {
	Type    string // "reasoning" | "token" | "tool" | "error"
	Text    string
	Name    string
	Status  string
	Summary string
}

// FeishuTurnResult is the output of a single Feishu DM agent turn.
type FeishuTurnResult struct {
	Answer            string
	Reasoning         string
	PausedForContinue bool
}

// AgentBridge decouples internal/feishu from internal/agent to avoid circular imports.
type AgentBridge interface {
	Store() *store.Store
	RunFeishuTurn(
		ctx context.Context,
		sessionID string,
		history []protocol.ServerChatMessage,
		prompt string,
		systemExtra string,
		recallFn func(date *string, segmentSeq *int64, keyword *string, limit int) (string, error),
		onProgress func(FeishuProgressEvent),
	) (FeishuTurnResult, error)
	PublishEvent(ev protocol.WsServerEvent)
	MaterializeCliEnv() (map[string]string, error)
	BuildCliPathEnv() string
	RunCliShell(ctx context.Context, cmd string, extraEnv map[string]string) (ok bool, stdout string, stderr string)
	ToolsBinDir() string
	ToolsHomeDir() string
}

// ToolDefinition returns the OpenAI-compatible tool schema for ask_feishu.
func ToolDefinition() map[string]any {
	return map[string]any{
		"type": "function",
		"function": map[string]any{
			"name":        "ask_feishu",
			"description": "日报仓库所属项目不明确时，通过飞书私信询问本人并等待回复。只写仓库名、必要的区分信息和候选项目，禁止包含凭据、代码或日志。",
			"parameters": map[string]any{
				"type": "object",
				"properties": map[string]any{
					"question": map[string]any{"type": "string"},
				},
				"required": []string{"question"},
			},
		},
	}
}

// ToolStatus returns a human-readable Chinese status label for a tool call.
func ToolStatus(name string) string {
	switch name {
	case "server_shell":
		return "正在执行服务器命令…"
	case "web_fetch":
		return "正在读取网页…"
	case "load_skill":
		return "正在读取技能说明…"
	case "create_skill":
		return "正在保存技能…"
	case "list_cli_tools":
		return "正在检查可用工具…"
	case "install_cli_tool":
		return "正在安装工具…"
	case "list_synced_servers":
		return "正在读取服务器列表…"
	case "recall_feishu_history":
		return "正在检索飞书历史上下文…"
	default:
		return "正在调用工具…"
	}
}

// ---- Pending ask_feishu broker ----

type askReply struct {
	parent string
	text   string
}

type askBroker struct {
	mu      sync.Mutex
	pending map[string]struct{}
	subs    map[chan askReply]struct{}
}

func newAskBroker() *askBroker {
	return &askBroker{
		pending: make(map[string]struct{}),
		subs:    make(map[chan askReply]struct{}),
	}
}

func (b *askBroker) register(msgID string) {
	b.mu.Lock()
	b.pending[msgID] = struct{}{}
	b.mu.Unlock()
}

func (b *askBroker) unregister(msgID string) {
	b.mu.Lock()
	delete(b.pending, msgID)
	b.mu.Unlock()
}

func (b *askBroker) isPending(msgID string) bool {
	b.mu.Lock()
	_, ok := b.pending[msgID]
	b.mu.Unlock()
	return ok
}

func (b *askBroker) subscribe() (chan askReply, func()) {
	ch := make(chan askReply, 32)
	b.mu.Lock()
	b.subs[ch] = struct{}{}
	b.mu.Unlock()
	return ch, func() {
		b.mu.Lock()
		if _, ok := b.subs[ch]; ok {
			delete(b.subs, ch)
			close(ch)
		}
		b.mu.Unlock()
	}
}

func (b *askBroker) deliver(parent, text string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	ev := askReply{parent: parent, text: text}
	for ch := range b.subs {
		select {
		case ch <- ev:
		default:
			select {
			case <-ch:
			default:
			}
			select {
			case ch <- ev:
			default:
			}
		}
	}
}

var defaultAskBroker = newAskBroker()

// ---- JSON & environment helpers ----

func decodeJSONValue(raw string) (map[string]any, error) {
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()
	var v map[string]any
	if err := dec.Decode(&v); err != nil {
		return nil, err
	}
	if v == nil {
		return nil, errors.New("empty json object")
	}
	return v, nil
}

func marshalJSONNoEscape(v any) string {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return "null"
	}
	return strings.TrimSuffix(buf.String(), "\n")
}

func jsonMap(v any) map[string]any {
	m, _ := v.(map[string]any)
	return m
}

func jsonString(v any) string {
	s, _ := v.(string)
	return s
}

func jsonBool(v any) (bool, bool) {
	b, ok := v.(bool)
	return b, ok
}

func jsonInt64(v any) (int64, bool) {
	switch n := v.(type) {
	case json.Number:
		if i, err := n.Int64(); err == nil {
			return i, true
		}
		if f, err := n.Float64(); err == nil {
			return int64(f), true
		}
		return 0, false
	case float64:
		return int64(n), true
	case int64:
		return n, true
	case int:
		return int64(n), true
	default:
		return 0, false
	}
}

func cloneEnv(src map[string]string) map[string]string {
	dst := make(map[string]string, len(src)+4)
	for k, v := range src {
		dst[k] = v
	}
	return dst
}

func effectivePathEnv(bridge AgentBridge) string {
	if p := strings.TrimSpace(bridge.BuildCliPathEnv()); p != "" {
		return p
	}
	existing := os.Getenv("PATH")
	binDir := strings.TrimSpace(bridge.ToolsBinDir())
	if binDir == "" {
		return existing
	}
	sep := ":"
	if runtime.GOOS == "windows" {
		sep = ";"
	}
	if existing == "" {
		return binDir
	}
	return binDir + sep + existing
}

// ---- lark-cli wrapper ----

// Only fixed commands go through the shell. Pass JSON as data in env vars, never shell source.
func lark(ctx context.Context, bridge AgentBridge, env map[string]string, cmd string) (map[string]any, error) {
	var wrapped string
	if runtime.GOOS == "windows" {
		wrapped = "[Console]::OutputEncoding=$OutputEncoding=[Text.UTF8Encoding]::new($false); " + cmd
	} else {
		wrapped = `export PATH="$SG_CLI_PATH"; ` + cmd
	}
	ok, out, _ := bridge.RunCliShell(ctx, wrapped, env)
	v, err := decodeJSONValue(out)
	if err != nil {
		return nil, fmt.Errorf("请检查服务端 lark-cli 安装及登录状态: %w", err)
	}
	okFlag, hasOkFlag := jsonBool(v["ok"])
	code, hasCode := jsonInt64(v["code"])
	if !ok || (hasOkFlag && !okFlag) || (hasCode && code != 0) {
		errCode := int64(-1)
		if hasCode {
			errCode = code
		} else if errObj := jsonMap(v["error"]); errObj != nil {
			if ec, ok := jsonInt64(errObj["code"]); ok {
				errCode = ec
			}
		}
		return nil, fmt.Errorf("飞书调用失败，请检查机器人授权及消息权限（错误码 %d）", errCode)
	}
	// Some CLI versions retain the OpenAPI code/data envelope inside their own data.
	if dataMap := jsonMap(v["data"]); dataMap != nil {
		if innerCode, ok := jsonInt64(dataMap["code"]); ok {
			if innerCode != 0 {
				return nil, fmt.Errorf("飞书接口错误码 %d", innerCode)
			}
			return dataMap, nil
		}
	}
	return v, nil
}

func extractReply(data map[string]any, user, message string) (string, bool, error) {
	if data == nil {
		return "", false, errors.New("无法解析飞书消息列表")
	}
	items, ok := data["items"].([]any)
	if !ok {
		return "", false, errors.New("无法解析飞书消息列表")
	}
	for _, raw := range items {
		item := jsonMap(raw)
		if item == nil {
			continue
		}
		sender := jsonMap(item["sender"])
		if sender == nil ||
			jsonString(sender["id"]) != user ||
			jsonString(sender["sender_type"]) != "user" ||
			jsonString(item["parent_id"]) != message ||
			jsonString(item["msg_type"]) != "text" {
			continue
		}
		if deleted, ok := jsonBool(item["deleted"]); ok && deleted {
			continue
		}
		bodyMap := jsonMap(item["body"])
		if bodyMap == nil {
			continue
		}
		contentStr := jsonString(bodyMap["content"])
		if contentStr == "" {
			continue
		}
		parsedBody, err := decodeJSONValue(contentStr)
		if err != nil {
			continue
		}
		text := strings.TrimSpace(jsonString(parsedBody["text"]))
		if text != "" {
			return text, true, nil
		}
	}
	return "", false, nil
}

// Ask sends a confirmation DM to the owner on Feishu and waits up to 30 minutes for a quoted text reply.
func Ask(ctx context.Context, bridge AgentBridge, run *protocol.JobRunRecord, question string) (string, error) {
	if question == "" || len(question) > 6000 {
		return "", errors.New("待确认问题为空或过长")
	}
	env, err := bridge.MaterializeCliEnv()
	if err != nil {
		return "", err
	}
	env = cloneEnv(env)
	env["SG_CLI_PATH"] = effectivePathEnv(bridge)

	user, hasEnvUser := os.LookupEnv("SHIGUANG_FEISHU_OPEN_ID")
	if !hasEnvUser {
		status, err := lark(ctx, bridge, env, "lark-cli auth status --json")
		if err != nil {
			return "", err
		}
		identities := jsonMap(status["identities"])
		userObj := jsonMap(identities["user"])
		user = jsonString(userObj["openId"])
		if user == "" {
			return "", errors.New("未找到本人飞书账号，请设置 SHIGUANG_FEISHU_OPEN_ID")
		}
	}
	if !strings.HasPrefix(user, "ou_") || len(user) <= 3 {
		return "", errors.New("飞书 open_id 无效")
	}

	text := fmt.Sprintf(
		"【%s】请确认仓库所属项目\n%s\n请在 30 分钟内引用本条消息，用一条文字回复，例如：仓库 A 属于项目甲，仓库 B 跳过。",
		run.JobName,
		question,
	)

	replyCh, unsub := defaultAskBroker.subscribe()
	defer unsub()

	sent, err := sendText(ctx, bridge, env, user, text)
	if err != nil {
		return "", err
	}
	return waitForReply(ctx, bridge, run, question, user, sent, env, replyCh)
}

func sendText(ctx context.Context, bridge AgentBridge, env map[string]string, user, text string) (map[string]any, error) {
	body := map[string]any{
		"receive_id": user,
		"msg_type":   "text",
		"content":    marshalJSONNoEscape(map[string]any{"text": text}),
		"uuid":       uuid.NewString(),
	}
	env["SG_IM_BODY"] = marshalJSONNoEscape(body)
	var cmd string
	if runtime.GOOS == "windows" {
		cmd = `$env:SG_IM_BODY | lark-cli api POST /open-apis/im/v1/messages --params '{\"receive_id_type\":\"open_id\"}' --as bot --data -`
	} else {
		cmd = `lark-cli api POST /open-apis/im/v1/messages --params '{"receive_id_type":"open_id"}' --as bot --data "$SG_IM_BODY"`
	}
	resp, err := lark(ctx, bridge, env, cmd)
	if err != nil {
		return nil, fmt.Errorf("发送飞书私信失败: %w", err)
	}
	return resp, nil
}

func waitForReply(
	ctx context.Context,
	bridge AgentBridge,
	run *protocol.JobRunRecord,
	question string,
	user string,
	sent map[string]any,
	env map[string]string,
	replyCh <-chan askReply,
) (string, error) {
	data := jsonMap(sent["data"])
	message := jsonString(data["message_id"])
	if message == "" {
		return "", errors.New("飞书未返回消息编号")
	}
	chatID := jsonString(data["chat_id"])
	if chatID == "" {
		return "", errors.New("飞书未返回会话编号")
	}

	defaultAskBroker.register(message)
	defer defaultAskBroker.unregister(message)

	progress := *run
	progress.Summary = fmt.Sprintf("等待飞书回复：%s", question)
	_ = bridge.Store().RecordJobRun(&progress)
	bridge.PublishEvent(protocol.NewWsJobRunReported(progress))

	env["SG_IM_BODY"] = marshalJSONNoEscape(map[string]any{
		"container_id_type": "chat",
		"container_id":      chatID,
		"sort_type":         "ByCreateTimeDesc",
		"page_size":         50,
	})
	var listCmd string
	if runtime.GOOS == "windows" {
		listCmd = `$env:SG_IM_BODY | lark-cli api GET /open-apis/im/v1/messages --as bot --params -`
	} else {
		listCmd = `lark-cli api GET /open-apis/im/v1/messages --as bot --params "$SG_IM_BODY"`
	}

	deadline := time.NewTimer(askTimeout)
	defer deadline.Stop()

	failures := 0
	var answer string
	for {
		poll := time.NewTimer(askPollInterval)
		gotDirect := false
		select {
		case <-ctx.Done():
			poll.Stop()
			return "", ctx.Err()
		case <-deadline.C:
			poll.Stop()
			return "", errors.New("30 分钟内未收到飞书引用回复")
		case rep, ok := <-replyCh:
			poll.Stop()
			if !ok {
				return "", errors.New("飞书回复通道已关闭")
			}
			if rep.parent == message {
				answer = rep.text
				gotDirect = true
			} else {
				continue
			}
		case <-poll.C:
		}
		if gotDirect {
			break
		}

		v, err := lark(ctx, bridge, env, listCmd)
		if err != nil {
			failures++
			_, hasEnvOwner := os.LookupEnv("SHIGUANG_FEISHU_OPEN_ID")
			if failures >= 3 && !hasEnvOwner {
				return "", fmt.Errorf("读取飞书回复失败: %w", err)
			}
			continue
		}
		failures = 0
		if text, found, err := extractReply(jsonMap(v["data"]), user, message); err != nil {
			return "", err
		} else if found {
			answer = text
			break
		}
	}

	progress.Summary = "已收到飞书回复，继续执行"
	_ = bridge.Store().RecordJobRun(&progress)
	bridge.PublishEvent(protocol.NewWsJobRunReported(progress))
	return answer, nil
}

// ---- Incoming event parsing & long-connection listener ----

type incomingMessage struct {
	MessageID string  `json:"message_id"`
	Content   string  `json:"content"`
	ReplyTo   *string `json:"reply_to"`
}

func parseIncoming(line, owner string) (*incomingMessage, bool) {
	v, err := decodeJSONValue(line)
	if err != nil {
		return nil, false
	}
	if jsonString(v["type"]) != "im.message.receive_v1" ||
		jsonString(v["chat_type"]) != "p2p" ||
		jsonString(v["sender_type"]) != "user" ||
		jsonString(v["sender_id"]) != owner ||
		jsonString(v["message_type"]) != "text" {
		return nil, false
	}
	var msg incomingMessage
	if err := json.Unmarshal([]byte(line), &msg); err != nil {
		return nil, false
	}
	if strings.TrimSpace(msg.Content) == "" || msg.MessageID == "" {
		return nil, false
	}
	return &msg, true
}

func buildFeishuEventsCmd(ctx context.Context, bridge AgentBridge) (*exec.Cmd, error) {
	secrets, err := bridge.MaterializeCliEnv()
	if err != nil {
		return nil, err
	}
	binName := "lark-cli"
	if runtime.GOOS == "windows" {
		binName = "lark-cli.cmd"
	}
	pathEnv := effectivePathEnv(bridge)
	bin := resolveInPath(binName, pathEnv)
	cmd := exec.CommandContext(
		ctx,
		bin,
		"event",
		"consume",
		"im.message.receive_v1",
		"--as",
		"bot",
		"--quiet",
	)
	envMap := make(map[string]string)
	for _, kv := range os.Environ() {
		if k, v, ok := strings.Cut(kv, "="); ok {
			envMap[k] = v
		}
	}
	for k, v := range secrets {
		envMap[k] = v
	}
	delete(envMap, "SHIGUANG_OSS_ACCESS_KEY_ID")
	delete(envMap, "SHIGUANG_OSS_ACCESS_KEY_SECRET")
	envMap["PATH"] = pathEnv
	if runtime.GOOS != "windows" {
		if home := strings.TrimSpace(bridge.ToolsHomeDir()); home != "" {
			envMap["HOME"] = home
		}
	}
	envSlice := make([]string, 0, len(envMap))
	for k, v := range envMap {
		envSlice = append(envSlice, k+"="+v)
	}
	cmd.Env = envSlice
	return cmd, nil
}

func resolveInPath(binName, pathEnv string) string {
	for _, dir := range filepath.SplitList(pathEnv) {
		dir = strings.TrimSpace(dir)
		if dir == "" {
			continue
		}
		cand := filepath.Join(dir, binName)
		if info, err := os.Stat(cand); err == nil && !info.IsDir() {
			return cand
		}
	}
	return binName
}

// SpawnListener watches SHIGUANG_FEISHU_OPEN_ID and spawns the lark-cli event consumer
// with automatic reconnect backoff, routing owner DMs to ask_feishu or the chat pipeline.
func SpawnListener(ctx context.Context, bridge AgentBridge) {
	// Receiving arbitrary tool-capable chat requires an explicitly pinned owner.
	owner, ok := os.LookupEnv("SHIGUANG_FEISHU_OPEN_ID")
	if !ok {
		return
	}
	if !strings.HasPrefix(owner, "ou_") || len(owner) <= 3 {
		slog.Warn("SHIGUANG_FEISHU_OPEN_ID 无效，未启动飞书私信")
		return
	}

	msgCh := make(chan incomingMessage, 64)
	userHash := crypto.SHA256Hex([]byte(owner))

	// Dispatcher goroutine: at most 12 in-flight tasks, 4 concurrent active model slots.
	go func() {
		slots := make(chan struct{}, 4)
		taskLimit := make(chan struct{}, 12)
		for {
			select {
			case <-ctx.Done():
				return
			case msg, ok := <-msgCh:
				if !ok {
					return
				}
				select {
				case taskLimit <- struct{}{}:
				case <-ctx.Done():
					return
				}
				go func(m incomingMessage) {
					defer func() {
						<-taskLimit
						if r := recover(); r != nil {
							slog.Warn("飞书任务异常终止", "panic", r)
						}
					}()
					if err := handleChat(ctx, bridge, userHash, m, slots); err != nil {
						slog.Warn("处理飞书私信失败", "err", err)
					}
				}(msg)
			}
		}
	}()

	// Event consumer supervisor goroutine with reconnect backoff.
	go func() {
		defer close(msgCh)
		for {
			if ctx.Err() != nil {
				return
			}
			if err := runEventConsumerOnce(ctx, bridge, owner, msgCh); err != nil {
				if ctx.Err() != nil {
					return
				}
				slog.Warn("飞书长连接事件流异常，10 秒后重试", "err", err)
			} else if ctx.Err() != nil {
				return
			} else {
				slog.Warn("飞书事件流已断开，10 秒后重连")
			}
			timer := time.NewTimer(listenerRetryDelay)
			select {
			case <-ctx.Done():
				timer.Stop()
				return
			case <-timer.C:
			}
		}
	}()
}

func runEventConsumerOnce(ctx context.Context, bridge AgentBridge, owner string, msgCh chan<- incomingMessage) error {
	cmd, err := buildFeishuEventsCmd(ctx, bridge)
	if err != nil {
		return err
	}
	// Keep stdin open: an unbounded lark-cli consumer stops on EOF.
	stdinPipe, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	stdoutPipe, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdinPipe.Close()
		return err
	}
	if err := cmd.Start(); err != nil {
		_ = stdinPipe.Close()
		return fmt.Errorf("启动飞书长连接失败: %w", err)
	}
	defer func() {
		_ = stdinPipe.Close()
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = cmd.Wait()
	}()

	reader := bufio.NewReader(stdoutPipe)
	for {
		line, readErr := reader.ReadString('\n')
		trimmed := strings.TrimRight(line, "\r\n")
		if trimmed != "" {
			if msg, ok := parseIncoming(trimmed, owner); ok {
				if msg.ReplyTo != nil && *msg.ReplyTo != "" && defaultAskBroker.isPending(*msg.ReplyTo) {
					// Only route to ask_feishu when that specific confirmation is actively awaited.
					defaultAskBroker.deliver(*msg.ReplyTo, msg.Content)
				} else {
					select {
					case msgCh <- *msg:
					case <-ctx.Done():
						return ctx.Err()
					}
				}
			}
		}
		if readErr != nil {
			if errors.Is(readErr, io.EOF) {
				return nil
			}
			return readErr
		}
	}
}
