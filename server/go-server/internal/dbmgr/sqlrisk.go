package dbmgr

import (
	"strings"
	"unicode/utf8"

	"shiguang-server/internal/protocol"
)

// ClassifySQL strips comments and string literals and classifies SQL risk level.
// Multi-statement SQL takes the highest risk level among all statements.
func ClassifySQL(sql string) protocol.SqlRiskLevel {
	statements := splitSQLStatements(sql)
	if len(statements) == 0 {
		return protocol.SqlRiskReadOnly
	}
	worst := protocol.SqlRiskReadOnly
	for _, stmt := range statements {
		level := classifySingleStatement(stmt)
		worst = maxRisk(worst, level)
	}
	return worst
}

func maxRisk(a, b protocol.SqlRiskLevel) protocol.SqlRiskLevel {
	if a == protocol.SqlRiskDangerous || b == protocol.SqlRiskDangerous {
		return protocol.SqlRiskDangerous
	}
	if a == protocol.SqlRiskWrite || b == protocol.SqlRiskWrite {
		return protocol.SqlRiskWrite
	}
	return protocol.SqlRiskReadOnly
}

func classifySingleStatement(stmt string) protocol.SqlRiskLevel {
	cleaned := stripCommentsAndStrings(stmt)
	tokens := strings.Fields(strings.ToUpper(cleaned))
	if len(tokens) == 0 {
		return protocol.SqlRiskReadOnly
	}

	switch tokens[0] {
	case "SELECT", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "VALUES":
		return protocol.SqlRiskReadOnly
	case "WITH":
		// CTE containing write/DDL keywords escalates risk.
		for _, t := range tokens {
			if t == "DROP" || t == "TRUNCATE" || t == "ALTER" {
				return protocol.SqlRiskDangerous
			}
		}
		for _, t := range tokens {
			if t == "INSERT" || t == "UPDATE" || t == "DELETE" || t == "MERGE" {
				return protocol.SqlRiskWrite
			}
		}
		return protocol.SqlRiskReadOnly
	case "INSERT", "REPLACE", "MERGE":
		return protocol.SqlRiskWrite
	case "UPDATE", "DELETE":
		// UPDATE / DELETE without WHERE is classified as Dangerous.
		for _, t := range tokens {
			if t == "WHERE" {
				return protocol.SqlRiskWrite
			}
		}
		return protocol.SqlRiskDangerous
	case "DROP", "TRUNCATE", "ALTER", "CREATE", "RENAME", "GRANT", "REVOKE",
		"FLUSH", "KILL", "SHUTDOWN", "CALL", "DO", "SET":
		return protocol.SqlRiskDangerous
	default:
		return protocol.SqlRiskWrite
	}
}

func splitSQLStatements(sql string) []string {
	var out []string
	var cur strings.Builder
	i := 0
	n := len(sql)
	inSingle := false
	inDouble := false
	inLineComment := false
	inBlockComment := false

	for i < n {
		b := sql[i]
		var next byte
		hasNext := i+1 < n
		if hasNext {
			next = sql[i+1]
		}

		if inLineComment {
			if b == '\n' {
				inLineComment = false
				cur.WriteByte('\n')
			}
			i++
			continue
		}
		if inBlockComment {
			if b == '*' && hasNext && next == '/' {
				inBlockComment = false
				cur.WriteByte(' ')
				i += 2
			} else {
				i++
			}
			continue
		}
		if !inSingle && !inDouble {
			if b == '-' && hasNext && next == '-' {
				inLineComment = true
				i += 2
				continue
			}
			if b == '#' {
				inLineComment = true
				i++
				continue
			}
			if b == '/' && hasNext && next == '*' {
				inBlockComment = true
				i += 2
				continue
			}
		}
		if b == '\'' && !inDouble {
			if inSingle && hasNext && next == '\'' {
				cur.WriteString("''")
				i += 2
				continue
			}
			inSingle = !inSingle
			cur.WriteByte('\'')
			i++
			continue
		}
		if b == '"' && !inSingle {
			inDouble = !inDouble
			cur.WriteByte('"')
			i++
			continue
		}
		if b == ';' && !inSingle && !inDouble {
			if trimmed := strings.TrimSpace(cur.String()); trimmed != "" {
				out = append(out, trimmed)
			}
			cur.Reset()
			i++
			continue
		}
		r, size := utf8.DecodeRuneInString(sql[i:])
		cur.WriteRune(r)
		i += size
	}
	if trimmed := strings.TrimSpace(cur.String()); trimmed != "" {
		out = append(out, trimmed)
	}
	return out
}

func stripCommentsAndStrings(stmt string) string {
	var out strings.Builder
	out.Grow(len(stmt))
	runes := []rune(stmt)
	inSingle := false
	inDouble := false
	for i := 0; i < len(runes); i++ {
		c := runes[i]
		if inSingle {
			if c == '\'' {
				if i+1 < len(runes) && runes[i+1] == '\'' {
					i++
				} else {
					inSingle = false
					out.WriteByte(' ')
				}
			}
			continue
		}
		if inDouble {
			if c == '"' {
				inDouble = false
				out.WriteByte(' ')
			}
			continue
		}
		if c == '\'' {
			inSingle = true
			out.WriteByte(' ')
			continue
		}
		if c == '"' {
			inDouble = true
			out.WriteByte(' ')
			continue
		}
		if c == '(' || c == ')' || c == ',' {
			out.WriteByte(' ')
		} else {
			out.WriteRune(c)
		}
	}
	return out.String()
}
