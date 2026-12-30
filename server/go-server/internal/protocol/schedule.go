package protocol

import (
	"encoding/json"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"
	_ "time/tzdata"
)

type ExecutionTarget string

const (
	TargetServer      ExecutionTarget = "server"
	TargetLocalDevice ExecutionTarget = "local_device"
)

type MisfirePolicy string

const (
	MisfireSkip            MisfirePolicy = "skip"
	MisfireRunOnceOnOnline MisfirePolicy = "run_once_on_online"
	MisfireNotifyMissed    MisfirePolicy = "notify_missed"
)

type NotifyPolicy string

const (
	NotifySilent        NotifyPolicy = "silent"
	NotifyOnFailure     NotifyPolicy = "on_failure"
	NotifyAlwaysDesktop NotifyPolicy = "always_desktop"
	NotifyWebhook       NotifyPolicy = "webhook"
)

type ScheduledJob struct {
	ID                   string          `json:"id"`
	Name                 string          `json:"name"`
	Description          string          `json:"description"`
	Prompt               string          `json:"prompt"`
	CronExpr             string          `json:"cron_expr"`
	Timezone             string          `json:"timezone"`
	ExecutionTarget      ExecutionTarget `json:"execution_target"`
	TargetDeviceID       *string         `json:"target_device_id"`
	TargetDeviceName     *string         `json:"target_device_name"`
	RequiredCapabilities []string        `json:"required_capabilities"`
	MisfirePolicy        MisfirePolicy   `json:"misfire_policy"`
	NotifyPolicy         NotifyPolicy    `json:"notify_policy"`
	WebhookURL           *string         `json:"webhook_url"`
	Enabled              bool            `json:"enabled"`
	RunCount             int64           `json:"run_count"`
	LastRunAt            *string         `json:"last_run_at"`
	NextRunAt            *string         `json:"next_run_at"`
	CreatedAt            string          `json:"created_at"`
	UpdatedAt            string          `json:"updated_at"`
}

func (j *ScheduledJob) UnmarshalJSON(data []byte) error {
	j.Timezone = "Asia/Shanghai"
	j.MisfirePolicy = MisfireSkip
	j.NotifyPolicy = NotifyAlwaysDesktop
	j.Enabled = true
	j.RequiredCapabilities = []string{}
	type alias ScheduledJob
	if err := json.Unmarshal(data, (*alias)(j)); err != nil {
		return err
	}
	if j.Timezone == "" {
		j.Timezone = "Asia/Shanghai"
	}
	if j.MisfirePolicy == "" {
		j.MisfirePolicy = MisfireSkip
	}
	if j.NotifyPolicy == "" {
		j.NotifyPolicy = NotifyAlwaysDesktop
	}
	if j.RequiredCapabilities == nil {
		j.RequiredCapabilities = []string{}
	}
	return nil
}

type JobRunRecord struct {
	ID         string  `json:"id"`
	JobID      string  `json:"job_id"`
	JobName    string  `json:"job_name"`
	RunnerType string  `json:"runner_type"`
	DeviceID   string  `json:"device_id"`
	Status     string  `json:"status"`
	Summary    string  `json:"summary"`
	Output     string  `json:"output"`
	StartedAt  string  `json:"started_at"`
	FinishedAt *string `json:"finished_at"`
}

func SuggestExecutionTarget(prompt string, capabilities []string) ExecutionTarget {
	for _, c := range capabilities {
		switch c {
		case "desktop", "organizer", "browser_ext", "file_index", "office":
			return TargetLocalDevice
		}
	}
	lower := strings.ToLower(prompt)
	localHints := []string{
		"桌面", "本机", "本地文件", "下载目录", "微信", "钉钉", "记事本",
		"office", "word", "excel", "浏览器扩展", "截图", "录屏", "c:\\", "d:\\",
	}
	for _, h := range localHints {
		if strings.Contains(lower, h) {
			return TargetLocalDevice
		}
	}
	return TargetServer
}

