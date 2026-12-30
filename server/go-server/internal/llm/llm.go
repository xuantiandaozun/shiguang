package llm

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sort"
	"strings"
	"unicode/utf8"

	"shiguang-server/internal/protocol"
	"shiguang-server/internal/store"
)

type ActiveLlmConfig struct {
	BaseURL         string
	APIKey          string
	Model           string
	ThinkingEnabled bool
	ReasoningEffort string
}

type ToolCallItem struct {
	ID        string `json:"id"`
	Name      string `json:"name"`
	Arguments string `json:"arguments"`
}

type LlmTurnResponse struct {
	Content   string
	Reasoning string
	ToolCalls []ToolCallItem
}

func ResolveConfig(st *store.Store, modelOverride string) (ActiveLlmConfig, error) {
	cfg := ActiveLlmConfig{
		ReasoningEffort: "high",
	}
	var activeID string
	var profiles []map[string]any

	items, err := st.ListNamespaceActive(protocol.SyncSettings)
	if err != nil {
		return cfg, err
	}
	for _, it := range items {
		var strVal string
		isStr := json.Unmarshal(it.Payload, &strVal) == nil
		if !isStr {
			strVal = string(it.Payload)
		}
		switch it.EntityID {
		case "base_url":
			cfg.BaseURL = strVal
		case "api_key":
			cfg.APIKey = strVal
		case "model":
			cfg.Model = strVal
		case "thinking_enabled":
			cfg.ThinkingEnabled = strVal == "true"
		case "reasoning_effort":
			cfg.ReasoningEffort = strVal
		case "active_llm_profile_id":
			activeID = strVal
		case "llm_profiles":
			if json.Unmarshal(it.Payload, &profiles) != nil && isStr {
				_ = json.Unmarshal([]byte(strVal), &profiles)
			}
		}
	}

	if len(profiles) > 0 {
		var chosen map[string]any
		for _, p := range profiles {
			if id, _ := p["id"].(string); id == activeID {
				chosen = p
				break
			}
		}
		if chosen == nil {
			chosen = profiles[0]
		}
		if u, _ := chosen["base_url"].(string); u != "" {
			cfg.BaseURL = u
		}
		if k, _ := chosen["api_key"].(string); k != "" {
			cfg.APIKey = k
		}
		if m, _ := chosen["model"].(string); m != "" {
			cfg.Model = m
		}
		if t, ok := chosen["thinking_enabled"].(bool); ok {
			cfg.ThinkingEnabled = t
		}
		if e, _ := chosen["reasoning_effort"].(string); e != "" {
			cfg.ReasoningEffort = e
		}
	}

	if ov := strings.TrimSpace(modelOverride); ov != "" {
		cfg.Model = ov
	}
	if strings.TrimSpace(cfg.BaseURL) == "" {
		cfg.BaseURL = "https://api.deepseek.com/v1"
	}
	if strings.TrimSpace(cfg.Model) == "" {
		cfg.Model = "deepseek-chat"
	}
	if strings.TrimSpace(cfg.APIKey) == "" {
		return cfg, errors.New("服务端尚未同步大模型 API Key，请先在桌面端配置密钥并同步到服务端")
	}
	return cfg, nil
}

func StreamChatCompletion(
	ctx context.Context,
	client *http.Client,
	cfg ActiveLlmConfig,
	messages []map[string]any,
	tools []any,
	onDelta func(kind, text string),
) (LlmTurnResponse, error) {
	endpoint := strings.TrimRight(cfg.BaseURL, "/") + "/chat/completions"
	body := map[string]any{
		"model":    cfg.Model,
		"messages": messages,
		"stream":   true,
	}
	if len(tools) > 0 {
		body["tools"] = tools
	}
	if strings.Contains(strings.ToLower(cfg.BaseURL), "deepseek") && cfg.ThinkingEnabled {
		body["thinking"] = map[string]any{"type": "enabled"}
		if cfg.ReasoningEffort != "" {
			body["reasoning_effort"] = cfg.ReasoningEffort
		}
	}

	rawBody, err := json.Marshal(body)
	if err != nil {
		return LlmTurnResponse{}, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(rawBody))
	if err != nil {
		return LlmTurnResponse{}, fmt.Errorf("构造大模型请求失败: %w", err)
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Authorization", "Bearer "+cfg.APIKey)

	resp, err := client.Do(req)
	if err != nil {
		return LlmTurnResponse{}, fmt.Errorf("请求大模型接口失败: %w", err)
	}
	defer resp.Body.Close()

	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		errBytes, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
		return LlmTurnResponse{}, fmt.Errorf("大模型接口返回 %s: %s", resp.Status, truncateRunes(string(errBytes), 400))
	}

	var out LlmTurnResponse
	toolAcc := make(map[int]*ToolCallItem)
	reader := bufio.NewReaderSize(resp.Body, 64*1024)

	for {
		line, err := reader.ReadString('\n')
		if len(line) > 0 {
			trimmed := strings.TrimSpace(line)
			if data, ok := strings.CutPrefix(trimmed, "data:"); ok {
				data = strings.TrimSpace(data)
				if data != "" && data != "[DONE]" {
					parseChunk(data, &out, toolAcc, onDelta)
				}
			}
		}
		if err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return out, fmt.Errorf("读取流式响应失败: %w", err)
		}
	}

	indices := make([]int, 0, len(toolAcc))
	for idx := range toolAcc {
		indices = append(indices, idx)
	}
	sort.Ints(indices)
	for i, idx := range indices {
		tc := toolAcc[idx]
		if tc.Name == "" {
			continue
		}
		if tc.ID == "" {
			tc.ID = fmt.Sprintf("call_%d", i)
		}
		out.ToolCalls = append(out.ToolCalls, *tc)
	}
	return out, nil
}

func parseChunk(data string, out *LlmTurnResponse, toolAcc map[int]*ToolCallItem, onDelta func(kind, text string)) {
	var chunk struct {
		Choices []struct {
			Delta struct {
				ReasoningContent string `json:"reasoning_content"`
				Content          string `json:"content"`
				ToolCalls        []struct {
					Index    int    `json:"index"`
					ID       string `json:"id"`
					Function struct {
						Name      string `json:"name"`
						Arguments string `json:"arguments"`
					} `json:"function"`
				} `json:"tool_calls"`
			} `json:"delta"`
		} `json:"choices"`
	}
	if err := json.Unmarshal([]byte(data), &chunk); err != nil || len(chunk.Choices) == 0 {
		return
	}
	delta := chunk.Choices[0].Delta
	if delta.ReasoningContent != "" {
		out.Reasoning += delta.ReasoningContent
		if onDelta != nil {
			onDelta("reasoning", delta.ReasoningContent)
		}
	}
	if delta.Content != "" {
		out.Content += delta.Content
		if onDelta != nil {
			onDelta("token", delta.Content)
		}
	}
	for _, tc := range delta.ToolCalls {
		entry, ok := toolAcc[tc.Index]
		if !ok {
			entry = &ToolCallItem{}
			toolAcc[tc.Index] = entry
		}
		if tc.ID != "" {
			entry.ID = tc.ID
		}
		entry.Name += tc.Function.Name
		entry.Arguments += tc.Function.Arguments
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
