package chatqueue

import (
	"context"
	"fmt"
	"sort"
	"strings"
	"sync"
	"unicode/utf8"

	"github.com/google/uuid"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

const (
	EventPrefix         = "【后台通知】"
	maxAutoTurns        = 12
	maxSessionEvents    = 512
	maxBgInvestigations = 40
	SSHFastWaitMs       = 8000
	ShellFastWaitMs     = 8000
)

type WaitInterrupt int

const (
	WaitUserMessage WaitInterrupt = iota + 1
	WaitDetached
)

type RemoteTaskProvider interface {
	ListTasks() []protocol.RemoteExecTask
	ListRunningTasks() []protocol.RemoteExecTask
	CancelTask(taskID string) (bool, error)
	GetTaskOutput(taskID string, offset *uint64, limit uint64) (protocol.RemoteExecTaskOutputResponse, error)
}

type LiveBlock struct {
	Kind   string `json:"kind"` // "thinking" | "tool" | "markdown"
	Text   string `json:"text,omitempty"`
	Name   string `json:"name,omitempty"`
	Status string `json:"status,omitempty"`
	Detail string `json:"detail,omitempty"`
}

type QueuedUserItem struct {
	ID        string `json:"id"`
	Content   string `json:"content"`
	CreatedAt string `json:"created_at"`
}

type ActiveBgTaskItem struct {
	ID            string  `json:"id"`
	Kind          string  `json:"kind"` // "remote" | "investigation" | "shell"
	SessionID     string  `json:"session_id"`
	Title         string  `json:"title"`
	Status        string  `json:"status"` // "running" | "succeeded" | "failed" | "cancelled" | "timeout"
	StepSummary   string  `json:"step_summary"`
	StartedAt     string  `json:"started_at"`
	FinishedAt    *string `json:"finished_at"`
	OutputPreview string  `json:"output_preview"`
}

type BgTaskDetail struct {
	Task   ActiveBgTaskItem `json:"task"`
	Blocks []LiveBlock      `json:"blocks"`
	Output string           `json:"output"`
}

type SessionEventEnvelope struct {
	Seq   uint64         `json:"seq"`
	Event map[string]any `json:"event"`
}

type ChatSessionStateSnapshot struct {
	SessionID      string             `json:"session_id"`
	Running        bool               `json:"running"`
	LastSeq        uint64             `json:"last_seq"`
	ActiveBlocks   []LiveBlock        `json:"active_blocks"`
	QueuedMessages []QueuedUserItem   `json:"queued_messages"`
	BgTasks        []ActiveBgTaskItem `json:"bg_tasks"`
}

type PendingChatItem struct {
	ID            string
	Content       string
	Event         bool
	ModelOverride string
	CreatedAt     string
}

type SubmitOutcome struct {
	Started  bool
	Ctx      context.Context
	Cancel   context.CancelFunc
	Cursor   uint64
	QueueID  string
	Queued   []QueuedUserItem
}

type sessionSlot struct {
	running      bool
	cancel       context.CancelFunc
	detachSeq    uint64
	userTurnSeq  uint64
	autoStreak   int
	pending      []PendingChatItem
	lastSeq      uint64
	events       []SessionEventEnvelope
	activeBlocks []LiveBlock
	subs         map[chan SessionEventEnvelope]struct{}
	userWake     chan struct{}
	detachWake   chan struct{}
}

func newSessionSlot() *sessionSlot {
	return &sessionSlot{
		subs:       make(map[chan SessionEventEnvelope]struct{}),
		userWake:   make(chan struct{}),
		detachWake: make(chan struct{}),
	}
}

func (s *sessionSlot) notifyUser() {
	close(s.userWake)
	s.userWake = make(chan struct{})
}

func (s *sessionSlot) notifyDetach() {
	close(s.detachWake)
	s.detachWake = make(chan struct{})
}

func (s *sessionSlot) queuedUserItems() []QueuedUserItem {
	out := make([]QueuedUserItem, 0)
	for _, p := range s.pending {
		if !p.Event {
			out = append(out, QueuedUserItem{ID: p.ID, Content: p.Content, CreatedAt: p.CreatedAt})
		}
	}
	return out
}

func (s *sessionSlot) pushEvent(ev map[string]any) SessionEventEnvelope {
	s.lastSeq++
	applyEventToBlocks(&s.activeBlocks, ev)
	env := SessionEventEnvelope{Seq: s.lastSeq, Event: ev}
	s.events = append(s.events, env)
	if len(s.events) > maxSessionEvents {
		s.events = append([]SessionEventEnvelope(nil), s.events[len(s.events)-maxSessionEvents:]...)
	}
	for ch := range s.subs {
		select {
		case ch <- env:
		default:
			select {
			case <-ch:
			default:
			}
			select {
			case ch <- env:
			default:
			}
		}
	}
	return env
}

type bgInvestigationRecord struct {
	item   ActiveBgTaskItem
	blocks []LiveBlock
	cancel context.CancelFunc
}

type Queue struct {
	mu       sync.Mutex
	sessions map[string]*sessionSlot
	bgMu     sync.Mutex
	bgTasks  map[string]*bgInvestigationRecord
	bgOrder  []string
	wsBus    *protocol.EventBus
}

func New(wsBus *protocol.EventBus) *Queue {
	return &Queue{
		sessions: make(map[string]*sessionSlot),
		bgTasks:  make(map[string]*bgInvestigationRecord),
		wsBus:    wsBus,
	}
}

func (q *Queue) getOrCreateLocked(sessionID string) *sessionSlot {
	s, ok := q.sessions[sessionID]
	if !ok {
		s = newSessionSlot()
		q.sessions[sessionID] = s
	}
	return s
}

func (q *Queue) IsRunning(sessionID string) bool {
	q.mu.Lock()
	defer q.mu.Unlock()
	s, ok := q.sessions[sessionID]
	return ok && s.running
}

func (q *Queue) SubmitUser(sessionID, content, modelOverride string) SubmitOutcome {
	q.mu.Lock()
	defer q.mu.Unlock()
	slot := q.getOrCreateLocked(sessionID)
	slot.autoStreak = 0
	slot.userTurnSeq++
	if slot.running {
		qid := "q_" + strings.ReplaceAll(uuid.NewString(), "-", "")
		slot.pending = append(slot.pending, PendingChatItem{
			ID:            qid,
			Content:       content,
			Event:         false,
			ModelOverride: modelOverride,
			CreatedAt:     store.NowISO(),
		})
		queued := slot.queuedUserItems()
		env := slot.pushEvent(map[string]any{
			"type":   "queued_updated",
			"queued": queued,
		})
		slot.notifyUser()
		return SubmitOutcome{
			Started: false,
			QueueID: qid,
			Queued:  queued,
			Cursor:  env.Seq,
		}
	}
	slot.running = true
	ctx, cancel := context.WithCancel(context.Background())
	slot.cancel = cancel
	slot.activeBlocks = nil
	return SubmitOutcome{
		Started: true,
		Ctx:     ctx,
		Cancel:  cancel,
		Cursor:  slot.lastSeq,
	}
}

func (q *Queue) EnqueueBgEvent(sessionID, text string) (context.Context, context.CancelFunc, *PendingChatItem) {
	q.mu.Lock()
	defer q.mu.Unlock()
	slot := q.getOrCreateLocked(sessionID)
	if slot.autoStreak >= maxAutoTurns {
		return nil, nil, nil
	}
	slot.autoStreak++
	item := PendingChatItem{
		ID:        "ev_" + strings.ReplaceAll(uuid.NewString(), "-", ""),
		Content:   EventPrefix + text,
		Event:     true,
		CreatedAt: store.NowISO(),
	}
	if slot.running {
		slot.pending = append(slot.pending, item)
		return nil, nil, nil
	}
	slot.running = true
	ctx, cancel := context.WithCancel(context.Background())
	slot.cancel = cancel
	slot.activeBlocks = nil
	return ctx, cancel, &item
}

func (q *Queue) TakePending(sessionID string) []PendingChatItem {
	q.mu.Lock()
	defer q.mu.Unlock()
	slot, ok := q.sessions[sessionID]
	if !ok || len(slot.pending) == 0 {
		return nil
	}
	items := slot.pending
	slot.pending = nil
	merged := coalescePending(items)
	queued := slot.queuedUserItems()
	slot.pushEvent(map[string]any{
		"type":   "queued_updated",
		"queued": queued,
	})
	return merged
}

func (q *Queue) NextOrIdle(sessionID string) (context.Context, context.CancelFunc, []PendingChatItem) {
	q.mu.Lock()
	slot, ok := q.sessions[sessionID]
	if !ok {
		q.mu.Unlock()
		return nil, nil, nil
	}
	if len(slot.pending) > 0 {
		items := slot.pending
		slot.pending = nil
		merged := coalescePending(items)
		queued := slot.queuedUserItems()
		slot.pushEvent(map[string]any{
			"type":   "queued_updated",
			"queued": queued,
		})
		ctx, cancel := context.WithCancel(context.Background())
		slot.cancel = cancel
		slot.activeBlocks = nil
		q.mu.Unlock()
		return ctx, cancel, merged
	}
	slot.running = false
	slot.cancel = nil
	slot.activeBlocks = nil
	lastSeq := slot.lastSeq
	q.mu.Unlock()
	if q.wsBus != nil {
		q.wsBus.Publish(protocol.NewWsChatSessionUpdated(sessionID, "idle", lastSeq))
	}
	return nil, nil, nil
}

func (q *Queue) Release(sessionID string) {
	q.mu.Lock()
	slot, ok := q.sessions[sessionID]
	if !ok {
		q.mu.Unlock()
		return
	}
	slot.running = false
	slot.cancel = nil
	slot.activeBlocks = nil
	lastSeq := slot.lastSeq
	q.mu.Unlock()
	if q.wsBus != nil {
		q.wsBus.Publish(protocol.NewWsChatSessionUpdated(sessionID, "idle", lastSeq))
	}
}

func (q *Queue) StopSession(sessionID string) bool {
	q.mu.Lock()
	defer q.mu.Unlock()
	slot, ok := q.sessions[sessionID]
	if !ok {
		return false
	}
	hadRunning := slot.running
	if slot.cancel != nil {
		slot.cancel()
	}
	if len(slot.pending) > 0 {
		slot.pending = nil
		slot.pushEvent(map[string]any{
			"type":   "queued_updated",
			"queued": []QueuedUserItem{},
		})
	}
	return hadRunning
}

func (q *Queue) DetachSeq(sessionID string) uint64 {
	q.mu.Lock()
	defer q.mu.Unlock()
	if s, ok := q.sessions[sessionID]; ok {
		return s.detachSeq
	}
	return 0
}

func (q *Queue) RequestDetach(sessionID string) bool {
	q.mu.Lock()
	defer q.mu.Unlock()
	slot, ok := q.sessions[sessionID]
	if !ok || !slot.running {
		return false
	}
	slot.detachSeq++
	slot.notifyDetach()
	return true
}

func (q *Queue) HasPendingUser(sessionID string) bool {
	q.mu.Lock()
	defer q.mu.Unlock()
	s, ok := q.sessions[sessionID]
	if !ok {
		return false
	}
	for _, p := range s.pending {
		if !p.Event {
			return true
		}
	}
	return false
}

func (q *Queue) WaitInterrupted(ctx context.Context, sessionID string, detachBase uint64) (WaitInterrupt, bool) {
	for {
		q.mu.Lock()
		slot := q.getOrCreateLocked(sessionID)
		for _, p := range slot.pending {
			if !p.Event {
				q.mu.Unlock()
				return WaitUserMessage, true
			}
		}
		if slot.detachSeq != detachBase {
			q.mu.Unlock()
			return WaitDetached, true
		}
		uw := slot.userWake
		dw := slot.detachWake
		q.mu.Unlock()

		select {
		case <-ctx.Done():
			return 0, false
		case <-uw:
		case <-dw:
		}
	}
}

func (q *Queue) Emit(sessionID string, event map[string]any) uint64 {
	evType, _ := event["type"].(string)
	q.mu.Lock()
	slot := q.getOrCreateLocked(sessionID)
	env := slot.pushEvent(event)
	running := slot.running
	q.mu.Unlock()

	switch evType {
	case "turn_started", "queued_absorbed", "turn_checkpoint", "detached_to_bg", "done", "cancelled", "error":
		if q.wsBus != nil {
			st := "idle"
			if running {
				st = "running"
			}
			q.wsBus.Publish(protocol.NewWsChatSessionUpdated(sessionID, st, env.Seq))
		}
	}
	return env.Seq
}

func (q *Queue) Subscribe(sessionID string, afterSeq uint64) ([]SessionEventEnvelope, chan SessionEventEnvelope, func()) {
	ch := make(chan SessionEventEnvelope, 256)
	q.mu.Lock()
	slot := q.getOrCreateLocked(sessionID)
	backlog := make([]SessionEventEnvelope, 0)
	for _, e := range slot.events {
		if e.Seq > afterSeq {
			backlog = append(backlog, e)
		}
	}
	slot.subs[ch] = struct{}{}
	q.mu.Unlock()

	unsub := func() {
		q.mu.Lock()
		if s, ok := q.sessions[sessionID]; ok {
			if _, exists := s.subs[ch]; exists {
				delete(s.subs, ch)
				close(ch)
			}
		}
		q.mu.Unlock()
	}
	return backlog, ch, unsub
}

func (q *Queue) Snapshot(sessionID string, ssh RemoteTaskProvider) ChatSessionStateSnapshot {
	q.mu.Lock()
	var running bool
	var lastSeq uint64
	activeBlocks := make([]LiveBlock, 0)
	queued := make([]QueuedUserItem, 0)
	if s, ok := q.sessions[sessionID]; ok {
		running = s.running
		lastSeq = s.lastSeq
		activeBlocks = append(activeBlocks, s.activeBlocks...)
		queued = s.queuedUserItems()
	}
	q.mu.Unlock()

	return ChatSessionStateSnapshot{
		SessionID:      sessionID,
		Running:        running,
		LastSeq:        lastSeq,
		ActiveBlocks:   activeBlocks,
		QueuedMessages: queued,
		BgTasks:        q.ListBgTasks(ssh, sessionID),
	}
}

func (q *Queue) ActiveBlocksClone(sessionID string) []LiveBlock {
	q.mu.Lock()
	defer q.mu.Unlock()
	s, ok := q.sessions[sessionID]
	if !ok {
		return []LiveBlock{}
	}
	out := make([]LiveBlock, len(s.activeBlocks))
	copy(out, s.activeBlocks)
	return out
}

// ---- Background investigations & shell tasks ----

func (q *Queue) trimBgLocked() {
	for len(q.bgOrder) > maxBgInvestigations {
		idx := -1
		for i, tid := range q.bgOrder {
			rec, ok := q.bgTasks[tid]
			if !ok || rec.item.Status != "running" {
				idx = i
				break
			}
		}
		if idx < 0 {
			break
		}
		oldID := q.bgOrder[idx]
		q.bgOrder = append(q.bgOrder[:idx], q.bgOrder[idx+1:]...)
		delete(q.bgTasks, oldID)
	}
}

func (q *Queue) RegisterBgInvestigation(sessionID, title, stepSummary string, initialBlocks []LiveBlock, ssh RemoteTaskProvider) (string, context.Context, context.CancelFunc) {
	id := "bgi_" + strings.ReplaceAll(uuid.NewString(), "-", "")
	ctx, cancel := context.WithCancel(context.Background())
	blocks := make([]LiveBlock, len(initialBlocks))
	copy(blocks, initialBlocks)
	q.bgMu.Lock()
	q.bgTasks[id] = &bgInvestigationRecord{
		item: ActiveBgTaskItem{
			ID:          id,
			Kind:        "investigation",
			SessionID:   sessionID,
			Title:       title,
			Status:      "running",
			StepSummary: stepSummary,
			StartedAt:   store.NowISO(),
		},
		blocks: blocks,
		cancel: cancel,
	}
	q.bgOrder = append(q.bgOrder, id)
	q.trimBgLocked()
	q.bgMu.Unlock()
	q.BroadcastBgChanged(ssh)
	return id, ctx, cancel
}

func (q *Queue) UpdateBgInvestigationEvent(taskID string, stepSummary *string, ev map[string]any) {
	q.bgMu.Lock()
	defer q.bgMu.Unlock()
	rec, ok := q.bgTasks[taskID]
	if !ok {
		return
	}
	if stepSummary != nil {
		rec.item.StepSummary = *stepSummary
	}
	if ev != nil {
		applyEventToBlocks(&rec.blocks, ev)
	}
}

func (q *Queue) RegisterBgShell(sessionID, commandPreview string, ssh RemoteTaskProvider) (string, context.Context, context.CancelFunc) {
	id := "sh_" + strings.ReplaceAll(uuid.NewString(), "-", "")
	ctx, cancel := context.WithCancel(context.Background())
	q.bgMu.Lock()
	q.bgTasks[id] = &bgInvestigationRecord{
		item: ActiveBgTaskItem{
			ID:          id,
			Kind:        "shell",
			SessionID:   sessionID,
			Title:       commandPreview,
			Status:      "running",
			StepSummary: "服务端脚本/命令后台执行中…",
			StartedAt:   store.NowISO(),
		},
		blocks: []LiveBlock{},
		cancel: cancel,
	}
	q.bgOrder = append(q.bgOrder, id)
	q.trimBgLocked()
	q.bgMu.Unlock()
	q.BroadcastBgChanged(ssh)
	return id, ctx, cancel
}

func (q *Queue) UpdateBgShellOutput(taskID, chunk string) {
	q.bgMu.Lock()
	defer q.bgMu.Unlock()
	rec, ok := q.bgTasks[taskID]
	if !ok {
		return
	}
	rec.item.OutputPreview += chunk
	const maxKeep = 32 * 1024
	if len(rec.item.OutputPreview) > maxKeep {
		s := rec.item.OutputPreview[len(rec.item.OutputPreview)-maxKeep:]
		for len(s) > 0 && !utf8.RuneStart(s[0]) {
			s = s[1:]
		}
		rec.item.OutputPreview = s
	}
	rec.item.StepSummary = fmt.Sprintf("服务端脚本运行中 · 已输出 %d B", len(rec.item.OutputPreview))
}

func (q *Queue) FinishBgInvestigation(taskID, status, stepSummary, outputPreview string, ssh RemoteTaskProvider) {
	now := store.NowISO()
	q.bgMu.Lock()
	if rec, ok := q.bgTasks[taskID]; ok {
		rec.item.Status = status
		rec.item.StepSummary = stepSummary
		if outputPreview != "" {
			rec.item.OutputPreview = truncateRunes(outputPreview, 8000)
		}
		rec.item.FinishedAt = &now
	}
	q.bgMu.Unlock()
	q.BroadcastBgChanged(ssh)
}

func (q *Queue) CancelAllBgTasks(ssh RemoteTaskProvider, sessionID string) []string {
	var stopped []string
	now := store.NowISO()
	q.bgMu.Lock()
	for _, rec := range q.bgTasks {
		if rec.item.Status != "running" {
			continue
		}
		if sessionID != "" && rec.item.SessionID != "" && rec.item.SessionID != sessionID {
			continue
		}
		if rec.cancel != nil {
			rec.cancel()
		}
		rec.item.Status = "cancelled"
		rec.item.StepSummary = "已停止"
		rec.item.FinishedAt = &now
		stopped = append(stopped, fmt.Sprintf("%s（%s）", rec.item.ID, rec.item.Title))
	}
	q.bgMu.Unlock()

	if ssh != nil {
		for _, rt := range ssh.ListRunningTasks() {
			if ok, _ := ssh.CancelTask(rt.ID); ok {
				stopped = append(stopped, fmt.Sprintf("%s（%s · %s）", rt.ID, rt.ServerName, truncateRunes(rt.Command, 40)))
			}
		}
	}
	if len(stopped) > 0 {
		q.BroadcastBgChanged(ssh)
	}
	return stopped
}

func (q *Queue) CancelBgTask(taskID string, ssh RemoteTaskProvider) bool {
	if strings.HasPrefix(taskID, "rt_") {
		if ssh == nil {
			return false
		}
		ok, _ := ssh.CancelTask(taskID)
		if ok {
			q.BroadcastBgChanged(ssh)
		}
		return ok
	}
	now := store.NowISO()
	q.bgMu.Lock()
	cancelled := false
	if rec, ok := q.bgTasks[taskID]; ok && rec.item.Status == "running" {
		if rec.cancel != nil {
			rec.cancel()
		}
		rec.item.Status = "cancelled"
		rec.item.StepSummary = "已手动停止"
		rec.item.FinishedAt = &now
		cancelled = true
	}
	q.bgMu.Unlock()
	if cancelled {
		q.BroadcastBgChanged(ssh)
	}
	return cancelled
}

func (q *Queue) ListBgTasks(ssh RemoteTaskProvider, sessionFilter string) []ActiveBgTaskItem {
	out := make([]ActiveBgTaskItem, 0)
	q.bgMu.Lock()
	for i := len(q.bgOrder) - 1; i >= 0; i-- {
		if rec, ok := q.bgTasks[q.bgOrder[i]]; ok {
			if sessionFilter != "" && rec.item.SessionID != sessionFilter && rec.item.Status != "running" {
				continue
			}
			out = append(out, rec.item)
		}
	}
	q.bgMu.Unlock()

	if ssh != nil {
		tasks := ssh.ListTasks()
		if len(tasks) > 20 {
			tasks = tasks[:20]
		}
		for _, rt := range tasks {
			if rt.Status != "running" && sessionFilter != "" {
				continue
			}
			var step string
			if rt.Status == "running" {
				step = fmt.Sprintf("远程执行中 · 已输出 %d B", rt.OutputBytes)
			} else if rt.Error != nil {
				step = truncateRunes(*rt.Error, 80)
			} else {
				code := int32(0)
				if rt.ExitCode != nil {
					code = *rt.ExitCode
				}
				step = fmt.Sprintf("结束 (exit=%d)", code)
			}
			out = append(out, ActiveBgTaskItem{
				ID:          rt.ID,
				Kind:        "remote",
				Title:       fmt.Sprintf("%s · %s", rt.ServerName, truncateRunes(rt.Command, 60)),
				Status:      rt.Status,
				StepSummary: step,
				StartedAt:   rt.StartedAt,
				FinishedAt:  rt.FinishedAt,
			})
		}
	}

	sort.SliceStable(out, func(i, j int) bool {
		ai := out[i].Status == "running"
		aj := out[j].Status == "running"
		if ai != aj {
			return ai
		}
		return out[i].StartedAt > out[j].StartedAt
	})
	return out
}

func (q *Queue) GetBgTaskDetail(taskID string, ssh RemoteTaskProvider) *BgTaskDetail {
	if strings.HasPrefix(taskID, "rt_") {
		if ssh == nil {
			return nil
		}
		res, err := ssh.GetTaskOutput(taskID, nil, 32*1024)
		if err != nil {
			return nil
		}
		rt := res.Task
		var step string
		if rt.Status == "running" {
			step = fmt.Sprintf("远程执行中 · 已输出 %d B", rt.OutputBytes)
		} else {
			code := int32(0)
			if rt.ExitCode != nil {
				code = *rt.ExitCode
			}
			step = fmt.Sprintf("结束 (exit=%d)", code)
		}
		return &BgTaskDetail{
			Task: ActiveBgTaskItem{
				ID:            rt.ID,
				Kind:          "remote",
				Title:         fmt.Sprintf("%s · %s", rt.ServerName, truncateRunes(rt.Command, 80)),
				Status:        rt.Status,
				StepSummary:   step,
				StartedAt:     rt.StartedAt,
				FinishedAt:    rt.FinishedAt,
				OutputPreview: truncateRunes(res.Output, 400),
			},
			Blocks: []LiveBlock{},
			Output: res.Output,
		}
	}
	q.bgMu.Lock()
	defer q.bgMu.Unlock()
	rec, ok := q.bgTasks[taskID]
	if !ok {
		return nil
	}
	blocks := make([]LiveBlock, len(rec.blocks))
	copy(blocks, rec.blocks)
	return &BgTaskDetail{
		Task:   rec.item,
		Blocks: blocks,
		Output: rec.item.OutputPreview,
	}
}

func (q *Queue) RunningBgLabels(ssh RemoteTaskProvider) []string {
	var labels []string
	q.bgMu.Lock()
	for _, rec := range q.bgTasks {
		if rec.item.Status == "running" {
			kindCN := "后台排查"
			if rec.item.Kind == "shell" {
				kindCN = "服务端脚本"
			}
			labels = append(labels, fmt.Sprintf("%s %s「%s」（%s）", kindCN, rec.item.ID, rec.item.Title, rec.item.StepSummary))
		}
	}
	q.bgMu.Unlock()
	if ssh != nil {
		for _, rt := range ssh.ListRunningTasks() {
			labels = append(labels, fmt.Sprintf("远程命令 %s「%s · %s」", rt.ID, rt.ServerName, truncateRunes(rt.Command, 40)))
		}
	}
	return labels
}

func (q *Queue) ActiveBgCount(ssh RemoteTaskProvider) int {
	q.bgMu.Lock()
	inv := 0
	for _, rec := range q.bgTasks {
		if rec.item.Status == "running" {
			inv++
		}
	}
	q.bgMu.Unlock()
	if ssh != nil {
		inv += len(ssh.ListRunningTasks())
	}
	return inv
}

func (q *Queue) BroadcastBgChanged(ssh RemoteTaskProvider) {
	if q.wsBus != nil {
		q.wsBus.Publish(protocol.NewWsBgTasksChanged(q.ActiveBgCount(ssh)))
	}
}

func coalescePending(items []PendingChatItem) []PendingChatItem {
	var users, events []PendingChatItem
	for _, it := range items {
		if it.Event {
			events = append(events, it)
		} else {
			users = append(users, it)
		}
	}
	if len(events) <= 1 {
		return append(users, events...)
	}
	var b strings.Builder
	fmt.Fprintf(&b, "以下 %d 个后台任务已结束（已合并为一次通知，请结合当前对话统一回复）：", len(events))
	for i, ev := range events {
		clean := strings.TrimSpace(strings.TrimPrefix(ev.Content, EventPrefix))
		fmt.Fprintf(&b, "\n\n[%d]\n%s", i+1, clean)
	}
	users = append(users, PendingChatItem{
		ID:        "ev_" + strings.ReplaceAll(uuid.NewString(), "-", ""),
		Content:   EventPrefix + b.String(),
		Event:     true,
		CreatedAt: store.NowISO(),
	})
	return users
}

func applyEventToBlocks(blocks *[]LiveBlock, ev map[string]any) {
	kind, _ := ev["type"].(string)
	switch kind {
	case "reasoning":
		text, _ := ev["text"].(string)
		if text == "" {
			return
		}
		if n := len(*blocks); n > 0 && (*blocks)[n-1].Kind == "thinking" {
			(*blocks)[n-1].Text += text
		} else {
			*blocks = append(*blocks, LiveBlock{Kind: "thinking", Text: text})
		}
	case "tool":
		name, _ := ev["name"].(string)
		status, _ := ev["status"].(string)
		if status == "" {
			status = "running"
		}
		detail, _ := ev["preview"].(string)
		if detail == "" {
			detail, _ = ev["summary"].(string)
		}
		if detail == "" {
			detail, _ = ev["output"].(string)
		}
		if status == "done" {
			for i := len(*blocks) - 1; i >= 0; i-- {
				b := &(*blocks)[i]
				if b.Kind == "tool" && b.Name == name && b.Status != "done" {
					b.Status = "done"
					if detail != "" {
						b.Detail = detail
					}
					return
				}
			}
		}
		*blocks = append(*blocks, LiveBlock{Kind: "tool", Name: name, Status: status, Detail: detail})
	case "token":
		text, _ := ev["text"].(string)
		if text == "" {
			return
		}
		if n := len(*blocks); n > 0 && (*blocks)[n-1].Kind == "markdown" {
			(*blocks)[n-1].Text += text
		} else {
			*blocks = append(*blocks, LiveBlock{Kind: "markdown", Text: text})
		}
	case "turn_started", "turn_checkpoint", "detached_to_bg", "done", "cancelled", "error":
		*blocks = nil
	}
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
