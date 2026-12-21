use std::sync::LazyLock;
use std::time::Duration;

use jiff::{Timestamp, ZonedDateTime};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Default, Serialize)]
struct Window {
    used_percent: Option<f64>,
    reset_label: Option<String>,
    reset_at: Option<String>,
}

pub(super) async fn read_visible_panel(space: &str, target: Option<&str>) -> i32 {
    match crate::ego_bridge::run_state_in_space(
        space,
        "readQuota",
        json!({"targetId": target}),
        Duration::from_secs(30),
    )
    .await
    {
        Ok(raw) => {
            println!("{}", panel_status(&raw, Timestamp::now()));
            0
        }
        Err(error) => {
            eprintln!("gemlatch task quota: {error}");
            1
        }
    }
}

fn panel_status(raw: &Value, now: Timestamp) -> Value {
    static PERCENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:已使用\s*([0-9.]+)\s*%|([0-9.]+)\s*%\s*used)$").unwrap()
    });
    let timezone = raw["timeZone"]
        .as_str()
        .and_then(|name| jiff::tz::TimeZone::get(name).ok());
    let local = timezone.map(|zone| ZonedDateTime::new(now, zone));
    let mut current = Window::default();
    let mut weekly = Window::default();
    let mut section = None;
    for line in raw["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        match line.to_ascii_lowercase().as_str() {
            "当前用量" | "当前限额" | "current usage" => section = Some(false),
            "每周限额" | "weekly usage" | "weekly limit" => section = Some(true),
            _ => {
                if let Some(weekly_section) = section {
                    let window = if weekly_section {
                        &mut weekly
                    } else {
                        &mut current
                    };
                    if let Some(percent) = PERCENT.captures(line) {
                        window.used_percent = percent
                            .get(1)
                            .or_else(|| percent.get(2))
                            .and_then(|value| value.as_str().parse().ok())
                            .filter(|value| (0.0..=100.0).contains(value));
                    } else if line.starts_with("重置时间")
                        || line.to_ascii_lowercase().starts_with("reset")
                        || line.to_ascii_lowercase().starts_with("refresh")
                    {
                        window.reset_label = Some(line.to_owned());
                        window.reset_at = local.as_ref().and_then(|local| parse_reset(line, local));
                    }
                }
            }
        }
    }
    let observed = current.used_percent.is_some()
        || weekly.used_percent.is_some()
        || current.reset_label.is_some()
        || weekly.reset_label.is_some();
    json!({
        "account": crate::runtime_state::quota_scope(),
        "source": "gemini_usage_limits_panel",
        "confidence": if observed { "page_reported" } else { "unknown" },
        "status": if observed { "observed" } else { "unknown" },
        "refreshed": raw["refreshed"].as_bool().unwrap_or(false),
        "observed_at": now.to_string(),
        "page_timezone": raw["timeZone"],
        "reset_timezone": "UTC",
        "current": current,
        "weekly": weekly,
        "model_breakdown": null,
    })
}

fn parse_reset(label: &str, local: &ZonedDateTime) -> Option<String> {
    static CN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"重置时间[：:]\s*(?:(\d{1,2})月\s*(\d{1,2})日\s*)?(上午|下午)?\s*(\d{1,2})[:：](\d{2})\s*$").unwrap()
    });
    let Some(captures) = CN.captures(label) else {
        let seconds = crate::gemini_dom::model_limit_retry_after_sec(
            &format!(
                "limit {}",
                label
                    .to_ascii_lowercase()
                    .replace("resets at ", "resets ")
                    .replace("resets on ", "resets ")
            ),
            local,
        )?;
        return Timestamp::from_second(local.timestamp().as_second() + seconds as i64)
            .ok()
            .map(|time| time.to_string());
    };
    let dated = captures.get(1).is_some();
    let month = captures
        .get(1)
        .and_then(|value| value.as_str().parse().ok())
        .unwrap_or(local.month());
    let day = captures
        .get(2)
        .and_then(|value| value.as_str().parse().ok())
        .unwrap_or(local.day());
    let mut hour: i8 = captures[4].parse().ok()?;
    if let Some(marker) = captures.get(3) {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if marker.as_str() == "下午" { 12 } else { 0 };
    }
    let minute = captures[5].parse().ok()?;
    let year = if local.month() == 12 && month == 1 {
        local.year().checked_add(1)?
    } else {
        local.year()
    };
    let mut date = jiff::civil::DateTime::new(year, month, day, hour, minute, 0, 0).ok()?;
    let mut reset = date.to_zoned_datetime(local.time_zone().clone()).ok()?;
    if !dated && reset.timestamp() < local.timestamp() {
        date = date.checked_add(jiff::Span::new().days(1)).ok()?;
        reset = date.to_zoned_datetime(local.time_zone().clone()).ok()?;
    }
    (reset.timestamp() >= local.timestamp()).then(|| reset.timestamp().to_string())
}

#[cfg(test)]
#[test]
fn reads_account_windows_and_rolls_a_clock_only_reset_past_midnight() {
    let now = "2026-12-31T15:58:00Z".parse().unwrap();
    let payload = json!({"timeZone": "Asia/Singapore", "lines": [
        "当前用量", "已使用 27%", "重置时间：00:03", "每周限额",
        "重置时间：1月1日14:18", "已使用 79%"
    ]});
    let result = panel_status(&payload, now);
    assert_eq!(result["current"]["used_percent"], 27.0);
    assert_eq!(result["current"]["reset_at"], "2026-12-31T16:03:00Z");
    assert_eq!(result["weekly"]["used_percent"], 79.0);
    assert_eq!(result["weekly"]["reset_at"], "2027-01-01T06:18:00Z");
    assert!(result["model_breakdown"].is_null());
    assert_eq!(panel_status(&Value::Null, now)["status"], "unknown");
}
