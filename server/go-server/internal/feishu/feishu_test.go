package feishu

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync"
	"testing"
	"time"

	"shiguang-server/internal/crypto"
	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

func openTestStore(t *testing.T, dir string, keyByte byte) *store.Store {
	t.Helper()
	var key [32]byte
	for i := range key {
		key[i] = keyByte
	}
	st, err := store.Open(dir, crypto.NewVault(key))
	if err != nil {
		t.Fatalf("store.Open failed: %v", err)
	}
	return st
}

func shanghaiTime(t *testing.T, y, m, d, hh, mm int) time.Time {
	t.Helper()
	loc, err := time.LoadLocation("Asia/Shanghai")
	if err != nil {
		t.Fatalf("LoadLocation: %v", err)
	}
	return time.Date(y, time.Month(m), d, hh, mm, 0, 0, loc).UTC()
}

// ---- Ports of feishu.rs tests ----

func TestRedeliveryAfterRestartDoesNotRepeatCommand(t *testing.T) {
	dir := t.TempDir()
	first := openTestStore(t, dir, 7)

	fresh, err := first.ClaimFeishuMessageWithTitle("feishu_me", "飞书私信", "om_1")
	if err != nil || !fresh {
		t.Fatalf("first claim om_1 = %v, %v; want true, nil", fresh, err)
	}
	if _, err := first.AppendChatMessage("feishu_me", "user", "今天的日报", ""); err != nil {
		t.Fatalf("append user: %v", err)
	}
	if _, err := first.AppendChatMessage("feishu_me", "assistant", "已整理", ""); err != nil {
		t.Fatalf("append assistant: %v", err)
	}
	if err := first.Close(); err != nil {
		t.Fatalf("close first: %v", err)
	}

	next := openTestStore(t, dir, 7)
	defer func() { _ = next.Close() }()

	if fresh, err := next.ClaimFeishuMessageWithTitle("feishu_me", "飞书私信", "om_1"); err != nil || fresh {
		t.Fatalf("re-claim om_1 = %v, %v; want false, nil", fresh, err)
	}
	if fresh, err := next.ClaimFeishuMessageWithTitle("feishu_me", "飞书私信", "om_2"); err != nil || !fresh {
		t.Fatalf("claim om_2 = %v, %v; want true, nil", fresh, err)
	}
	if fresh, err := next.ClaimFeishuMessageWithTitle("feishu_me", "飞书私信", "om_3"); err != nil || !fresh {
		t.Fatalf("claim om_3 = %v, %v; want true, nil", fresh, err)
	}
	_, _ = next.AppendChatMessage("feishu_me", "user", "快任务", "")
	_, _ = next.AppendChatMessage("feishu_me", "assistant", "先完成", "")
	_, _ = next.AppendChatMessage("feishu_me", "user", "慢任务", "")
	_, _ = next.AppendChatMessage("feishu_me", "assistant", "后完成", "")

	rows, err := next.LoadChatMessages("feishu_me", 40)
	if err != nil {
		t.Fatalf("LoadChatMessages: %v", err)
	}
	want := []string{"今天的日报", "已整理", "快任务", "先完成", "慢任务", "后完成"}
	if len(rows) != len(want) {
		t.Fatalf("got %d rows, want %d", len(rows), len(want))
	}
	for i, w := range want {
		if rows[i].Content != w {
			t.Fatalf("row[%d] = %q, want %q", i, rows[i].Content, w)
		}
	}
}

