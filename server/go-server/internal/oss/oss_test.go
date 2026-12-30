package oss

import (
	"strings"
	"testing"
	"time"
)

func TestPresignV4Format(t *testing.T) {
	cred := Credentials{
		AccessKeyID:     "LTAI5tTestKey",
		AccessKeySecret: "TestSecret123",
		Bucket:          DefaultBucket,
		Region:          DefaultRegion,
	}
	now := time.Date(2026, 12, 30, 1, 0, 0, 0, time.UTC)
	u, err := PresignV4(cred, "PUT", "transfers/abc-1", 3900*time.Second, now)
	if err != nil {
		t.Fatalf("PresignV4 failed: %v", err)
	}
	if !strings.HasPrefix(u, "https://shiguang-device-relay-1462059990432848.oss-cn-chengdu.aliyuncs.com/transfers/abc-1?") {
		t.Fatalf("unexpected url prefix: %s", u)
	}
	for _, want := range []string{
		"x-oss-signature-version=OSS4-HMAC-SHA256",
		"x-oss-date=20261230T010000Z",
		"x-oss-expires=3900",
		"x-oss-signature=",
	} {
		if !strings.Contains(u, want) {
			t.Fatalf("missing %q in %s", want, u)
		}
	}
}
