//! Small deterministic helpers shared by node executors: UTC date rendering
//! and `{{template}}` substitution.

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the UNIX epoch (clamped to `i64`).
pub fn unix_ms_now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(_) => 0,
    }
}

/// Seconds since the UNIX epoch (clamped to `i64`).
pub fn unix_secs_now() -> i64 {
    unix_ms_now() / 1000
}

/// `YYYY-MM-DD` in UTC.
pub fn format_date(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Turn arbitrary text into a file-name friendly slug.
pub fn slugify(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    let mut last_dash = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
        if slug.chars().count() >= 60 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "note".to_owned()
    } else {
        slug
    }
}

/// Replace `{{input}}`, `{{date}}` and `{{slug}}`.
pub fn render_template(template: &str, input: &str, date: &str) -> String {
    template
        .replace("{{input}}", input)
        .replace("{{date}}", date)
        .replace("{{slug}}", &slugify(input))
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's `civil_from_days`, shifted to the 0000-03-01 era.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates_are_formatted() {
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(86_400), "1970-01-02");
        assert_eq!(format_date(1_700_000_000), "2023-11-14");
        assert_eq!(format_date(1_735_689_600), "2025-01-01");
    }

    #[test]
    fn negative_time_does_not_panic() {
        assert_eq!(format_date(-86_400), "1969-12-31");
    }

    #[test]
    fn slugs_are_file_safe() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("  План MVP  "), "план-mvp");
        assert_eq!(slugify("***"), "note");
        assert!(slugify(&"a b ".repeat(64)).chars().count() <= 60);
    }

    #[test]
    fn templates_substitute_all_placeholders() {
        let rendered = render_template(
            "# {{slug}}\n{{input}}\n{{date}}",
            "Hello World",
            "2026-01-02",
        );
        assert_eq!(rendered, "# hello-world\nHello World\n2026-01-02");
    }
}