func TestOnlyOwnerPrivateTextCanStartChat(t *testing.T) {
	event := map[string]any{
		"type":         "im.message.receive_v1",
		"chat_type":    "p2p",
		"sender_type":  "user",
		"sender_id":    "ou_me",
		"message_type": "text",
		"message_id":   "om_1",
		"content":      "你好",
	}
	parse := func(v map[string]any) (*incomingMessage, bool) {
		b, _ := json.Marshal(v)
		return parseIncoming(string(b), "ou_me")
	}

	msg, ok := parse(event)
	if !ok || msg.ReplyTo != nil {
		t.Fatalf("expected valid message with nil reply_to, got %+v, %v", msg, ok)
	}

	event["reply_to"] = "om_question"
	msg, ok = parse(event)
	if !ok || msg.ReplyTo == nil || *msg.ReplyTo != "om_question" {
		t.Fatalf("expected reply_to=om_question, got %+v, %v", msg, ok)
	}

	badCases := [][2]string{
		{"sender_id", "ou_other"},
		{"chat_type", "group"},
		{"sender_type", "bot"},
		{"message_type", "image"},
	}
	for _, bc := range badCases {
		other := make(map[string]any, len(event))
		for k, v := range event {
			other[k] = v
		}
		other[bc[0]] = bc[1]
		if m, ok := parse(other); ok {
			t.Fatalf("expected rejection for %s=%s, got %+v", bc[0], bc[1], m)
		}
	}
}

func TestOnlyAcceptOwnerReplyToThisRun(t *testing.T) {
	makeMsg := func(user, parent, text string) map[string]any {
		return map[string]any{
			"sender":    map[string]any{"id": user, "sender_type": "user"},
			"parent_id": parent,
			"msg_type":  "text",
			"body":      map[string]any{"content": marshalJSONNoEscape(map[string]any{"text": text})},
		}
	}
	data := map[string]any{
		"items": []any{
			makeMsg("other", "current", "项目甲"),
			makeMsg("owner", "previous", "项目乙"),
			makeMsg("owner", "", "无关私信"),
		},
	}
	if text, found, err := extractReply(data, "owner", "current"); err != nil || found || text != "" {
		t.Fatalf("expected no match, got (%q, %v, %v)", text, found, err)
	}
	items := data["items"].([]any)
	data["items"] = append(items, makeMsg("owner", "current", "仓库 A 属于项目丙"))
	text, found, err := extractReply(data, "owner", "current")
	if err != nil || !found || text != "仓库 A 属于项目丙" {
		t.Fatalf("expected match, got (%q, %v, %v)", text, found, err)
	}
}

// ---- Ports of context.rs tests ----

