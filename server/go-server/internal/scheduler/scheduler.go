package scheduler

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

type JobRunner interface {
	Store() *store.Store
	EventBus() *protocol.EventBus
	HTTPClient() *http.Client
	RunScheduledPrompt(ctx context.Context, job protocol.ScheduledJob, run protocol.JobRunRecord) (status, summary, output string)
}

func Spawn(ctx context.Context, runner JobRunner) {
	var mu sync.Mutex
	running := make(map[string]bool)

	go func() {
		ticker := time.NewTicker(20 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				if err := tickOnce(ctx, runner, &mu, running); err != nil {
					log.Printf("[scheduler] 服务端定时调度轮询失败: %v", err)
				}
			}
		}
	}()
}

func tickOnce(ctx context.Context, runner JobRunner, mu *sync.Mutex, running map[string]bool) error {
	now := time.Now().UTC()
	rows, err := runner.Store().ListNamespaceActive(protocol.SyncScheduledJobs)
	if err != nil {
		return err
	}
	for _, row := range rows {
		var job protocol.ScheduledJob
		if err := json.Unmarshal(row.Payload, &job); err != nil {
			continue
		}
		if !job.Enabled || job.ExecutionTarget != protocol.TargetServer {
			continue
		}

		var dueDT time.Time
		hasDue := false
		if job.NextRunAt != nil && strings.TrimSpace(*job.NextRunAt) != "" {
			if t, err := time.Parse(time.RFC3339Nano, *job.NextRunAt); err == nil {
				dueDT = t.UTC()
				hasDue = true
			} else if t, err := time.Parse(time.RFC3339, *job.NextRunAt); err == nil {
				dueDT = t.UTC()
				hasDue = true
			}
		}
		if !hasDue {
			if next, err := protocol.NextCronRunUTC(job.CronExpr, job.Timezone, now); err == nil {
				ns := next.Format(time.RFC3339)
				job.NextRunAt = &ns
				job.UpdatedAt = store.NowISO()
				persistJobUpdate(runner, &job)
			}
			continue
		}
		if dueDT.After(now) {
			continue
		}

		mu.Lock()
		if running[job.ID] {
			mu.Unlock()
			continue
		}
		running[job.ID] = true
		mu.Unlock()

		if next, err := protocol.NextCronRunUTC(job.CronExpr, job.Timezone, now); err == nil {
			ns := next.Format(time.RFC3339)
			job.NextRunAt = &ns
		}
		last := store.NowISO()
		job.LastRunAt = &last
		job.RunCount++
		job.UpdatedAt = last
		persistJobUpdate(runner, &job)

		jobCopy := job
		go func() {
			defer func() {
				mu.Lock()
				delete(running, jobCopy.ID)
				mu.Unlock()
			}()

			runID := "run_" + strings.ReplaceAll(uuid.NewString(), "-", "")
			rec := protocol.JobRunRecord{
				ID:         runID,
				JobID:      jobCopy.ID,
				JobName:    jobCopy.Name,
				RunnerType: "server",
				DeviceID:   "server",
				Status:     "running",
				Summary:    "执行中...",
				StartedAt:  store.NowISO(),
			}
			_ = runner.Store().RecordJobRun(&rec)

			status, summary, output := runner.RunScheduledPrompt(ctx, jobCopy, rec)
			fin := store.NowISO()
			rec.Status = status
			rec.Summary = summary
			rec.Output = output
			rec.FinishedAt = &fin
			_ = runner.Store().RecordJobRun(&rec)
			if bus := runner.EventBus(); bus != nil {
				bus.Publish(protocol.NewWsJobRunReported(rec))
			}

			if jobCopy.NotifyPolicy == protocol.NotifyWebhook ||
				(jobCopy.NotifyPolicy == protocol.NotifyOnFailure && rec.Status != "success") {
				if jobCopy.WebhookURL != nil {
					u := strings.TrimSpace(*jobCopy.WebhookURL)
					if strings.HasPrefix(u, "http://") || strings.HasPrefix(u, "https://") {
						payload := map[string]any{
							"msg_type": "text",
							"content": map[string]any{
								"text": fmt.Sprintf("【拾光服务端定时任务】%s\n状态：%s\n摘要：%s", jobCopy.Name, rec.Status, rec.Summary),
							},
							"job_id":   jobCopy.ID,
							"job_name": jobCopy.Name,
							"status":   rec.Status,
							"summary":  rec.Summary,
						}
						if b, err := json.Marshal(payload); err == nil {
							req, err := http.NewRequestWithContext(ctx, http.MethodPost, u, bytes.NewReader(b))
							if err == nil {
								req.Header.Set("Content-Type", "application/json")
								resp, err := runner.HTTPClient().Do(req)
								if err == nil {
									_ = resp.Body.Close()
								}
							}
						}
					}
				}
			}
		}()
	}
	return nil
}

func TriggerNow(ctx context.Context, runner JobRunner, job protocol.ScheduledJob) string {
	runID := "run_" + strings.ReplaceAll(uuid.NewString(), "-", "")
	rec := protocol.JobRunRecord{
		ID:         runID,
		JobID:      job.ID,
		JobName:    job.Name,
		RunnerType: "server",
		DeviceID:   "server",
		Status:     "running",
		Summary:    "手动触发执行中...",
		StartedAt:  store.NowISO(),
	}
	_ = runner.Store().RecordJobRun(&rec)
	go func() {
		status, summary, output := runner.RunScheduledPrompt(ctx, job, rec)
		fin := store.NowISO()
		rec.Status = status
		rec.Summary = summary
		rec.Output = output
		rec.FinishedAt = &fin
		_ = runner.Store().RecordJobRun(&rec)
		if bus := runner.EventBus(); bus != nil {
			bus.Publish(protocol.NewWsJobRunReported(rec))
		}
	}()
	return runID
}

func persistJobUpdate(runner JobRunner, job *protocol.ScheduledJob) {
	raw, err := json.Marshal(job)
	if err != nil {
		return
	}
	req := &protocol.SyncPushRequest{
		DeviceID:       "server",
		ForceOverwrite: true,
		Mutations: []protocol.SyncMutation{
			{
				Namespace: protocol.SyncScheduledJobs,
				EntityID:  job.ID,
				Op:        protocol.SyncOpUpsert,
				Payload:   json.RawMessage(raw),
				UpdatedAt: job.UpdatedAt,
			},
		},
	}
	if resp, dirty, err := runner.Store().PushMutations(req); err == nil {
		if bus := runner.EventBus(); bus != nil && len(dirty) > 0 {
			bus.Publish(protocol.NewWsSyncDirty(resp.LatestRev, dirty, "server"))
		}
	}
}
