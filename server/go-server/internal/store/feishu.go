package store

import (
	"database/sql"
	"errors"
	"fmt"
	"strings"

	"shiguang-server/internal/protocol"
)

type FeishuSegment struct {
	ID              int64
	SessionID       string
	UserHash        string
	DayKey          string
	Seq             int64
	Title           string
	Summary         string
	ParentSegmentID *int64
	StartedAt       string
	LastActiveAt    string
	Closed          bool
	MsgCount        int64
}

type FeishuMsgLink struct {
	FeishuMessageID string
	SessionID       string
	SegmentID       int64
	ChatMessageID   *int64
	Role            string
	ContentPreview  *string
}

func (s *Store) ClaimFeishuMessageWithTitle(session, title, messageID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return false, err
	}
	defer func() { _ = tx.Rollback() }()
	res, err := tx.Exec("INSERT OR IGNORE INTO feishu_received(message_id) VALUES(?)", messageID)
	if err != nil {
		return false, err
	}
	aff, _ := res.RowsAffected()
	fresh := aff == 1
	if fresh {
		now := NowISO()
		_, err = tx.Exec(
			"INSERT OR IGNORE INTO server_chat_sessions(id,title,created_at,updated_at) VALUES(?,?,?,?)",
			session, title, now, now,
		)
		if err != nil {
			return false, err
		}
	}
	if err := tx.Commit(); err != nil {
		return false, err
	}
	return fresh, nil
}

func (s *Store) EnsureFeishuSession(sessionID, title, now string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(
		"INSERT OR IGNORE INTO server_chat_sessions(id,title,created_at,updated_at) VALUES(?,?,?,?)",
		sessionID, title, now, now,
	)
	return err
}

func (s *Store) CreateFeishuSegment(sessionID, userHash, dayKey string, parentSegmentID *int64, now string) (FeishuSegment, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return FeishuSegment{}, err
	}
	defer func() { _ = tx.Rollback() }()

	title := fmt.Sprintf("飞书私信 · %s", dayKey)
	if _, err := tx.Exec(
		"INSERT OR IGNORE INTO server_chat_sessions(id,title,created_at,updated_at) VALUES(?,?,?,?)",
		sessionID, title, now, now,
	); err != nil {
		return FeishuSegment{}, err
	}
	var seq int64
	if err := tx.QueryRow(
		"SELECT COALESCE(MAX(seq), 0) + 1 FROM feishu_segments WHERE user_hash=? AND day_key=?",
		userHash, dayKey,
	).Scan(&seq); err != nil {
		return FeishuSegment{}, err
	}
	res, err := tx.Exec(`
		INSERT INTO feishu_segments(session_id, user_hash, day_key, seq, title, summary, parent_segment_id, started_at, last_active_at, closed)
		VALUES(?, ?, ?, ?, '', '', ?, ?, ?, 0)`,
		sessionID, userHash, dayKey, seq, parentSegmentID, now, now,
	)
	if err != nil {
		return FeishuSegment{}, err
	}
	id, _ := res.LastInsertId()
	if err := tx.Commit(); err != nil {
		return FeishuSegment{}, err
	}
	return FeishuSegment{
		ID:              id,
		SessionID:       sessionID,
		UserHash:        userHash,
		DayKey:          dayKey,
		Seq:             seq,
		ParentSegmentID: parentSegmentID,
		StartedAt:       now,
		LastActiveAt:    now,
	}, nil
}

func scanFeishuSegment(scanner interface{ Scan(dest ...any) error }) (FeishuSegment, error) {
	var seg FeishuSegment
	var parent sql.NullInt64
	var closed int
	err := scanner.Scan(
		&seg.ID, &seg.SessionID, &seg.UserHash, &seg.DayKey, &seg.Seq, &seg.Title, &seg.Summary,
		&parent, &seg.StartedAt, &seg.LastActiveAt, &closed, &seg.MsgCount,
	)
	if err != nil {
		return FeishuSegment{}, err
	}
	seg.ParentSegmentID = nullInt64Ptr(parent)
	seg.Closed = closed != 0
	return seg, nil
}

func (s *Store) GetFeishuSegment(segmentID int64) (*FeishuSegment, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	row := s.db.QueryRow(`
		SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
		       s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
		       (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
		FROM feishu_segments s WHERE s.id = ?`, segmentID)
	seg, err := scanFeishuSegment(row)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &seg, nil
}

