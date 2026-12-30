package chatqueue

import (
	"context"
	"strings"
	"testing"
	"time"

	"shiguang-server/internal/protocol"
)

func TestQueueSerializesAndCoalesces(t *testing.T) {
	q := New(protocol.NewEventBus())
	first := q.SubmitUser("s1", "查一下服务器", "")
	if !first.Started || !q.IsRunning("s1") {
		t.Fatalf("expected started")
	}
	second := q.SubmitUser("s1", "还没好", "")
	if second.Started || len(second.Queued) != 1 || second.Queued[0].Content != "还没好" {
		t.Fatalf("expected queued: %+v", second)
	}
	if _, _, item := q.EnqueueBgEvent("s1", "SSH 任务 A 完成"); item != nil {
		t.Fatalf("expected queued while running")
	}
	if _, _, item := q.EnqueueBgEvent("s1", "SSH 任务 B 完成"); item != nil {
		t.Fatalf("expected queued while running")
	}
	batch := q.TakePending("s1")
	if len(batch) != 2 || batch[0].Event || batch[0].Content != "还没好" || !batch[1].Event {
		t.Fatalf("unexpected batch: %+v", batch)
	}
	if !strings.Contains(batch[1].Content, "SSH 任务 A 完成") || !strings.Contains(batch[1].Content, "SSH 任务 B 完成") {
		t.Fatalf("expected coalesced events: %s", batch[1].Content)
	}
	if _, _, next := q.NextOrIdle("s1"); next != nil || q.IsRunning("s1") {
		t.Fatalf("expected idle")
	}
}

func TestWaitInterrupted(t *testing.T) {
	q := New(protocol.NewEventBus())
	_ = q.SubmitUser("s1", "第一句", "")

	base := q.DetachSeq("s1")
	done := make(chan WaitInterrupt, 1)
	go func() {
		w, ok := q.WaitInterrupted(context.Background(), "s1", base)
		if ok {
			done <- w
		}
	}()
	time.Sleep(20 * time.Millisecond)
	if !q.RequestDetach("s1") {
		t.Fatalf("RequestDetach failed")
	}
	if got := <-done; got != WaitDetached {
		t.Fatalf("got %v, want WaitDetached", got)
	}

	base2 := q.DetachSeq("s1")
	go func() {
		w, ok := q.WaitInterrupted(context.Background(), "s1", base2)
		if ok {
			done <- w
		}
	}()
	time.Sleep(20 * time.Millisecond)
	_ = q.SubmitUser("s1", "追问", "")
	if got := <-done; got != WaitUserMessage {
		t.Fatalf("got %v, want WaitUserMessage", got)
	}
}
