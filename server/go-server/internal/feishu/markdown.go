package feishu

import (
	"strings"
	"unicode"
	"unicode/utf8"
)

// Keep space below Feishu's 30 KB cap for the post/card envelope and JSON escaping.
const markdownLimit = 23_000

// jsonWireSize returns the serialized JSON string length without surrounding quotes,
// matching serde_json's escaping (no HTML escaping of <, >, &).
func jsonWireSize(text string) int {
	n := 0
	for _, r := range text {
		switch r {
		case '"', '\\', '\b', '\f', '\n', '\r', '\t':
			n += 2
		default:
			if r < 0x20 {
				n += 6
			} else {
				n += utf8.RuneLen(r)
			}
		}
	}
	return n
}

func detectFence(line string) (string, bool) {
	trimmed := strings.TrimLeftFunc(line, unicode.IsSpace)
	if trimmed == "" {
		return "", false
	}
	c := trimmed[0]
	if c != '`' && c != '~' {
		return "", false
	}
	n := 0
	for n < len(trimmed) && trimmed[n] == c {
		n++
	}
	if n >= 3 {
		return trimmed[:n], true
	}
	return "", false
}

func isTableHeader(a, b string) bool {
	if !strings.Contains(a, "|") || !strings.Contains(b, "|") || !strings.Contains(b, "-") {
		return false
	}
	for _, r := range strings.TrimSpace(b) {
		switch r {
		case '|', ':', '-', ' ', '\t':
		default:
			return false
		}
	}
	return true
}

func splitInclusiveNewline(text string) []string {
	if text == "" {
		return nil
	}
	var lines []string
	start := 0
	for i := 0; i < len(text); i++ {
		if text[i] == '\n' {
			lines = append(lines, text[start:i+1])
			start = i + 1
		}
	}
	if start < len(text) {
		lines = append(lines, text[start:])
	}
	return lines
}

// SplitMarkdown splits markdown into Feishu-safe chunks (<= 23 KB JSON wire size),
// preserving code fences and markdown table headers across split boundaries.
func SplitMarkdown(text string) []string {
	if jsonWireSize(text) <= markdownLimit {
		return []string{text}
	}
	lines := splitInclusiveNewline(text)
	var parts []string
	var page strings.Builder
	used := 0
	i := 0
	for i < len(lines) {
		start := i
		prefix := ""
		suffix := ""
		i++
		if marker, ok := detectFence(lines[start]); ok {
			prefix = lines[start]
			suffix = "\n" + marker
			markerByte := marker[0]
			for i < len(lines) {
				line := strings.TrimSpace(lines[i])
				i++
				if strings.HasPrefix(line, marker) && strings.Trim(line, string(markerByte)) == "" {
					break
				}
			}
		} else if i < len(lines) && isTableHeader(lines[start], lines[i]) {
			prefix = lines[start] + lines[i]
			for i < len(lines) && strings.Contains(lines[i], "|") {
				i++
			}
		} else if strings.TrimSpace(lines[start]) != "" {
			for i < len(lines) && strings.TrimSpace(lines[i]) != "" {
				if _, isFence := detectFence(lines[i]); isFence {
					break
				}
				if i+1 < len(lines) && isTableHeader(lines[i], lines[i+1]) {
					break
				}
				i++
			}
		}

		block := strings.Join(lines[start:i], "")
		blockBytes := jsonWireSize(block)
		if used+blockBytes > markdownLimit && page.Len() > 0 {
			if strings.TrimSpace(page.String()) != "" {
				parts = append(parts, page.String())
			}
			page.Reset()
			used = 0
		}
		if blockBytes <= markdownLimit {
			page.WriteString(block)
			used += blockBytes
			continue
		}

		// A single block exceeds one message. Repeat the table header / code fence on each page.
		if jsonWireSize(prefix)+jsonWireSize(suffix) > markdownLimit/2 {
			prefix = ""
			suffix = ""
		}
		prefixSize := jsonWireSize(prefix)
		suffixSize := jsonWireSize(suffix)
		limit := markdownLimit - suffixSize
		suffixTrim := strings.TrimSpace(suffix)

		for _, line := range lines[start:i] {
			lineLen := jsonWireSize(line)
			if used+lineLen > limit &&
				used > prefixSize &&
				strings.TrimSpace(line) != "" &&
				strings.TrimSpace(line) != suffixTrim {
				page.WriteString(suffix)
				parts = append(parts, page.String())
				page.Reset()
				page.WriteString(prefix)
				used = prefixSize
			}
			if used+lineLen <= limit {
				page.WriteString(line)
				used += lineLen
				continue
			}
			// UTF-8 safe fallback for a single enormous line.
			for _, ch := range line {
				var n int
				switch ch {
				case '"', '\\', '\n', '\r', '\t':
					n = 2
				default:
					if ch < ' ' {
						n = 6
					} else {
						n = utf8.RuneLen(ch)
					}
				}
				if used+n > limit {
					page.WriteString(suffix)
					parts = append(parts, page.String())
					page.Reset()
					page.WriteString(prefix)
					used = prefixSize
				}
				page.WriteRune(ch)
				used += n
			}
		}
	}
	if strings.TrimSpace(page.String()) != "" {
		parts = append(parts, page.String())
	}
	return parts
}