func (s *Store) ListFeishuSegmentsForDay(userHash, dayKey string) ([]FeishuSegment, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
		       s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
		       (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
		FROM feishu_segments s
		WHERE s.user_hash = ? AND s.day_key = ?
		ORDER BY s.seq ASC`, userHash, dayKey)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]FeishuSegment, 0)
	for rows.Next() {
		seg, err := scanFeishuSegment(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, seg)
	}
	return out, rows.Err()
}

func (s *Store) LatestFeishuSegmentForDay(userHash, dayKey string) (*FeishuSegment, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	row := s.db.QueryRow(`
		SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
		       s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
		       (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
		FROM feishu_segments s
		WHERE s.user_hash = ? AND s.day_key = ?
		ORDER BY s.seq DESC LIMIT 1`, userHash, dayKey)
	seg, err := scanFeishuSegment(row)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &seg, nil
}

func (s *Store) LatestNonEmptyFeishuSegment(userHash string) (*FeishuSegment, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	row := s.db.QueryRow(`
		SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
		       s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
		       (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id) AS cnt
		FROM feishu_segments s
		WHERE s.user_hash = ?
		  AND EXISTS (SELECT 1 FROM server_chat_messages m WHERE m.segment_id = s.id)
		ORDER BY s.last_active_at DESC, s.id DESC LIMIT 1`, userHash)
	seg, err := scanFeishuSegment(row)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &seg, nil
}

func (s *Store) CloseFeishuSegmentsForDay(userHash, dayKey string) (int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	res, err := s.db.Exec(
		"UPDATE feishu_segments SET closed = 1 WHERE user_hash = ? AND day_key = ? AND closed = 0",
		userHash, dayKey,
	)
	if err != nil {
		return 0, err
	}
	n, _ := res.RowsAffected()
	return n, nil
}

func (s *Store) ReactivateFeishuSegment(segmentID int64, now string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(
		"UPDATE feishu_segments SET closed = 0, last_active_at = ? WHERE id = ?",
		now, segmentID,
	)
	return err
}

func (s *Store) LoadSegmentMessages(segmentID int64, limit int) ([]protocol.ServerChatMessage, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT id, session_id, role, content, reasoning, created_at
		FROM server_chat_messages WHERE segment_id = ? ORDER BY id DESC LIMIT ?`,
		segmentID, limit,
	)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]protocol.ServerChatMessage, 0)
	for rows.Next() {
		var m protocol.ServerChatMessage
		if err := rows.Scan(&m.ID, &m.SessionID, &m.Role, &m.Content, &m.Reasoning, &m.CreatedAt); err != nil {
			return nil, err
		}
		out = append(out, m)
	}
	for i, j := 0, len(out)-1; i < j; i, j = i+1, j-1 {
		out[i], out[j] = out[j], out[i]
	}
	return out, rows.Err()
}

func (s *Store) SaveFeishuSegmentTurn(sessionID string, segmentID int64, userMsgID, question, answer, reasoning string, pausedForContinue bool, now string) (int64, int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return 0, 0, err
	}
	defer func() { _ = tx.Rollback() }()

	res, err := tx.Exec(`
		INSERT INTO server_chat_messages(session_id, role, content, reasoning, created_at, segment_id, external_msg_id)
		VALUES(?, 'user', ?, '', ?, ?, ?)`,
		sessionID, question, now, segmentID, userMsgID,
	)
	if err != nil {
		return 0, 0, err
	}
	userRowID, _ := res.LastInsertId()

	res, err = tx.Exec(`
		INSERT INTO server_chat_messages(session_id, role, content, reasoning, created_at, segment_id, external_msg_id)
		VALUES(?, 'assistant', ?, ?, ?, ?, '')`,
		sessionID, answer, reasoning, now, segmentID,
	)
	if err != nil {
		return 0, 0, err
	}
	assistantRowID, _ := res.LastInsertId()

	if userMsgID != "" {
		_, err = tx.Exec(`
			INSERT OR REPLACE INTO feishu_msg_links(feishu_message_id, session_id, segment_id, chat_message_id, role, created_at)
			VALUES(?, ?, ?, ?, 'user', ?)`,
			userMsgID, sessionID, segmentID, userRowID, now,
		)
		if err != nil {
			return 0, 0, err
		}
	}

	segTitle := CompactInline(question, 36)
	segSummary := CompactInline(answer, 80)
	if pausedForContinue {
		if segSummary == "" {
			segSummary = "[已达最大执行步数，待确认继续]"
		} else {
			segSummary = "[待确认继续] " + segSummary
		}
	}
	if _, err := tx.Exec(`
		UPDATE feishu_segments
		SET title = CASE WHEN title = '' THEN ? ELSE title END,
		    summary = CASE WHEN ? != '' THEN ? ELSE summary END,
		    last_active_at = ?,
		    closed = 0
		WHERE id = ?`,
		segTitle, segSummary, segSummary, now, segmentID,
	); err != nil {
		return 0, 0, err
	}
	if _, err := tx.Exec("UPDATE server_chat_sessions SET updated_at = ? WHERE id = ?", now, sessionID); err != nil {
		return 0, 0, err
	}
	if err := tx.Commit(); err != nil {
		return 0, 0, err
	}
	return userRowID, assistantRowID, nil
}

