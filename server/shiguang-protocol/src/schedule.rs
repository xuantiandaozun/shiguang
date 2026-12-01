use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTarget {
    /// 服务端 7x24 执行（云运维、CLI 巡检、飞书日报、网页监控）
    Server,
    /// 指定本机设备执行（整理桌面、本机软件、本机浏览器扩展、本机目录）
    LocalDevice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MisfirePolicy {
    Skip,
    RunOnceOnOnline,
    NotifyMissed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyPolicy {
    Silent,
    OnFailure,
    AlwaysDesktop,
    Webhook,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub prompt: String,
    /// 标准 5 字段 Cron 表达式（分 时 日 月 周，如 "0 9 * * 1-5"）
    pub cron_expr: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    pub execution_target: ExecutionTarget,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub target_device_name: Option<String>,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    #[serde(default = "default_misfire")]
    pub misfire_policy: MisfirePolicy,
    #[serde(default = "default_notify")]
    pub notify_policy: NotifyPolicy,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub run_count: i64,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default)]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_timezone() -> String {
    "Asia/Shanghai".into()
}
fn default_misfire() -> MisfirePolicy {
    MisfirePolicy::Skip
}
fn default_notify() -> NotifyPolicy {
    NotifyPolicy::AlwaysDesktop
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRunRecord {
    pub id: String,
    pub job_id: String,
    #[serde(default)]
    pub job_name: String,
    /// "server" | "local_device"
    pub runner_type: String,
    #[serde(default)]
    pub device_id: String,
    /// "running" | "success" | "error" | "missed"
    pub status: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub output: String,
    pub started_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
}

/// 根据任务 Prompt 与所需能力给出推荐执行归属（服务端 vs 本机）
pub fn suggest_execution_target(prompt: &str, capabilities: &[String]) -> ExecutionTarget {
    let lower = prompt.to_lowercase();
    let local_hints = [
        "桌面", "本机", "本地文件", "下载目录", "微信", "钉钉", "记事本",
        "office", "word", "excel", "浏览器扩展", "截图", "录屏", "c:\\", "d:\\",
    ];
    if capabilities.iter().any(|c| matches!(c.as_str(), "desktop" | "organizer" | "browser_ext" | "file_index" | "office")) {
        return ExecutionTarget::LocalDevice;
    }
    if local_hints.iter().any(|h| lower.contains(h)) {
        return ExecutionTarget::LocalDevice;
    }
    ExecutionTarget::Server
}

fn parse_cron_field(expr: &str, min: u32, max: u32) -> Result<Vec<u32>, String> {
    let mut vals = Vec::new();
    for part in expr.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("空的 cron 字段".into());
        }
        let (range_part, step) = if let Some((l, r)) = part.split_once('/') {
            let s: u32 = r.parse().map_err(|_| format!("无效步长: {r}"))?;
            if s == 0 {
                return Err("cron 步长不能为 0".into());
            }
            (l, s)
        } else {
            (part, 1)
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let s: u32 = a.parse().map_err(|_| format!("无效范围起点: {a}"))?;
            let e: u32 = b.parse().map_err(|_| format!("无效范围终点: {b}"))?;
            (s, e)
        } else {
            let v: u32 = range_part.parse().map_err(|_| format!("无效数值: {range_part}"))?;
            if step > 1 {
                (v, max)
            } else {
                (v, v)
            }
        };
        if start < min || end > max || start > end {
            return Err(format!("cron 数值越界: {part} (允许 {min}-{max})"));
        }
        let mut cur = start;
        while cur <= end {
            if !vals.contains(&cur) {
                vals.push(cur);
            }
            cur += step;
        }
    }
    vals.sort_unstable();
    Ok(vals)
}