func TestSplitsByStandardMidnightAnd30MinGapWithTodayIndex(t *testing.T) {
	st := openTestStore(t, t.TempDir(), 9)
	defer func() { _ = st.Close() }()

	loc, err := time.LoadLocation("Asia/Shanghai")
	if err != nil {
		t.Fatalf("LoadLocation: %v", err)
	}
	userHash := "user_abc"
	win := int64(30 * 60)

	// 09:00 第一轮 -> 开启今日 #1
	t1 := shanghaiTime(t, 2026, 12, 18, 9, 0)
	act1, err := ResolveFeishuAction(st, userHash, t1, loc, win, nil, "排查 nginx 502")
	if err != nil || act1.Kind != ActionRunTurn {
		t.Fatalf("act1 = %+v, %v", act1, err)
	}
	p1 := act1.TurnPlan
	if p1.DayKey != "2026-12-18" || p1.Segment.Seq != 1 || len(p1.HistoryMessages) != 0 {
		t.Fatalf("unexpected p1: %+v", p1)
	}
	_, a1, err := st.SaveFeishuSegmentTurn(
		p1.SessionID, p1.Segment.ID, "om_u1",
		"排查 nginx 502", "已定位到 upstream 超时。", "", false, t1.Format(time.RFC3339Nano),
	)
	if err != nil {
		t.Fatalf("SaveFeishuSegmentTurn 1: %v", err)
	}
	if err := st.LinkFeishuMessages(p1.SessionID, p1.Segment.ID, &a1, "assistant", []string{"om_b1"}); err != nil {
		t.Fatalf("LinkFeishuMessages: %v", err)
	}

	// 09:29（29分钟内）-> 沿用 #1 并带入上下文
	t2 := shanghaiTime(t, 2026, 12, 18, 9, 29)
	act2, err := ResolveFeishuAction(st, userHash, t2, loc, win, nil, "怎么改配置？")
	if err != nil || act2.Kind != ActionRunTurn {
		t.Fatalf("act2 = %+v, %v", act2, err)
	}
	p2 := act2.TurnPlan
	if p2.Segment.ID != p1.Segment.ID || len(p2.HistoryMessages) != 2 {
		t.Fatalf("expected same segment with 2 messages, got seg=%d msgs=%d", p2.Segment.ID, len(p2.HistoryMessages))
	}
	if strings.Contains(p2.SystemAddon, "今日更早话题索引") {
		t.Fatalf("did not expect today index on first segment")
	}
	if _, _, err := st.SaveFeishuSegmentTurn(
		p2.SessionID, p2.Segment.ID, "om_u2",
		"怎么改配置？", "调大 proxy_read_timeout 即可。", "", false, t2.Format(time.RFC3339Nano),
	); err != nil {
		t.Fatalf("SaveFeishuSegmentTurn 2: %v", err)
	}

	// 10:00（距 09:29 超过 30 分钟）-> 开启 #2，历史清空，但今日索引列出 #1
	t3 := shanghaiTime(t, 2026, 12, 18, 10, 0)
	act3, err := ResolveFeishuAction(st, userHash, t3, loc, win, nil, "查一下天气")
	if err != nil || act3.Kind != ActionRunTurn {
		t.Fatalf("act3 = %+v, %v", act3, err)
	}
	p3 := act3.TurnPlan
	if p3.Segment.Seq != 2 || len(p3.HistoryMessages) != 0 {
		t.Fatalf("expected seq=2 empty history, got seq=%d len=%d", p3.Segment.Seq, len(p3.HistoryMessages))
	}
	if !strings.Contains(p3.SystemAddon, "今日更早话题索引") || !strings.Contains(p3.SystemAddon, "排查 nginx 502") {
		t.Fatalf("expected today index containing #1, got:\n%s", p3.SystemAddon)
	}
	if _, _, err := st.SaveFeishuSegmentTurn(
		p3.SessionID, p3.Segment.ID, "om_u3",
		"查一下天气", "今天晴朗 18 度。", "", false, t3.Format(time.RFC3339Nano),
	); err != nil {
		t.Fatalf("SaveFeishuSegmentTurn 3: %v", err)
	}

	// 23:55 发消息，次日 00:05（虽仅隔 10 分钟但已跨 00:00）-> 必须独立按天切分，且不含昨日目录
	tLate := shanghaiTime(t, 2026, 12, 18, 23, 55)
	actLate, err := ResolveFeishuAction(st, userHash, tLate, loc, win, nil, "睡前记个事")
	if err != nil || actLate.Kind != ActionRunTurn {
		t.Fatalf("actLate = %+v, %v", actLate, err)
	}
	if _, _, err := st.SaveFeishuSegmentTurn(
		actLate.TurnPlan.SessionID, actLate.TurnPlan.Segment.ID, "om_late",
		"睡前记个事", "记好了。", "", false, tLate.Format(time.RFC3339Nano),
	); err != nil {
		t.Fatalf("SaveFeishuSegmentTurn late: %v", err)
	}

	tNext := shanghaiTime(t, 2026, 12, 19, 0, 5)
	actNext, err := ResolveFeishuAction(st, userHash, tNext, loc, win, nil, "早安")
	if err != nil || actNext.Kind != ActionRunTurn {
		t.Fatalf("actNext = %+v, %v", actNext, err)
	}
	pNext := actNext.TurnPlan
	if pNext.DayKey != "2026-12-19" || pNext.Segment.Seq != 1 || len(pNext.HistoryMessages) != 0 {
		t.Fatalf("unexpected pNext: %+v", pNext)
	}
	if strings.Contains(pNext.SystemAddon, "今日更早话题索引") || strings.Contains(pNext.SystemAddon, "睡前记个事") {
		t.Fatalf("next day addon should not include yesterday's index: %s", pNext.SystemAddon)
	}

	// 跨天依然可通过 recall_feishu_history 查回昨日内容
	d := "2026-12-18"
	recalledDay, err := st.RecallFeishuHistory(userHash, "2026-12-19", &d, nil, nil, 10)
	if err != nil || !strings.Contains(recalledDay, "排查 nginx 502") {
		t.Fatalf("recalledDay = %q, %v", recalledDay, err)
	}
	kw := "proxy_read_timeout"
	recalledKw, err := st.RecallFeishuHistory(userHash, "2026-12-19", nil, nil, &kw, 10)
	if err != nil || !strings.Contains(recalledKw, "2026-12-18 #1") {
		t.Fatalf("recalledKw = %q, %v", recalledKw, err)
	}
}

