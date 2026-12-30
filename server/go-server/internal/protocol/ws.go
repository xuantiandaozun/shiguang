package protocol

import (
	"encoding/json"
	"sync"
)

// WsServerEvent mirrors Rust's #[serde(tag = "type", rename_all = "snake_case")] enum.
type WsServerEvent struct {
	Type            string            `json:"type"`
	ServerID        string            `json:"server_id,omitempty"`
	LatestRev       *int64            `json:"latest_rev,omitempty"`
	Namespaces      []SyncNamespace   `json:"namespaces,omitempty"`
	SourceDeviceID  string            `json:"source_device_id,omitempty"`
	TaskID          string            `json:"task_id,omitempty"`
	OriginDeviceID  string            `json:"origin_device_id,omitempty"`
	OriginSessionID *int64            `json:"origin_session_id,omitempty"`
	Status          any               `json:"status,omitempty"`
	Summary         string            `json:"summary,omitempty"`
	Kind            string            `json:"kind,omitempty"`
	Text            string            `json:"text,omitempty"`
	Question        string            `json:"question,omitempty"`
	Checkpoint      json.RawMessage   `json:"checkpoint,omitempty"`
	Run             *JobRunRecord     `json:"run,omitempty"`
	SessionID       string            `json:"session_id,omitempty"`
	LastSeq         *uint64           `json:"last_seq,omitempty"`
	ActiveCount     *int              `json:"active_count,omitempty"`
}

func NewWsHello(serverID string, latestRev int64) WsServerEvent {
	return WsServerEvent{Type: "hello", ServerID: serverID, LatestRev: &latestRev}
}

func NewWsSyncDirty(latestRev int64, namespaces []SyncNamespace, sourceDeviceID string) WsServerEvent {
	if namespaces == nil {
		namespaces = []SyncNamespace{}
	}
	return WsServerEvent{
		Type:           "sync_dirty",
		LatestRev:      &latestRev,
		Namespaces:     namespaces,
		SourceDeviceID: sourceDeviceID,
	}
}

func NewWsTaskUpdated(taskID, originDeviceID string, originSessionID int64, status, summary string) WsServerEvent {
	return WsServerEvent{
		Type:            "task_updated",
		TaskID:          taskID,
		OriginDeviceID:  originDeviceID,
		OriginSessionID: &originSessionID,
		Status:          status,
		Summary:         summary,
	}
}

func NewWsTaskStreamDelta(taskID, kind, text string) WsServerEvent {
	return WsServerEvent{
		Type:   "task_stream_delta",
		TaskID: taskID,
		Kind:   kind,
		Text:   text,
	}
}

func NewWsTaskNeedsPeer(taskID, originDeviceID string, originSessionID int64, question string, checkpoint json.RawMessage) WsServerEvent {
	return WsServerEvent{
		Type:            "task_needs_peer",
		TaskID:          taskID,
		OriginDeviceID:  originDeviceID,
		OriginSessionID: &originSessionID,
		Question:        question,
		Checkpoint:      checkpoint,
	}
}

func NewWsJobRunReported(run JobRunRecord) WsServerEvent {
	return WsServerEvent{Type: "job_run_reported", Run: &run}
}

func NewWsCliStatusUpdated(status CliRuntimeStatus) WsServerEvent {
	return WsServerEvent{Type: "cli_status_updated", Status: status}
}

func NewWsChatSessionUpdated(sessionID, status string, lastSeq uint64) WsServerEvent {
	return WsServerEvent{
		Type:      "chat_session_updated",
		SessionID: sessionID,
		Status:    status,
		LastSeq:   &lastSeq,
	}
}

func NewWsBgTasksChanged(activeCount int) WsServerEvent {
	return WsServerEvent{Type: "bg_tasks_changed", ActiveCount: &activeCount}
}

func NewWsPong() WsServerEvent {
	return WsServerEvent{Type: "pong"}
}

type WsClientEvent struct {
	Type string `json:"type"`
}

// EventBus is a non-blocking broadcast channel mirroring tokio::sync::broadcast<WsServerEvent>.
type EventBus struct {
	mu   sync.RWMutex
	subs map[chan WsServerEvent]struct{}
}

func NewEventBus() *EventBus {
	return &EventBus{subs: make(map[chan WsServerEvent]struct{})}
}

func (b *EventBus) Subscribe() (chan WsServerEvent, func()) {
	ch := make(chan WsServerEvent, 128)
	b.mu.Lock()
	b.subs[ch] = struct{}{}
	b.mu.Unlock()
	unsub := func() {
		b.mu.Lock()
		if _, ok := b.subs[ch]; ok {
			delete(b.subs, ch)
			close(ch)
		}
		b.mu.Unlock()
	}
	return ch, unsub
}

func (b *EventBus) Publish(ev WsServerEvent) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	for ch := range b.subs {
		select {
		case ch <- ev:
		default:
			// drop oldest if slow consumer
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
