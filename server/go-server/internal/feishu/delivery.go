package feishu

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"runtime"
	"strings"
	"sync"
	"time"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/store"
)

var (
	progressInitialDelay = 3 * time.Second
	progressUpdateDelay  = 1200 * time.Millisecond
	progressMaxElapsed   = 540 * time.Second
	apiTimeout           = 10 * time.Second
)

// IDs used as URL segments must not introduce query strings or additional paths.
func validateID(value string) (string, error) {
	if value == "" {
		return "", errors.New("飞书返回无效 ID")
	}
	for i := 0; i < len(value); i++ {
		b := value[i]
		isAlnum := (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || (b >= '0' && b <= '9')
		if !isAlnum && b != '_' && b != '-' {
			return "", errors.New("飞书返回无效 ID")
		}
	}
	return value, nil
}

func buildPost(text string) map[string]any {
	return map[string]any{
		"zh_cn": map[string]any{
			"content": [][]map[string]any{
				{
					{"tag": "md", "text": text},
				},
			},
		},
	}
}

type replyClient struct {
	bridge  AgentBridge
	message string
	env     map[string]string
}

func (r *replyClient) api(ctx context.Context, method, path string, data any) (map[string]any, error) {
	env := cloneEnv(r.env)
	env["SG_API"] = "/open-apis/" + path
	env["SG_METHOD"] = method
	if data == nil {
		env["SG_BODY"] = "null"
	} else {
		env["SG_BODY"] = marshalJSONNoEscape(data)
	}

	var cmd string
	switch {
	case runtime.GOOS == "windows" && data == nil:
		cmd = "lark-cli api $env:SG_METHOD $env:SG_API --as bot"
	case runtime.GOOS == "windows" && data != nil:
		cmd = "$env:SG_BODY | lark-cli api $env:SG_METHOD $env:SG_API --as bot --data -"
	case data == nil:
		cmd = `lark-cli api "$SG_METHOD" "$SG_API" --as bot`
	default:
		cmd = `printf '%s' "$SG_BODY" | lark-cli api "$SG_METHOD" "$SG_API" --as bot --data -`
	}

	// A stalled progress request must not hold up the answer for the shell's 120s timeout.
	reqCtx, cancel := context.WithTimeout(ctx, apiTimeout)
	defer cancel()

	type apiRes struct {
		val map[string]any
		err error
	}
	ch := make(chan apiRes, 1)
	go func() {
		v, err := lark(reqCtx, r.bridge, env, cmd)
		ch <- apiRes{val: v, err: err}
	}()

	select {
	case <-reqCtx.Done():
		if errors.Is(reqCtx.Err(), context.DeadlineExceeded) {
			return nil, errors.New("飞书消息接口超时")
		}
		return nil, reqCtx.Err()
	case res := <-ch:
		if res.err != nil {
			return nil, res.err
		}
		return jsonMap(res.val["data"]), nil
	}
}

func (r *replyClient) send(ctx context.Context, kind string, content any, key string) (map[string]any, error) {
	uuidHex := crypto.SHA256Hex([]byte(r.message + ":" + key))
	return r.api(
		ctx,
		"POST",
		fmt.Sprintf("im/v1/messages/%s/reply", r.message),
		map[string]any{
			"msg_type": kind,
			"content":  marshalJSONNoEscape(content),
			"uuid":     uuidHex[:40],
		},
	)
}

func (r *replyClient) mark(ctx context.Context) (string, error) {
	v, err := r.api(
		ctx,
		"POST",
		fmt.Sprintf("im/v1/messages/%s/reactions", r.message),
		map[string]any{
			"reaction_type": map[string]any{"emoji_type": "THINKING"},
		},
	)
	if err != nil {
		return "", err
	}
	// Feishu uses padded URL-safe Base64. Preserve the padding in the DELETE path.
	reaction := jsonString(v["reaction_id"])
	if reaction == "" {
		return "", errors.New("无表情 ID")
	}
	if _, err := validateID(strings.TrimRight(reaction, "=")); err != nil {
		return "", err
	}
	return reaction, nil
}

func (r *replyClient) deliver(ctx context.Context, answer string, progress *progressHandle) ([]string, error) {
	parts := SplitMarkdown(answer)
	start := 0
	var sentIDs []string
	if progress != nil {
		first := answer
		if len(parts) > 1 {
			first = "回复较长，完整内容见下方分段消息。"
		}
		if err := progress.update(ctx, r, first); err == nil {
			if len(parts) == 1 {
				start = 1
			}
			if mid := progress.messageID(); mid != "" {
				sentIDs = append(sentIDs, mid)
			}
		} else {
			slog.Warn("更新飞书最终答复失败，另发消息", "err", err)
		}
		progress.close(ctx, r)
	}
	for i := start; i < len(parts); i++ {
		part := parts[i]
		key := fmt.Sprintf("answer-%d", i)
		sent, err := r.send(ctx, "post", buildPost(part), key)
		if err != nil {
			slog.Warn("飞书富文本发送失败，改用普通文本", "err", err)
			sent, err = r.send(ctx, "text", map[string]any{"text": part}, key)
			if err != nil {
				return sentIDs, err
			}
		}
		if mid := jsonString(sent["message_id"]); mid != "" {
			sentIDs = append(sentIDs, mid)
		}
	}
	return sentIDs, nil
}

// ---- Streaming Card / Legacy Post progress handle ----

type progressKind int

const (
	progressCard progressKind = iota + 1
	progressPost
)

type progressHandle struct {
	kind      progressKind
	cardID    string
	sequence  uint32
	msgID     string
}

func (p *progressHandle) messageID() string {
	return p.msgID
}

func openProgressCard(ctx context.Context, r *replyClient, text string) (*progressHandle, error) {
	body := map[string]any{
		"schema": "2.0",
		"config": map[string]any{
			"streaming_mode": true,
			"update_multi":   true,
		},
		"body": map[string]any{
			"elements": []map[string]any{
				{
					"tag":        "markdown",
					"element_id": "answer",
					"content":    text,
				},
			},
		},
	}
	data, err := r.api(
		ctx,
		"POST",
		"cardkit/v1/cards",
		map[string]any{
			"type": "card_json",
			"data": marshalJSONNoEscape(body),
		},
	)
	if err != nil {
		return nil, err
	}
	cardID, err := validateID(jsonString(data["card_id"]))
	if err != nil {
		return nil, errors.New("无卡片 ID")
	}
	sent, err := r.send(
		ctx,
		"interactive",
		map[string]any{
			"type": "card",
			"data": map[string]any{"card_id": cardID},
		},
		"progress",
	)
	if err != nil {
		return nil, err
	}
	return &progressHandle{
		kind:     progressCard,
		cardID:   cardID,
		sequence: 0,
		msgID:    jsonString(sent["message_id"]),
	}, nil
}

func openProgress(ctx context.Context, r *replyClient, text string) (*progressHandle, error) {
	card, err := openProgressCard(ctx, r, text)
	if err == nil {
		return card, nil
	}
	slog.Warn("飞书流式卡片不可用，改用富文本", "err", err)
	v, err := r.send(ctx, "post", buildPost(text), "progress")
	if err != nil {
		return nil, err
	}
	mid, err := validateID(jsonString(v["message_id"]))
	if err != nil {
		return nil, errors.New("无进度消息 ID")
	}
	return &progressHandle{
		kind:  progressPost,
		msgID: mid,
	}, nil
}

func (p *progressHandle) update(ctx context.Context, r *replyClient, text string) error {
	switch p.kind {
	case progressCard:
		p.sequence++
		_, err := r.api(
			ctx,
			"PUT",
			fmt.Sprintf("cardkit/v1/cards/%s/elements/answer/content", p.cardID),
			map[string]any{
				"sequence": p.sequence,
				"content":  text,
			},
		)
		return err
	case progressPost:
		_, err := r.api(
			ctx,
			"PUT",
			fmt.Sprintf("im/v1/messages/%s", p.msgID),
			map[string]any{
				"msg_type": "post",
				"content":  marshalJSONNoEscape(buildPost(text)),
			},
		)
		return err
	default:
		return nil
	}
}

func (p *progressHandle) close(ctx context.Context, r *replyClient) {
	if p.kind != progressCard {
		return
	}
	settings := map[string]any{
		"config": map[string]any{"streaming_mode": false},
	}
	if _, err := r.api(
		ctx,
		"PATCH",
		fmt.Sprintf("cardkit/v1/cards/%s/settings", p.cardID),
		map[string]any{
			"sequence": p.sequence + 1,
			"settings": marshalJSONNoEscape(settings),
		},
	); err != nil {
		slog.Warn("关闭飞书卡片流式模式失败", "err", err)
	}
}

// ---- Latest-value coalescing progress watch ----

type progressWatch struct {
	mu     sync.Mutex
	val    string
	closed bool
	doneCh chan struct{}
}

func newProgressWatch(initial string) *progressWatch {
	return &progressWatch{
		val:    initial,
		doneCh: make(chan struct{}),
	}
}

func (w *progressWatch) Replace(s string) {
	w.mu.Lock()
	if !w.closed {
		w.val = s
	}
	w.mu.Unlock()
}

func (w *progressWatch) Append(s string) {
	w.mu.Lock()
	if !w.closed {
		w.val += s
	}
	w.mu.Unlock()
}

func (w *progressWatch) Close() {
	w.mu.Lock()
	if !w.closed {
		w.closed = true
		close(w.doneCh)
	}
	w.mu.Unlock()
}

func (w *progressWatch) snapshot() (string, bool) {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.val, w.closed
}

// The model writes only public text and tool labels to a latest-value channel.
// Slow API calls coalesce updates rather than blocking generation or accumulating tokens.
func showProgress(ctx context.Context, r *replyClient, watch *progressWatch) *progressHandle {
	started := time.Now()
	var current *progressHandle
	last := ""
	edits := 0
	delay := progressInitialDelay

	for {
		timer := time.NewTimer(delay)
		select {
		case <-watch.doneCh:
			timer.Stop()
			return current
		case <-ctx.Done():
			timer.Stop()
			return current
		case <-timer.C:
		}

		text, closed := watch.snapshot()
		if closed {
			return current
		}
		if time.Since(started) >= progressMaxElapsed {
			if current != nil {
				_ = current.update(ctx, r, "任务仍在后台执行，完成后会另发结果。")
				current.close(ctx, r)
			}
			return nil
		}
		if text == "" {
			text = "正在处理…"
		}
		if len(text) > 12000 {
			text = "正在整理长回复…"
		}
		delay = progressUpdateDelay
		if text == last {
			continue
		}
		if current == nil {
			p, err := openProgress(ctx, r, text)
			if err != nil {
				slog.Warn("飞书进度提示失败", "err", err)
				return nil
			}
			current = p
		} else {
			if current.kind == progressPost {
				// Reserve edits for completion and avoid displaying partial markup on legacy posts.
				if edits >= 15 || !strings.HasSuffix(text, "…") {
					continue
				}
			}
			if err := current.update(ctx, r, text); err != nil {
				slog.Warn("飞书进度更新失败", "err", err)
				return current
			}
			edits++
		}
		last = text
	}
}

func formatFeishuError(err error) string {
	raw := err.Error()
	lower := strings.ToLower(raw)
	if strings.Contains(raw, "API Key") || strings.Contains(raw, "尚未同步大模型") {
		return "服务端尚未配置或同步可用的大模型 API Key，请先在桌面端配置并同步后再试。"
	}
	if strings.Contains(lower, "timed out") || strings.Contains(lower, "timeout") || strings.Contains(raw, "超时") {
		return "模型响应超时，未能生成完整答复。若任务涉及写入，请先核实执行结果再重试（或发送「继续」）。"
	}
	if strings.Contains(raw, "大模型接口返回") {
		return "上游大模型接口返回异常（可能是限流、服务抖动或上下文过长），未能生成完整答复。若任务涉及写入，请先核实执行结果再重试。"
	}
	return "未能生成完整答复。若任务涉及写入，请先核实执行结果再重试。"
}

func handleChat(
	ctx context.Context,
	bridge AgentBridge,
	userHash string,
	msg incomingMessage,
	slots chan struct{},
) error {
	message, err := validateID(msg.MessageID)
	if err != nil {
		return err
	}
	now := time.Now().UTC()
	loc := FeishuTimezone()
	dayKey := DayKeyFor(now, loc)
	sessionID := DailySessionID(userHash, dayKey)
	sessionTitle := DailySessionTitle(dayKey)

	fresh, err := bridge.Store().ClaimFeishuMessageWithTitle(sessionID, sessionTitle, message)
	if err != nil {
		return err
	}
	if !fresh {
		return nil
	}

	env, err := bridge.MaterializeCliEnv()
	if err != nil {
		return err
	}
	env = cloneEnv(env)
	env["SG_CLI_PATH"] = effectivePathEnv(bridge)
	reply := &replyClient{bridge: bridge, message: message, env: env}

	action, err := ResolveFeishuAction(
		bridge.Store(),
		userHash,
		now,
		loc,
		HotWindowSecs(),
		msg.ReplyTo,
		msg.Content,
	)
	if err != nil {
		return err
	}

	if action.Kind == ActionInstantReply {
		_, err := reply.deliver(ctx, action.InstantReply, nil)
		return err
	}

	plan := action.TurnPlan

	// Sending a reply never waits on the optional reaction API.
	type markResult struct {
		reaction string
		err      error
	}
	markCh := make(chan markResult, 1)
	go func() {
		reaction, mErr := reply.mark(ctx)
		markCh <- markResult{reaction: reaction, err: mErr}
	}()

	watch := newProgressWatch("正在排队…")
	progressCh := make(chan *progressHandle, 1)
	go func() {
		progressCh <- showProgress(ctx, reply, watch)
	}()

	var turnRes FeishuTurnResult
	var assistantMsgID int64
	var turnErr error

	func() {
		defer watch.Close()
		select {
		case slots <- struct{}{}:
			defer func() { <-slots }()
		case <-ctx.Done():
			turnErr = ctx.Err()
			return
		}
		watch.Replace("")

		history := BuildTurnHistory(plan)
		recallFn := func(date *string, segmentSeq *int64, keyword *string, limit int) (string, error) {
			return bridge.Store().RecallFeishuHistory(plan.UserHash, plan.DayKey, date, segmentSeq, keyword, limit)
		}
		onProgress := func(ev FeishuProgressEvent) {
			switch ev.Type {
			case "token":
				watch.Append(ev.Text)
			case "tool":
				if ev.Status == "done" {
					watch.Replace("")
				} else if ev.Summary != "" {
					watch.Replace(ev.Summary)
				} else {
					watch.Replace(ToolStatus(ev.Name))
				}
			}
		}

		res, err := bridge.RunFeishuTurn(
			ctx,
			plan.SessionID,
			history,
			plan.ModelQuestion,
			plan.SystemAddon,
			recallFn,
			onProgress,
		)
		if err != nil {
			turnErr = err
			return
		}
		if strings.TrimSpace(res.Answer) == "" {
			turnErr = errors.New("未生成最终答复")
			return
		}
		_, aID, saveErr := bridge.Store().SaveFeishuSegmentTurn(
			plan.SessionID,
			plan.Segment.ID,
			message,
			plan.RawQuestion,
			res.Answer,
			res.Reasoning,
			res.PausedForContinue,
			store.NowISO(),
		)
		if saveErr != nil {
			turnErr = saveErr
			return
		}
		turnRes = res
		assistantMsgID = aID
	}()

	progress := <-progressCh
	var respondErr error
	if turnErr == nil {
		if turnRes.PausedForContinue {
			slog.Info("飞书长任务已达单轮步数上限并询问用户是否继续",
				"msg", message, "session", plan.SessionID, "seg", plan.Segment.Seq)
		}
		botIDs, err := reply.deliver(ctx, turnRes.Answer, progress)
		if err != nil {
			respondErr = err
		} else if err := bridge.Store().LinkFeishuMessages(
			plan.SessionID,
			plan.Segment.ID,
			&assistantMsgID,
			"assistant",
			botIDs,
		); err != nil {
			slog.Warn("绑定飞书回复消息上下文映射失败", "err", err)
		}
	} else {
		slog.Warn("飞书对话执行失败",
			"msg", message, "session", plan.SessionID, "seg", plan.Segment.Seq, "err", turnErr)
		hint := formatFeishuError(turnErr)
		_, _ = reply.deliver(ctx, hint, progress)
	}

	mark := <-markCh
	if mark.err != nil {
		slog.Warn("飞书思考表情不可用", "err", mark.err)
	} else {
		if _, err := reply.api(
			ctx,
			"DELETE",
			fmt.Sprintf("im/v1/messages/%s/reactions/%s", message, mark.reaction),
			nil,
		); err != nil {
			slog.Warn("移除飞书思考表情失败", "err", err)
		}
	}

	return respondErr
}