func parseCronField(expr string, min, max int) ([]int, error) {
	var vals []int
	for _, part := range strings.Split(expr, ",") {
		part = strings.TrimSpace(part)
		if part == "" {
			return nil, fmt.Errorf("空的 cron 字段")
		}
		rangePart := part
		step := 1
		if l, r, ok := strings.Cut(part, "/"); ok {
			s, err := strconv.Atoi(r)
			if err != nil {
				return nil, fmt.Errorf("无效步长: %s", r)
			}
			if s <= 0 {
				return nil, fmt.Errorf("cron 步长不能为 0")
			}
			rangePart = l
			step = s
		}
		var start, end int
		if rangePart == "*" {
			start, end = min, max
		} else if a, b, ok := strings.Cut(rangePart, "-"); ok {
			s, err := strconv.Atoi(a)
			if err != nil {
				return nil, fmt.Errorf("无效范围起点: %s", a)
			}
			e, err := strconv.Atoi(b)
			if err != nil {
				return nil, fmt.Errorf("无效范围终点: %s", b)
			}
			start, end = s, e
		} else {
			v, err := strconv.Atoi(rangePart)
			if err != nil {
				return nil, fmt.Errorf("无效数值: %s", rangePart)
			}
			if step > 1 {
				start, end = v, max
			} else {
				start, end = v, v
			}
		}
		if start < min || end > max || start > end {
			return nil, fmt.Errorf("cron 数值越界: %s (允许 %d-%d)", part, min, max)
		}
		for cur := start; cur <= end; cur += step {
			if !slices.Contains(vals, cur) {
				vals = append(vals, cur)
			}
		}
	}
	slices.Sort(vals)
	return vals, nil
}

// NextCronRunUTC computes the next 5-field cron run in IANA timezone strictly after afterUTC.
func NextCronRunUTC(cronExpr, timezone string, afterUTC time.Time) (time.Time, error) {
	fields := strings.Fields(cronExpr)
	if len(fields) != 5 {
		return time.Time{}, fmt.Errorf("Cron 表达式必须是 5 段（分 时 日 月 周），当前: %s", cronExpr)
	}
	minutes, err := parseCronField(fields[0], 0, 59)
	if err != nil {
		return time.Time{}, err
	}
	hours, err := parseCronField(fields[1], 0, 23)
	if err != nil {
		return time.Time{}, err
	}
	days, err := parseCronField(fields[2], 1, 31)
	if err != nil {
		return time.Time{}, err
	}
	months, err := parseCronField(fields[3], 1, 12)
	if err != nil {
		return time.Time{}, err
	}
	weekdays, err := parseCronField(fields[4], 0, 7)
	if err != nil {
		return time.Time{}, err
	}
	if slices.Contains(weekdays, 7) {
		if !slices.Contains(weekdays, 0) {
			weekdays = append(weekdays, 0)
		}
		weekdays = slices.DeleteFunc(weekdays, func(w int) bool { return w == 7 })
		slices.Sort(weekdays)
	}
	loc, err := time.LoadLocation(timezone)
	if err != nil {
		loc, _ = time.LoadLocation("Asia/Shanghai")
		if loc == nil {
			loc = time.FixedZone("CST", 8*3600)
		}
	}

	startLocal := afterUTC.UTC().In(loc).Add(time.Minute)
	cur := time.Date(startLocal.Year(), startLocal.Month(), startLocal.Day(), startLocal.Hour(), startLocal.Minute(), 0, 0, loc)
	domWild := fields[2] == "*"
	dowWild := fields[4] == "*"
	limit := afterUTC.UTC().Add(366 * 24 * time.Hour)

	for !cur.UTC().After(limit) {
		if !slices.Contains(months, int(cur.Month())) {
			ny, nm := cur.Year(), cur.Month()+1
			if cur.Month() == time.December {
				ny, nm = cur.Year()+1, time.January
			}
			cur = time.Date(ny, nm, 1, 0, 0, 0, 0, loc)
			continue
		}
		domOK := slices.Contains(days, cur.Day())
		dowOK := slices.Contains(weekdays, int(cur.Weekday()))
		dayMatch := (domWild && dowWild) || (!domWild && dowWild && domOK) || (domWild && !dowWild && dowOK) || (!domWild && !dowWild && (domOK || dowOK))
		if !dayMatch {
			nextDay := cur.AddDate(0, 0, 1)
			cur = time.Date(nextDay.Year(), nextDay.Month(), nextDay.Day(), 0, 0, 0, 0, loc)
			continue
		}
		if !slices.Contains(hours, cur.Hour()) {
			cur = cur.Add(time.Hour - time.Duration(cur.Minute())*time.Minute)
			continue
		}
		if !slices.Contains(minutes, cur.Minute()) {
			cur = cur.Add(time.Minute)
			continue
		}
		return cur.UTC(), nil
	}
	return time.Time{}, fmt.Errorf("未来一年内无匹配的触发时间")
}
