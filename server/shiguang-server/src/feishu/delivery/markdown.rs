// Keep space below Feishu's 30 KB cap for the post/card envelope and JSON escaping.
const LIMIT: usize = 23_000;

fn size(text: &str) -> usize {
    serde_json::to_string(text).unwrap().len() - 2
}

fn fence(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let c = line.chars().next()?;
    if !matches!(c, '`' | '~') {
        return None;
    }
    let n = line.bytes().take_while(|&b| b == c as u8).count();
    (n >= 3).then(|| &line[..n])
}

fn table_header(a: &str, b: &str) -> bool {
    a.contains('|')
        && b.contains('|')
        && b.contains('-')
        && b.trim().chars().all(|c| "|:- \t".contains(c))
}

pub(super) fn split(text: &str) -> Vec<String> {
    if size(text) <= LIMIT {
        return vec![text.to_owned()];
    }
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    let mut parts = Vec::new();
    let mut page = String::new();
    let mut used = 0;
    let mut i = 0;
    while i < lines.len() {
        let start = i;
        let mut prefix = String::new();
        let mut suffix = String::new();
        i += 1;
        if let Some(marker) = fence(lines[start]) {
            prefix = lines[start].to_owned();
            suffix = format!("\n{marker}");
            while i < lines.len() {
                let line = lines[i].trim();
                i += 1;
                if line.starts_with(marker)
                    && line.trim_matches(marker.as_bytes()[0] as char).is_empty()
                {
                    break;
                }
            }
        } else if i < lines.len() && table_header(lines[start], lines[i]) {
            prefix = format!("{}{}", lines[start], lines[i]);
            while i < lines.len() && lines[i].contains('|') {
                i += 1;
            }
        } else if !lines[start].trim().is_empty() {
            while i < lines.len()
                && !lines[i].trim().is_empty()
                && fence(lines[i]).is_none()
                && !(i + 1 < lines.len() && table_header(lines[i], lines[i + 1]))
            {
                i += 1;
            }
        }
        let block = lines[start..i].concat();
        let bytes = size(&block);
        if used + bytes > LIMIT && !page.is_empty() {
            if !page.trim().is_empty() {
                parts.push(std::mem::take(&mut page));
            }
            page.clear();
            used = 0;
        }
        if bytes <= LIMIT {
            page.push_str(&block);
            used += bytes;
            continue;
        }
        // A single block exceeds one message. Repeat the table header / code fence on each page.
        if size(&prefix) + size(&suffix) > LIMIT / 2 {
            prefix.clear();
            suffix.clear();
        }
        let limit = LIMIT - size(&suffix);
        for line in &lines[start..i] {
            let len = size(line);
            if used + len > limit
                && used > size(&prefix)
                && !line.trim().is_empty()
                && line.trim() != suffix.trim()
            {
                page.push_str(&suffix);
                parts.push(std::mem::replace(&mut page, prefix.clone()));
                used = size(&prefix);
            }
            if used + len <= limit {
                page.push_str(line);
                used += len;
                continue;
            }
            // UTF-8 safe fallback for a single enormous line.
            for ch in line.chars() {
                let n = match ch {
                    '"' | '\\' | '\n' | '\r' | '\t' => 2,
                    c if c < ' ' => 6,
                    _ => ch.len_utf8(),
                };
                if used + n > limit {
                    page.push_str(&suffix);
                    parts.push(std::mem::replace(&mut page, prefix.clone()));
                    used = size(&prefix);
                }
                page.push(ch);
                used += n;
            }
        }
    }
    if !page.trim().is_empty() {
        parts.push(page);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_blocks_and_limits_wire_size() {
        let table = "|仓库|项目|\n|---|---|\n";
        let md = format!(
            "{}\n\n{table}{}\n```rust\n{}```",
            "测试".repeat(3800),
            "|甲|乙|\n".repeat(4000),
            "println!(\"中文\");\n".repeat(2500)
        );
        let pages = split(&md);
        assert!(pages.len() > 4);
        for p in &pages {
            assert!(size(p) <= LIMIT);
            if p.contains("|甲|") {
                assert!(p.starts_with(table));
            }
            if p.contains("println!") {
                assert!(p.starts_with("```rust\n") && p.trim_end().ends_with("```"));
            }
        }
        assert_eq!(pages.concat().matches("println!").count(), 2500);
        assert_eq!(pages.concat().matches("|甲|").count(), 4000);
        let long = "🚀\"".repeat(12000);
        assert_eq!(split(&long).concat(), long);
    }
}