func (s *Store) LinkFeishuMessages(sessionID string, segmentID int64, chatMessageID *int64, role string, feishuMessageIDs []string) error {
	if len(feishuMessageIDs) == 0 {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()
	now := NowISO()
	firstID := ""
	for _, fid := range feishuMessageIDs {
		if strings.TrimSpace(fid) == "" {
			continue
		}
		if firstID == "" {
			firstID = fid
		}
		if _, err := tx.Exec(`
			INSERT OR REPLACE INTO feishu_msg_links(feishu_message_id, session_id, segment_id, chat_message_id, role, created_at)
			VALUES(?, ?, ?, ?, ?, ?)`,
			fid, sessionID, segmentID, chatMessageID, role, now,
		); err != nil {
			return err
		}
	}
	if chatMessageID != nil && firstID != "" {
		_, _ = tx.Exec(
			"UPDATE server_chat_messages SET external_msg_id = ? WHERE id = ? AND external_msg_id = ''",
			firstID, *chatMessageID,
		)
	}
	return tx.Commit()
}

func (s *Store) LookupFeishuMsgLink(feishuMessageID string) (*FeishuMsgLink, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var link FeishuMsgLink
	var chatID sql.NullInt64
	var rawContent sql.NullString
	err := s.db.QueryRow(`
		SELECT l.feishu_message_id, l.session_id, l.segment_id, l.chat_message_id, l.role, m.content
		FROM feishu_msg_links l
		LEFT JOIN server_chat_messages m ON m.id = l.chat_message_id
		WHERE l.feishu_message_id = ?`, feishuMessageID).Scan(
		&link.FeishuMessageID, &link.SessionID, &link.SegmentID, &chatID, &link.Role, &rawContent,
	)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	link.ChatMessageID = nullInt64Ptr(chatID)
	if rawContent.Valid {
		p := CompactInline(rawContent.String, 200)
		link.ContentPreview = &p
	}
	return &link, nil
}

func (s *Store) RecallFeishuHistory(userHash, defaultDayKey string, date *string, segmentSeq *int64, keyword *string, limit int) (string, error) {
	if limit < 1 {
		limit = 1
	}
	if limit > 30 {
		limit = 30
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	kw := ""
	if keyword != nil {
		kw = strings.TrimSpace(*keyword)
	}
	dateTrim := ""
	if date != nil {
		dateTrim = strings.TrimSpace(*date)
	}

	if kw != "" {
		pattern := "%" + kw + "%"
		var rows *sql.Rows
		var err error
		if dateTrim != "" {
			sess := fmt.Sprintf("feishu_%s_%s", userHash, dateTrim)
			rows, err = s.db.Query(`
				SELECT m.session_id, COALESCE(s.day_key, ''), COALESCE(s.seq, 0), m.role, m.content, m.created_at
				FROM server_chat_messages m
				LEFT JOIN feishu_segments s ON s.id = m.segment_id
				WHERE m.session_id = ? AND m.content LIKE ?
				ORDER BY m.id DESC LIMIT ?`, sess, pattern, limit)
		} else {
			exactLegacy := "feishu_" + userHash
			dailyPrefix := fmt.Sprintf("feishu_%s_%%", userHash)
			rows, err = s.db.Query(`
				SELECT m.session_id, COALESCE(s.day_key, ''), COALESCE(s.seq, 0), m.role, m.content, m.created_at
				FROM server_chat_messages m
				LEFT JOIN feishu_segments s ON s.id = m.segment_id
				WHERE (m.session_id = ? OR m.session_id LIKE ?) AND m.content LIKE ?
				ORDER BY m.id DESC LIMIT ?`, exactLegacy, dailyPrefix, pattern, limit)
		}
		if err != nil {
			return "", err
		}
		defer rows.Close()
		type hit struct {
			sess, day, role, content, ts string
			seq                          int64
		}
		var hits []hit
		for rows.Next() {
			var h hit
			if err := rows.Scan(&h.sess, &h.day, &h.seq, &h.role, &h.content, &h.ts); err != nil {
				return "", err
			}
			hits = append(hits, h)
		}
		if len(hits) == 0 {
			return fmt.Sprintf("未找到包含关键词「%s」的飞书历史记录。", kw), nil
		}
		var b strings.Builder
		fmt.Fprintf(&b, "找到 %d 条匹配关键词「%s」的飞书历史记录：\n", len(hits), kw)
		for i := len(hits) - 1; i >= 0; i-- {
			h := hits[i]
			tag := h.sess
			if h.day != "" && h.seq > 0 {
				tag = fmt.Sprintf("%s #%d", h.day, h.seq)
			}
			fmt.Fprintf(&b, "\n[%s | %s | %s]\n%s\n", tag, h.ts, h.role, truncateRunes(h.content, 1200))
		}
		return b.String(), nil
	}

	targetDay := defaultDayKey
	if dateTrim != "" {
		targetDay = dateTrim
	}

	if segmentSeq != nil {
		row := s.db.QueryRow(`
			SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
			       s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
			       (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
			FROM feishu_segments s
			WHERE s.user_hash = ? AND s.day_key = ? AND s.seq = ?`,
			userHash, targetDay, *segmentSeq,
		)
		seg, err := scanFeishuSegment(row)
		if errors.Is(err, sql.ErrNoRows) {
			return fmt.Sprintf("未找到 %s 的话题 #%d。", targetDay, *segmentSeq), nil
		}
		if err != nil {
			return "", err
		}
		rows, err := s.db.Query(`
			SELECT role, content, created_at FROM server_chat_messages
			WHERE segment_id = ? ORDER BY id DESC LIMIT ?`, seg.ID, limit)
		if err != nil {
			return "", err
		}
		defer rows.Close()
		type msg struct{ role, content, ts string }
		var msgs []msg
		for rows.Next() {
			var m msg
			if err := rows.Scan(&m.role, &m.content, &m.ts); err != nil {
				return "", err
			}
			msgs = append(msgs, m)
		}
		if len(msgs) == 0 {
			return fmt.Sprintf("%s 话题 #%d 暂无消息记录。", targetDay, *segmentSeq), nil
		}
		title := seg.Title
		if title == "" {
			title = "未命名"
		}
		var b strings.Builder
		fmt.Fprintf(&b, "【%s 话题 #%d：%s】（共 %d 条，展示最近 %d 条）\n", targetDay, *segmentSeq, title, seg.MsgCount, len(msgs))
		for i := len(msgs) - 1; i >= 0; i-- {
			m := msgs[i]
			fmt.Fprintf(&b, "\n[%s | %s]\n%s\n", m.ts, m.role, truncateRunes(m.content, 2000))
		}
		return b.String(), nil
	}

	rows, err := s.db.Query(`
		SELECT s.id, s.session_id, s.user_hash, s.day_key, s.seq, s.title, s.summary,
		       s.parent_segment_id, s.started_at, s.last_active_at, s.closed,
		       (SELECT COUNT(*) FROM server_chat_messages m WHERE m.segment_id = s.id)
		FROM feishu_segments s
		WHERE s.user_hash = ? AND s.day_key = ?
		ORDER BY s.seq ASC LIMIT ?`, userHash, targetDay, limit)
	if err != nil {
		return "", err
	}
	defer rows.Close()
	var segs []FeishuSegment
	for rows.Next() {
		seg, err := scanFeishuSegment(rows)
		if err != nil {
			return "", err
		}
		segs = append(segs, seg)
	}
	if len(segs) == 0 {
		drows, err := s.db.Query("SELECT DISTINCT day_key FROM feishu_segments WHERE user_hash = ? ORDER BY day_key DESC LIMIT 7", userHash)
		if err == nil {
			defer drows.Close()
			var days []string
			for drows.Next() {
				var d string
				if drows.Scan(&d) == nil {
					days = append(days, d)
				}
			}
			if len(days) > 0 {
				return fmt.Sprintf("%s 暂无飞书会话记录。最近有记录的日期：%s。", targetDay, strings.Join(days, "、")), nil
			}
		}
		return fmt.Sprintf("%s 暂无飞书分段会话记录。", targetDay), nil
	}
	var b strings.Builder
	fmt.Fprintf(&b, "【%s 飞书话题片段列表】（可用 date + segment_seq 查阅详情）：\n", targetDay)
	for _, seg := range segs {
		turns := seg.MsgCount / 2
		if turns < 1 {
			turns = 1
		}
		title := seg.Title
		if title == "" {
			title = "未命名"
		}
		summary := seg.Summary
		if summary == "" {
			summary = "（无）"
		}
		fmt.Fprintf(&b, "- #%d (%s ~ %s, %d轮) 主题：%s | 摘要：%s\n", seg.Seq, seg.StartedAt, seg.LastActiveAt, turns, title, summary)
	}
	return b.String(), nil
}
