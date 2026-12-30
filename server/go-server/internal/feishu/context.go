package feishu

import (
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"
	_ "time/tzdata"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

const (
	DefaultHotWindowMins   int64 = 30
	currentSegmentMsgLimit       = 24
	parentSegmentMsgLimit        = 12
)

// FeishuTimezone returns the configured timezone (SHIGUANG_TZ) or Asia/Shanghai by default.
func FeishuTimezone() *time.Location {
	if raw := strings.TrimSpace(os.Getenv("SHIGUANG_TZ")); raw != "" {
		if loc, err := time.LoadLocation(raw); err == nil {
			return loc
		}
	}
	if loc, err := time.LoadLocation("Asia/Shanghai"); err == nil {
		return loc
	}
	return time.FixedZone("Asia/Shanghai", 8*3600)
}

// HotWindowSecs returns the topic continuity hot-window in seconds (SHIGUANG_FEISHU_HOT_WINDOW_MINS).
func HotWindowSecs() int64 {
	if raw := strings.TrimSpace(os.Getenv("SHIGUANG_FEISHU_HOT_WINDOW_MINS")); raw != "" {
		if mins, err := strconv.ParseInt(raw, 10, 64); err == nil && mins >= 1 && mins <= 24*60 {
			return mins * 60
		}
	}
	return DefaultHotWindowMins * 60
}

// DayKeyFor returns YYYY-MM-DD in the given timezone.
func DayKeyFor(now time.Time, loc *time.Location) string {
	return now.In(loc).Format("2006-01-02")
}

// FormatHM formats an RFC3339 timestamp as HH:MM in loc, or "--:--" on parse failure.
func FormatHM(iso string, loc *time.Location) string {
	dt, err := time.Parse(time.RFC3339Nano, iso)
	if err != nil {
		dt, err = time.Parse(time.RFC3339, iso)
		if err != nil {
			return "--:--"
		}
	}
	return dt.In(loc).Format("15:04")
}

// DailySessionID builds the daily Feishu DM session ID for a hashed owner open_id.
func DailySessionID(userHash, dayKey string) string {
	return fmt.Sprintf("feishu_%s_%s", userHash, dayKey)
}

// DailySessionTitle builds the display title for a daily Feishu DM session.
func DailySessionTitle(dayKey string) string {
	return fmt.Sprintf("飞书私信 · %s", dayKey)
}

// FeishuActionKind distinguishes instant slash-command replies from full LLM turns.
type FeishuActionKind int

const (
	ActionInstantReply FeishuActionKind = iota + 1
	ActionRunTurn
)

// FeishuAction is the routing result of ResolveFeishuAction.
type FeishuAction struct {
	Kind         FeishuActionKind
	InstantReply string
	TurnPlan     *FeishuTurnPlan
}

// FeishuTurnPlan holds the resolved daily segment, conversation history, and prompt framing.
type FeishuTurnPlan struct {
	UserHash        string
	DayKey          string
	SessionID       string
	Segment         store.FeishuSegment
	HistoryMessages []protocol.ServerChatMessage
	ParentMessages  []protocol.ServerChatMessage
	SystemAddon     string
	ModelQuestion   string
	RawQuestion     string
}

// BuildTurnHistory constructs the combined chat history for RunFeishuTurn, prepending
// cross-day / continued parent segment messages framed with system markers when present.
func BuildTurnHistory(plan *FeishuTurnPlan) []protocol.ServerChatMessage {
	if plan == nil {
		return nil
	}
	total := len(plan.HistoryMessages)
	if len(plan.ParentMessages) > 0 {
		total += len(plan.ParentMessages) + 2
	}
	out := make([]protocol.ServerChatMessage, 0, total)
	if len(plan.ParentMessages) > 0 {
		out = append(out, protocol.ServerChatMessage{
			Role:    "system",
			Content: "以下是用户明确衔接/引用的更早片段对话记录，仅作为本次续接背景：",
		})
		out = append(out, plan.ParentMessages...)
		out = append(out, protocol.ServerChatMessage{
			Role:    "system",
			Content: "以上为衔接背景，以下为当前话题片段对话：",
		})
	}
	out = append(out, plan.HistoryMessages...)
	return out
}

type commandKind int

const (
	cmdNone commandKind = iota
	cmdNewTopic
	cmdContinue
	cmdStatus
)

func parseCommand(text string) (commandKind, string) {
	trimmed := strings.TrimSpace(text)
	lower := strings.ToLower(trimmed)
	switch lower {
	case "/new", "/reset", "新话题", "开启新话题", "重新开始":
		return cmdNewTopic, ""
	case "/context", "/status", "/topics", "查看上下文":
		return cmdStatus, ""
	case "/continue":
		return cmdContinue, ""
	}
	const contPrefix = "/continue "
	if len(trimmed) >= len(contPrefix) && strings.EqualFold(trimmed[:len(contPrefix)], contPrefix) {
		return cmdContinue, strings.TrimSpace(trimmed[len(contPrefix):])
	}
	return cmdNone, ""
}

func isWithinHotWindow(lastActiveAt string, now time.Time, windowSecs int64) bool {
	last, err := time.Parse(time.RFC3339Nano, lastActiveAt)
	if err != nil {
		last, err = time.Parse(time.RFC3339, lastActiveAt)
		if err != nil {
			return false
		}
	}
	elapsed := now.UTC().Sub(last.UTC())
	return elapsed >= 0 && elapsed <= time.Duration(windowSecs)*time.Second
}

type quotedAnchor struct {
	role    string
	preview string
}

// ResolveFeishuAction routes an incoming owner message by slash command, quote-reply link,
// or daily + hot-window topic segmentation.
func ResolveFeishuAction(
	st *store.Store,
	userHash string,
	now time.Time,
	loc *time.Location,
	windowSecs int64,
	replyTo *string,
	content string,
) (FeishuAction, error) {
	dayKey := DayKeyFor(now, loc)
	sessionID := DailySessionID(userHash, dayKey)
	nowStr := now.UTC().Format(time.RFC3339Nano)
	if err := st.EnsureFeishuSession(sessionID, DailySessionTitle(dayKey), nowStr); err != nil {
		return FeishuAction{}, err
	}

	replyToTrim := ""
	if replyTo != nil {
		replyToTrim = strings.TrimSpace(*replyTo)
	}

	// 1. 显式控制指令（未引用特定消息时生效）
	if replyToTrim == "" {
		kind, trailing := parseCommand(content)
		switch kind {
		case cmdNewTopic:
			if _, err := st.CloseFeishuSegmentsForDay(userHash, dayKey); err != nil {
				return FeishuAction{}, err
			}
			return FeishuAction{
				Kind:         ActionInstantReply,
				InstantReply: "已开启新话题，接下来的消息将从全新上下文开始（如需回顾今日更早内容可直接提及，或引用历史消息回复）。",
			}, nil

		case cmdStatus:
			segs, err := st.ListFeishuSegmentsForDay(userHash, dayKey)
			if err != nil {
				return FeishuAction{}, err
			}
			lines := []string{
				fmt.Sprintf("当前飞书会话：%s（换日：00:00，热窗口：%d 分钟）", dayKey, windowSecs/60),
			}
			if len(segs) == 0 {
				lines = append(lines, "今日暂无历史话题，下一条消息将开启话题 #1。")
			} else {
				last := segs[len(segs)-1]
				active := !last.Closed && isWithinHotWindow(last.LastActiveAt, now, windowSecs)
				if active {
					lines = append(lines, fmt.Sprintf(
						"当前活跃话题：#%d「%s」（%d轮，活跃至 %s）",
						last.Seq,
						displayTitle(&last),
						maxTurns(last.MsgCount),
						FormatHM(last.LastActiveAt, loc),
					))
				} else {
					lines = append(lines, "当前无活跃热窗口话题，下一条消息将自动开启新话题（发 `/continue` 可续接上一个话题）。")
				}
				lines = append(lines, "", "今日话题列表：")
				for i := range segs {
					s := &segs[i]
					mark := "已切分"
					if !s.Closed && isWithinHotWindow(s.LastActiveAt, now, windowSecs) {
						mark = "活跃"
					}
					lines = append(lines, fmt.Sprintf(
						"- #%d (%s~%s, %d轮, %s) %s",
						s.Seq,
						FormatHM(s.StartedAt, loc),
						FormatHM(s.LastActiveAt, loc),
						maxTurns(s.MsgCount),
						mark,
						displayTitle(s),
					))
				}
			}
			lines = append(lines, "", "指令：`/new` 强制开新话题 · `/continue` 续接上一段 · 直接引用历史消息可精准接续对应上下文。")
			return FeishuAction{
				Kind:         ActionInstantReply,
				InstantReply: strings.Join(lines, "\n"),
			}, nil

		case cmdContinue:
			prev, err := st.LatestNonEmptyFeishuSegment(userHash)
			if err != nil {
				return FeishuAction{}, err
			}
			if prev == nil {
				return FeishuAction{
					Kind:         ActionInstantReply,
					InstantReply: "目前还没有可续接的历史话题，直接发送你的需求即可开始。",
				}, nil
			}
			var targetSeg store.FeishuSegment
			if prev.DayKey == dayKey {
				if err := st.ReactivateFeishuSegment(prev.ID, nowStr); err != nil {
					return FeishuAction{}, err
				}
				refreshed, err := st.GetFeishuSegment(prev.ID)
				if err != nil {
					return FeishuAction{}, err
				}
				if refreshed != nil {
					targetSeg = *refreshed
				} else {
					targetSeg = *prev
				}
			} else {
				pid := prev.ID
				created, err := st.CreateFeishuSegment(sessionID, userHash, dayKey, &pid, nowStr)
				if err != nil {
					return FeishuAction{}, err
				}
				targetSeg = created
			}
			if trailing == "" {
				var hint string
				if targetSeg.ParentSegmentID != nil {
					hint = fmt.Sprintf(
						"已衔接 %s 的话题「%s」到今日话题 #%d，请继续发送你的指令。",
						prev.DayKey,
						displayTitle(prev),
						targetSeg.Seq,
					)
				} else {
					hint = fmt.Sprintf(
						"已重新激活今日话题 #%d「%s」，请继续发送你的指令。",
						targetSeg.Seq,
						displayTitle(&targetSeg),
					)
				}
				return FeishuAction{
					Kind:         ActionInstantReply,
					InstantReply: hint,
				}, nil
			}
			return buildTurnPlan(st, userHash, dayKey, sessionID, targetSeg, now, loc, trailing, nil)
		}
	}

	// 2. 飞书引用回复：优先定位被引用消息所属的片段（同天直连 / 跨天继承）
	var anchor *quotedAnchor
	if replyToTrim != "" {
		link, err := st.LookupFeishuMsgLink(replyToTrim)
		if err != nil {
			return FeishuAction{}, err
		}
		if link != nil {
			if link.ContentPreview != nil && *link.ContentPreview != "" {
				anchor = &quotedAnchor{role: link.Role, preview: *link.ContentPreview}
			}
			refSeg, err := st.GetFeishuSegment(link.SegmentID)
			if err != nil {
				return FeishuAction{}, err
			}
			if refSeg != nil {
				var seg store.FeishuSegment
				if refSeg.DayKey == dayKey {
					if err := st.ReactivateFeishuSegment(refSeg.ID, nowStr); err != nil {
						return FeishuAction{}, err
					}
					refreshed, err := st.GetFeishuSegment(refSeg.ID)
					if err != nil {
						return FeishuAction{}, err
					}
					if refreshed != nil {
						seg = *refreshed
					} else {
						seg = *refSeg
					}
				} else {
					// 跨天引用：保持按天归档，同时把被引用片段挂为父上下文
					pid := refSeg.ID
					created, err := st.CreateFeishuSegment(sessionID, userHash, dayKey, &pid, nowStr)
					if err != nil {
						return FeishuAction{}, err
					}
					seg = created
				}
				return buildTurnPlan(st, userHash, dayKey, sessionID, seg, now, loc, content, anchor)
			}
		}
	}

	// 3. 普通消息：按当天 + 30 分钟热窗口决定沿用或新建片段
	latest, err := st.LatestFeishuSegmentForDay(userHash, dayKey)
	if err != nil {
		return FeishuAction{}, err
	}
	var seg store.FeishuSegment
	if latest != nil && !latest.Closed && isWithinHotWindow(latest.LastActiveAt, now, windowSecs) {
		seg = *latest
	} else {
		created, err := st.CreateFeishuSegment(sessionID, userHash, dayKey, nil, nowStr)
		if err != nil {
			return FeishuAction{}, err
		}
		seg = created
	}

	return buildTurnPlan(st, userHash, dayKey, sessionID, seg, now, loc, content, anchor)
}

func buildTurnPlan(
	st *store.Store,
	userHash string,
	dayKey string,
	sessionID string,
	segment store.FeishuSegment,
	now time.Time,
	loc *time.Location,
	question string,
	anchor *quotedAnchor,
) (FeishuAction, error) {
	historyMessages, err := st.LoadSegmentMessages(segment.ID, currentSegmentMsgLimit)
	if err != nil {
		return FeishuAction{}, err
	}
	var parentMessages []protocol.ServerChatMessage
	if segment.ParentSegmentID != nil {
		parentMessages, err = st.LoadSegmentMessages(*segment.ParentSegmentID, parentSegmentMsgLimit)
		if err != nil {
			return FeishuAction{}, err
		}
	}

	// 仅注入【今天】的其他更早话题目录（不含当前片段自身）；更早日期由 recall_feishu_history 工具按需查
	todaySegments, err := st.ListFeishuSegmentsForDay(userHash, dayKey)
	if err != nil {
		return FeishuAction{}, err
	}
	var otherToday []store.FeishuSegment
	for _, s := range todaySegments {
		if s.ID != segment.ID && s.MsgCount > 0 {
			otherToday = append(otherToday, s)
		}
	}

	localNow := now.In(loc)
	var b strings.Builder
	fmt.Fprintf(&b,
		"\n【飞书私信上下文规则】\n当前时间：%s（%s，今日会话 %s · 话题 #%d）。\n"+
			"- 本次对话默认只在当前话题片段内保持上下文，避免与更早无关任务串台。\n"+
			"- 若用户提及今天更早的话题、昨天或更早日期的飞书记录，请先调用 `recall_feishu_history` 查阅对应记录后再回答，切勿凭空猜测。\n",
		localNow.Format("2006-01-02 15:04"),
		loc.String(),
		dayKey,
		segment.Seq,
	)

	if len(otherToday) > 0 {
		b.WriteString("\n【今日更早话题索引（默认与当前无关，仅当用户明确指代/要求续接时再调用 `recall_feishu_history` 查看详情）】\n")
		for i := range otherToday {
			s := &otherToday[i]
			sum := s.Summary
			if sum == "" {
				sum = "（无摘要）"
			}
			fmt.Fprintf(&b,
				"- #%d (%s~%s, %d轮) 主题：%s | 摘要：%s\n",
				s.Seq,
				FormatHM(s.StartedAt, loc),
				FormatHM(s.LastActiveAt, loc),
				maxTurns(s.MsgCount),
				displayTitle(s),
				sum,
			)
		}
	}

	modelQuestion := question
	if anchor != nil {
		who := "我之前的消息"
		if anchor.role == "assistant" {
			who = "你之前的回复"
		}
		modelQuestion = fmt.Sprintf("（用户引用了%s：「%s」）\n%s", who, anchor.preview, question)
	}

	return FeishuAction{
		Kind: ActionRunTurn,
		TurnPlan: &FeishuTurnPlan{
			UserHash:        userHash,
			DayKey:          dayKey,
			SessionID:       sessionID,
			Segment:         segment,
			HistoryMessages: historyMessages,
			ParentMessages:  parentMessages,
			SystemAddon:     b.String(),
			ModelQuestion:   modelQuestion,
			RawQuestion:     question,
		},
	}, nil
}

func maxTurns(msgCount int64) int64 {
	t := msgCount / 2
	if t < 1 {
		return 1
	}
	return t
}

func displayTitle(seg *store.FeishuSegment) string {
	if strings.TrimSpace(seg.Title) == "" {
		return "未命名话题"
	}
	return seg.Title
}