func TestQuoteReplyAndCommandsBridgeContext(t *testing.T) {
	st := openTestStore(t, t.TempDir(), 9)
	defer func() { _ = st.Close() }()

	loc, _ := time.LoadLocation("Asia/Shanghai")
	userHash := "user_xyz"
	win := int64(30 * 60)

	t1 := shanghaiTime(t, 2026, 12, 18, 10, 0)
	act1, err := ResolveFeishuAction(st, userHash, t1, loc, win, nil, "整理日报")
	if err != nil || act1.Kind != ActionRunTurn {
		t.Fatalf("act1: %+v, %v", act1, err)
	}
	p1 := act1.TurnPlan
	_, a1, err := st.SaveFeishuSegmentTurn(
		p1.SessionID, p1.Segment.ID, "om_q1",
		"整理日报", "已整理 3 个仓库，是否继续补齐第 4 个？", "", true, t1.Format(time.RFC3339Nano),
	)
	if err != nil {
		t.Fatalf("SaveFeishuSegmentTurn: %v", err)
	}
	if err := st.LinkFeishuMessages(p1.SessionID, p1.Segment.ID, &a1, "assistant", []string{"om_a1"}); err != nil {
		t.Fatalf("LinkFeishuMessages: %v", err)
	}

	// /topics and /status
	for _, cmd := range []string{"/status", "/topics", "/context"} {
		actStatus, err := ResolveFeishuAction(st, userHash, t1.Add(time.Minute), loc, win, nil, cmd)
		if err != nil || actStatus.Kind != ActionInstantReply || !strings.Contains(actStatus.InstantReply, "整理日报") {
			t.Fatalf("%s failed: %+v, %v", cmd, actStatus, err)
		}
	}

	// /new 强制切段
	t2 := shanghaiTime(t, 2026, 12, 18, 10, 5)
	actNew, err := ResolveFeishuAction(st, userHash, t2, loc, win, nil, "/new")
	if err != nil || actNew.Kind != ActionInstantReply {
		t.Fatalf("/new expected InstantReply, got %+v, %v", actNew, err)
	}

	// 切段后发普通消息 -> 进 #2 且无 #1 正文
	t3 := shanghaiTime(t, 2026, 12, 18, 10, 6)
	act2, err := ResolveFeishuAction(st, userHash, t3, loc, win, nil, "聊点别的")
	if err != nil || act2.Kind != ActionRunTurn {
		t.Fatalf("act2: %+v, %v", act2, err)
	}
	if act2.TurnPlan.Segment.Seq != 2 || len(act2.TurnPlan.HistoryMessages) != 0 {
		t.Fatalf("expected seq=2 empty history, got %+v", act2.TurnPlan)
	}

	// 3 小时后引用 #1 的机器人消息 -> 精准切回 #1 并带回上下文与引用锚点
	t4 := shanghaiTime(t, 2026, 12, 18, 13, 30)
	replyMid := "om_a1"
	actQuote, err := ResolveFeishuAction(st, userHash, t4, loc, win, &replyMid, "继续")
	if err != nil || actQuote.Kind != ActionRunTurn {
		t.Fatalf("actQuote: %+v, %v", actQuote, err)
	}
	pQuote := actQuote.TurnPlan
	if pQuote.Segment.ID != p1.Segment.ID || len(pQuote.HistoryMessages) != 2 {
		t.Fatalf("expected segment %d with 2 msgs, got %d (%d)", p1.Segment.ID, pQuote.Segment.ID, len(pQuote.HistoryMessages))
	}
	if !strings.Contains(pQuote.ModelQuestion, "已整理 3 个仓库") {
		t.Fatalf("expected quoted preview in model question: %q", pQuote.ModelQuestion)
	}

	// 次日引用昨天的消息 -> 留在次日会话新建 #1，同时 parent_messages 继承昨日片段
	tNext := shanghaiTime(t, 2026, 12, 19, 9, 0)
	actCross, err := ResolveFeishuAction(st, userHash, tNext, loc, win, &replyMid, "按昨天这个发一份")
	if err != nil || actCross.Kind != ActionRunTurn {
		t.Fatalf("actCross: %+v, %v", actCross, err)
	}
	pCross := actCross.TurnPlan
	if pCross.DayKey != "2026-12-19" ||
		pCross.Segment.ParentSegmentID == nil ||
		*pCross.Segment.ParentSegmentID != p1.Segment.ID ||
		len(pCross.ParentMessages) != 2 {
		t.Fatalf("unexpected cross-day quote plan: %+v", pCross)
	}
	combined := BuildTurnHistory(pCross)
	if len(combined) != 4 || combined[0].Role != "system" || combined[3].Role != "system" {
		t.Fatalf("unexpected BuildTurnHistory framing: %+v", combined)
	}

	// 跨天 /continue 带指令也能继承上一段
	tCont := shanghaiTime(t, 2026, 12, 20, 9, 0)
	actCont, err := ResolveFeishuAction(st, userHash, tCont, loc, win, nil, "/continue 补发给我")
	if err != nil || actCont.Kind != ActionRunTurn {
		t.Fatalf("actCont: %+v, %v", actCont, err)
	}
	pCont := actCont.TurnPlan
	if pCont.DayKey != "2026-12-20" || pCont.RawQuestion != "补发给我" || len(pCont.ParentMessages) != 2 {
		t.Fatalf("unexpected /continue plan: %+v", pCont)
	}

	// 单独 /continue 返回 InstantReply
	actContOnly, err := ResolveFeishuAction(st, userHash, tCont.Add(time.Minute), loc, win, nil, "/continue")
	if err != nil || actContOnly.Kind != ActionInstantReply || !strings.Contains(actContOnly.InstantReply, "已衔接") {
		t.Fatalf("unexpected standalone /continue: %+v, %v", actContOnly, err)
	}
}