/// 计算标准 5 字段 Cron 在指定 IANA 时区下、晚于 `after_utc` 的下一次触发时间（RFC3339 UTC 字符串）。
pub fn next_cron_run_utc(
    cron_expr: &str,
    timezone: &str,
    after_utc: DateTime<Utc>,
) -> Result<DateTime<Utc>, String> {
    let fields: Vec<&str> = cron_expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!("Cron 表达式必须是 5 段（分 时 日 月 周），当前: {cron_expr}"));
    }
    let minutes = parse_cron_field(fields[0], 0, 59)?;
    let hours = parse_cron_field(fields[1], 0, 23)?;
    let days = parse_cron_field(fields[2], 1, 31)?;
    let months = parse_cron_field(fields[3], 1, 12)?;
    let mut weekdays = parse_cron_field(fields[4], 0, 7)?;
    if weekdays.contains(&7) {
        if !weekdays.contains(&0) {
            weekdays.push(0);
        }
        weekdays.retain(|&w| w != 7);
    }
    let tz: Tz = timezone
        .parse()
        .unwrap_or(chrono_tz::Asia::Shanghai);

    // 从 after_utc 的下一整分钟开始扫描（最多 366 天，按天/时跳步，开销极低）
    let start_local = after_utc.with_timezone(&tz) + Duration::minutes(1);
    let mut cur = tz
        .with_ymd_and_hms(
            start_local.year(),
            start_local.month(),
            start_local.day(),
            start_local.hour(),
            start_local.minute(),
            0,
        )
        .earliest()
        .ok_or_else(|| "时区时间构造失败".to_string())?;

    let dom_wild = fields[2] == "*";
    let dow_wild = fields[4] == "*";
    let limit = after_utc + Duration::days(366);

    while cur.with_timezone(&Utc) <= limit {
        if !months.contains(&cur.month()) {
            let (ny, nm) = if cur.month() == 12 {
                (cur.year() + 1, 1)
            } else {
                (cur.year(), cur.month() + 1)
            };
            cur = tz
                .with_ymd_and_hms(ny, nm, 1, 0, 0, 0)
                .earliest()
                .ok_or_else(|| "推进月份失败".to_string())?;
            continue;
        }
        let dom_ok = days.contains(&cur.day());
        let dow = cur.weekday().num_days_from_sunday();
        let dow_ok = weekdays.contains(&dow);
        let day_match = match (dom_wild, dow_wild) {
            (true, true) => true,
            (false, true) => dom_ok,
            (true, false) => dow_ok,
            (false, false) => dom_ok || dow_ok,
        };
        if !day_match {
            let next_day = (cur + Duration::days(1)).date_naive();
            cur = tz
                .with_ymd_and_hms(next_day.year(), next_day.month(), next_day.day(), 0, 0, 0)
                .earliest()
                .ok_or_else(|| "推进日期失败".to_string())?;
            continue;
        }
        if !hours.contains(&cur.hour()) {
            cur = cur + Duration::hours(1) - Duration::minutes(cur.minute() as i64);
            continue;
        }
        if !minutes.contains(&cur.minute()) {
            cur = cur + Duration::minutes(1);
            continue;
        }
        return Ok(cur.with_timezone(&Utc));
    }
    Err("未来一年内无匹配的触发时间".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_shanghai_timezone() {
        // 2026-12-01 00:30 UTC == 2026-12-01 08:30 Asia/Shanghai
        let base = Utc.with_ymd_and_hms(2026, 12, 1, 0, 30, 0).unwrap();
        let next = next_cron_run_utc("0 9 * * *", "Asia/Shanghai", base).unwrap();
        // 09:00 Asia/Shanghai == 01:00 UTC
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 12, 1, 1, 0, 0).unwrap());
    }

    #[test]
    fn suggest_target_distinguishes_local_vs_server() {
        assert_eq!(
            suggest_execution_target("每天早上9点用阿里云CLI查账单并发飞书", &["cli:aliyun".into()]),
            ExecutionTarget::Server
        );
        assert_eq!(
            suggest_execution_target("每周五下午整理本机桌面文件", &[]),
            ExecutionTarget::LocalDevice
        );
    }
}
