package protocol

import (
	"testing"
	"time"
)

func TestCronShanghaiTimezone(t *testing.T) {
	base := time.Date(2026, 12, 1, 0, 30, 0, 0, time.UTC)
	next, err := NextCronRunUTC("0 9 * * *", "Asia/Shanghai", base)
	if err != nil {
		t.Fatalf("NextCronRunUTC failed: %v", err)
	}
	want := time.Date(2026, 12, 1, 1, 0, 0, 0, time.UTC)
	if !next.Equal(want) {
		t.Fatalf("got %v, want %v", next, want)
	}
}

func TestSuggestExecutionTarget(t *testing.T) {
	if got := SuggestExecutionTarget("每天早上9点用阿里云CLI查账单并发飞书", []string{"cli:aliyun"}); got != TargetServer {
		t.Fatalf("got %s, want server", got)
	}
	if got := SuggestExecutionTarget("每周五下午整理本机桌面文件", nil); got != TargetLocalDevice {
		t.Fatalf("got %s, want local_device", got)
	}
}