// ---- Port of markdown.rs test ----

func TestPreservesBlocksAndLimitsWireSize(t *testing.T) {
	table := "|仓库|项目|\n|---|---|\n"
	md := fmt.Sprintf(
		"%s\n\n%s%s\n```rust\n%s```",
		strings.Repeat("测试", 3800),
		table,
		strings.Repeat("|甲|乙|\n", 4000),
		strings.Repeat("println!(\"中文\");\n", 2500),
	)
	pages := SplitMarkdown(md)
	if len(pages) <= 4 {
		t.Fatalf("expected > 4 pages, got %d", len(pages))
	}
	for idx, p := range pages {
		if sz := jsonWireSize(p); sz > markdownLimit {
			t.Fatalf("page[%d] wire size %d exceeds limit %d", idx, sz, markdownLimit)
		}
		if strings.Contains(p, "|甲|") && !strings.HasPrefix(p, table) {
			t.Fatalf("page[%d] contains table row without table header prefix", idx)
		}
		if strings.Contains(p, "println!") {
			if !strings.HasPrefix(p, "```rust\n") || !strings.HasSuffix(strings.TrimRight(p, " \t\r\n"), "```") {
				t.Fatalf("page[%d] code block not properly fenced", idx)
			}
		}
	}
	joined := strings.Join(pages, "")
	if got := strings.Count(joined, "println!"); got != 2500 {
		t.Fatalf("println! count = %d, want 2500", got)
	}
	if got := strings.Count(joined, "|甲|"); got != 4000 {
		t.Fatalf("|甲| count = %d, want 4000", got)
	}

	long := strings.Repeat("🚀\"", 12000)
	if got := strings.Join(SplitMarkdown(long), ""); got != long {
		t.Fatalf("long emoji+quote line lost characters during split")
	}
}

