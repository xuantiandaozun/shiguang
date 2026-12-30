package agent

import (
	"strings"
	"testing"
	"unicode/utf8"
)

func TestPruneOldToolResultsKeepsTail(t *testing.T) {
	big := strings.Repeat("a", 3000)
	msgs := []map[string]any{
		{"role": "system", "content": "sys"},
		{"role": "tool", "tool_call_id": "c1", "content": big},
		{"role": "assistant", "content": "ok1"},
		{"role": "tool", "tool_call_id": "c2", "content": "short"},
		{"role": "assistant", "content": "ok2"},
		{"role": "user", "content": "u1"},
		{"role": "assistant", "content": "ok3"},
		{"role": "tool", "tool_call_id": "c3", "content": big},
	}
	pruneOldToolResults(msgs)
	old := msgs[1]["content"].(string)
	if !strings.Contains(old, "较早工具输出已裁剪") || utf8.RuneCountInString(old) >= 1600 {
		t.Fatalf("old tool output not pruned properly: len=%d", utf8.RuneCountInString(old))
	}
	if len(msgs[7]["content"].(string)) != 3000 {
		t.Fatalf("recent tail tool output must remain intact")
	}
}

func TestRoundLimitFallback(t *testing.T) {
	text := buildRoundLimitFallback([]string{"server_shell", "web_fetch"})
	for _, want := range []string{"64", "继续", "server_shell → web_fetch"} {
		if !strings.Contains(text, want) {
			t.Fatalf("missing %q in %s", want, text)
		}
	}
}