// ---- Delivery & Ask end-to-end tests with mock AgentBridge ----

type recordedShellCall struct {
	cmd string
	env map[string]string
}

type mockBridge struct {
	st         *store.Store
	mu         sync.Mutex
	shellCalls []recordedShellCall
	events     []protocol.WsServerEvent
	shellFn    func(ctx context.Context, cmd string, env map[string]string) (bool, string, string)
	turnFn     func(
		ctx context.Context,
		sessionID string,
		history []protocol.ServerChatMessage,
		prompt string,
		systemExtra string,
		recallFn func(date *string, segmentSeq *int64, keyword *string, limit int) (string, error),
		onProgress func(FeishuProgressEvent),
	) (FeishuTurnResult, error)
}

func (m *mockBridge) Store() *store.Store { return m.st }
func (m *mockBridge) RunFeishuTurn(
	ctx context.Context,
	sessionID string,
	history []protocol.ServerChatMessage,
	prompt string,
	systemExtra string,
	recallFn func(date *string, segmentSeq *int64, keyword *string, limit int) (string, error),
	onProgress func(FeishuProgressEvent),
) (FeishuTurnResult, error) {
	if m.turnFn != nil {
		return m.turnFn(ctx, sessionID, history, prompt, systemExtra, recallFn, onProgress)
	}
	return FeishuTurnResult{Answer: "默认回复"}, nil
}
func (m *mockBridge) PublishEvent(ev protocol.WsServerEvent) {
	m.mu.Lock()
	m.events = append(m.events, ev)
	m.mu.Unlock()
}
func (m *mockBridge) MaterializeCliEnv() (map[string]string, error) {
	return map[string]string{"LARK_TEST": "1"}, nil
}
func (m *mockBridge) BuildCliPathEnv() string { return "/fake/bin" }
func (m *mockBridge) RunCliShell(ctx context.Context, cmd string, extraEnv map[string]string) (bool, string, string) {
	m.mu.Lock()
	m.shellCalls = append(m.shellCalls, recordedShellCall{cmd: cmd, env: cloneEnv(extraEnv)})
	m.mu.Unlock()
	if m.shellFn != nil {
		return m.shellFn(ctx, cmd, extraEnv)
	}
	return true, `{"code":0,"data":{}}`, ""
}
func (m *mockBridge) ToolsBinDir() string  { return "/fake/bin" }
func (m *mockBridge) ToolsHomeDir() string { return "/fake/home" }

func TestDeliveryStreamingCardAndDeduplication(t *testing.T) {
	origInit, origUpd := progressInitialDelay, progressUpdateDelay
	progressInitialDelay = 15 * time.Millisecond
	progressUpdateDelay = 15 * time.Millisecond
	defer func() {
		progressInitialDelay = origInit
		progressUpdateDelay = origUpd
	}()

	st := openTestStore(t, t.TempDir(), 5)
	defer func() { _ = st.Close() }()

	var cardCreated, cardUpdated, cardClosed, reactionAdded, reactionDeleted bool
	var mu sync.Mutex
	mb := &mockBridge{
		st: st,
		shellFn: func(_ context.Context, _ string, env map[string]string) (bool, string, string) {
			api := env["SG_API"]
			method := env["SG_METHOD"]
			mu.Lock()
			defer mu.Unlock()
			switch {
			case method == "POST" && strings.HasSuffix(api, "/reactions"):
				reactionAdded = true
				return true, `{"code":0,"data":{"reaction_id":"react_abc=="}}`, ""
			case method == "DELETE" && strings.Contains(api, "/reactions/react_abc=="):
				reactionDeleted = true
				return true, `{"code":0,"data":{}}`, ""
			case method == "POST" && api == "/open-apis/cardkit/v1/cards":
				cardCreated = true
				return true, `{"code":0,"data":{"card_id":"card_123"}}`, ""
			case method == "POST" && strings.HasSuffix(api, "/reply"):
				return true, `{"code":0,"data":{"message_id":"om_card_msg"}}`, ""
			case method == "PUT" && strings.Contains(api, "/cardkit/v1/cards/card_123/elements/answer/content"):
				cardUpdated = true
				return true, `{"code":0,"data":{}}`, ""
			case method == "PATCH" && strings.Contains(api, "/cardkit/v1/cards/card_123/settings"):
				cardClosed = true
				return true, `{"code":0,"data":{}}`, ""
			default:
				return true, `{"code":0,"data":{"message_id":"om_fallback"}}`, ""
			}
		},
		turnFn: func(
			_ context.Context,
			_ string,
			_ []protocol.ServerChatMessage,
			_ string,
			_ string,
			_ func(*string, *int64, *string, int) (string, error),
			onProgress func(FeishuProgressEvent),
		) (FeishuTurnResult, error) {
			onProgress(FeishuProgressEvent{Type: "tool", Name: "server_shell", Status: "running"})
			time.Sleep(45 * time.Millisecond)
			onProgress(FeishuProgressEvent{Type: "tool", Name: "server_shell", Status: "done"})
			onProgress(FeishuProgressEvent{Type: "token", Text: "最终结果"})
			time.Sleep(30 * time.Millisecond)
			return FeishuTurnResult{Answer: "最终结果：一切正常", Reasoning: "检查完成"}, nil
		},
	}

	slots := make(chan struct{}, 4)
	msg := incomingMessage{MessageID: "om_user_100", Content: "帮我检查服务"}
	if err := handleChat(context.Background(), mb, "hash_u1", msg, slots); err != nil {
		t.Fatalf("handleChat failed: %v", err)
	}

	mu.Lock()
	if !cardCreated || !cardUpdated || !cardClosed {
		t.Fatalf("expected streaming card lifecycle (created=%v updated=%v closed=%v)", cardCreated, cardUpdated, cardClosed)
	}
	if !reactionAdded || !reactionDeleted {
		t.Fatalf("expected reaction add+delete (added=%v deleted=%v)", reactionAdded, reactionDeleted)
	}
	mu.Unlock()

	// Verify bot message linked to segment
	link, err := st.LookupFeishuMsgLink("om_card_msg")
	if err != nil || link == nil || link.Role != "assistant" {
		t.Fatalf("expected assistant link for om_card_msg, got %+v, %v", link, err)
	}

	// Duplicate message delivery must be a no-op
	prevCalls := len(mb.shellCalls)
	if err := handleChat(context.Background(), mb, "hash_u1", msg, slots); err != nil {
		t.Fatalf("duplicate handleChat error: %v", err)
	}
	if len(mb.shellCalls) != prevCalls {
		t.Fatalf("duplicate message should not invoke lark-cli again")
	}
}

func TestDeliveryFallbackPostAndText(t *testing.T) {
	st := openTestStore(t, t.TempDir(), 6)
	defer func() { _ = st.Close() }()

	var sentKinds []string
	mb := &mockBridge{
		st: st,
		shellFn: func(_ context.Context, _ string, env map[string]string) (bool, string, string) {
			api := env["SG_API"]
			if strings.HasSuffix(api, "/reply") {
				body, _ := decodeJSONValue(env["SG_BODY"])
				kind := jsonString(body["msg_type"])
				sentKinds = append(sentKinds, kind)
				if kind == "post" {
					return false, `{"code":9999,"ok":false}`, "post failed"
				}
				return true, `{"code":0,"data":{"message_id":"om_text_1"}}`, ""
			}
			return false, `{"code":500,"ok":false}`, "err"
		},
	}

	r := &replyClient{bridge: mb, message: "om_src_1", env: map[string]string{"SG_CLI_PATH": "/fake/bin"}}
	ids, err := r.deliver(context.Background(), "hello fallback", nil)
	if err != nil {
		t.Fatalf("deliver fallback failed: %v", err)
	}
	if len(sentKinds) != 2 || sentKinds[0] != "post" || sentKinds[1] != "text" {
		t.Fatalf("expected post->text fallback, got %v", sentKinds)
	}
	if len(ids) != 1 || ids[0] != "om_text_1" {
		t.Fatalf("unexpected sent ids: %v", ids)
	}
}

func TestAskRoutesBrokerReplyAndReportsJobRun(t *testing.T) {
	t.Setenv("SHIGUANG_FEISHU_OPEN_ID", "ou_owner123")

	st := openTestStore(t, t.TempDir(), 11)
	defer func() { _ = st.Close() }()

	mb := &mockBridge{
		st: st,
		shellFn: func(_ context.Context, cmd string, _ map[string]string) (bool, string, string) {
			if strings.Contains(cmd, "/open-apis/im/v1/messages") {
				return true, `{"code":0,"data":{"message_id":"om_ask_42","chat_id":"oc_chat_1"}}`, ""
			}
			return true, `{"code":0,"data":{}}`, ""
		},
	}

	run := &protocol.JobRunRecord{
		ID:        "run_1",
		JobID:     "job_1",
		JobName:   "每日日报",
		Status:    "running",
		StartedAt: store.NowISO(),
	}

	go func() {
		// Wait until om_ask_42 is registered as pending
		for i := 0; i < 100; i++ {
			if defaultAskBroker.isPending("om_ask_42") {
				defaultAskBroker.deliver("om_ask_42", "仓库 A 属于项目甲")
				return
			}
			time.Sleep(5 * time.Millisecond)
		}
	}()

	ans, err := Ask(context.Background(), mb, run, "仓库 A 属于哪个项目？")
	if err != nil {
		t.Fatalf("Ask failed: %v", err)
	}
	if ans != "仓库 A 属于项目甲" {
		t.Fatalf("Ask answer = %q", ans)
	}
	if defaultAskBroker.isPending("om_ask_42") {
		t.Fatalf("om_ask_42 should be unregistered after Ask returns")
	}
	if len(mb.events) != 2 {
		t.Fatalf("expected 2 JobRunReported events, got %d", len(mb.events))
	}
}

func TestFormatFeishuErrorAndTools(t *testing.T) {
	if !strings.Contains(formatFeishuError(errors.New("尚未同步大模型 API Key")), "API Key") {
		t.Fatal("expected API Key hint")
	}
	if !strings.Contains(formatFeishuError(errors.New("request timed out")), "超时") {
		t.Fatal("expected timeout hint")
	}
	if !strings.Contains(formatFeishuError(errors.New("大模型接口返回 429")), "上游大模型") {
		t.Fatal("expected upstream hint")
	}
	if !strings.Contains(formatFeishuError(errors.New("unknown boom")), "未能生成完整答复") {
		t.Fatal("expected generic hint")
	}
	if ToolStatus("server_shell") != "正在执行服务器命令…" || ToolStatus("other") != "正在调用工具…" {
		t.Fatal("unexpected ToolStatus")
	}
	def := ToolDefinition()
	fn := jsonMap(def["function"])
	if jsonString(fn["name"]) != "ask_feishu" {
		t.Fatalf("unexpected ToolDefinition: %+v", def)
	}
}
