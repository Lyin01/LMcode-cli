//! 5-field cron expressions (minute hour day-of-month month day-of-week),
//! evaluated in local time — mirrors `tools/cron/cron-expr.ts`.

use chrono::{DateTime, Datelike, Duration, Local, Timelike};

/// A parsed cron expression.
#[derive(Debug, Clone)]
pub struct CronExpression {
    minutes: FieldSet,
    hours: FieldSet,
    days: FieldSet,
    months: FieldSet,
    weekdays: FieldSet,
}

/// One field: a bitmap over its range plus whether it was `*`.
#[derive(Debug, Clone)]
struct FieldSet {
    values: Vec<bool>,
    any: bool,
}

impl FieldSet {
    fn matches(&self, value: u32) -> bool {
        self.values.get(value as usize).copied().unwrap_or(false)
    }
}

/// Parse error for an invalid expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronParseError(pub String);

impl std::fmt::Display for CronParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid cron expression: {}", self.0)
    }
}

impl std::error::Error for CronParseError {}

impl CronExpression {
    /// Parse a standard 5-field expression.
    pub fn parse(expression: &str) -> Result<Self, CronParseError> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(CronParseError(format!(
                "expected 5 fields (minute hour day-of-month month day-of-week), got {}",
                fields.len()
            )));
        }
        Ok(Self {
            minutes: parse_field(fields[0], 0, 59)?,
            hours: parse_field(fields[1], 0, 23)?,
            days: parse_field(fields[2], 1, 31)?,
            months: parse_field(fields[3], 1, 12)?,
            weekdays: parse_weekdays(fields[4])?,
        })
    }

    /// Whether the expression fires at the given local time (minute
    /// resolution; seconds are ignored).
    pub fn matches(&self, time: &DateTime<Local>) -> bool {
        if !self.minutes.matches(time.minute()) || !self.hours.matches(time.hour()) {
            return false;
        }
        if !self.months.matches(time.month()) {
            return false;
        }
        let day_of_month = self.days.matches(time.day());
        // chrono: Monday = 0 .. Sunday = 6; cron: Sunday = 0 .. Saturday = 6.
        let weekday = time.weekday().num_days_from_sunday();
        let day_of_week = self.weekdays.matches(weekday);
        // Standard cron semantics: when both day fields are restricted they
        // combine with OR, otherwise with AND.
        if self.days.any && self.weekdays.any {
            true
        } else if self.days.any {
            day_of_week
        } else if self.weekdays.any {
            day_of_month
        } else {
            day_of_month || day_of_week
        }
    }

    /// The first matching local time strictly after `from` (minute
    /// resolution). Uses field-by-field skipping across a 5-year horizon so
    /// unsatisfiable dates (e.g. Feb 31) finish in <100 steps and valid
    /// leap-day schedules (Feb 29) are found cleanly.
    pub fn next_after(&self, from: &DateTime<Local>) -> Option<DateTime<Local>> {
        // Truncate seconds/nanoseconds in UTC so autumn DST fallback ambiguous
        // local hours never fail `DateTime<Local>::with_second(0)`.
        let next_utc = (from.with_timezone(&chrono::Utc) + Duration::minutes(1))
            .with_second(0)?
            .with_nanosecond(0)?;
        let mut candidate = next_utc.with_timezone(&Local);
        let horizon = *from + Duration::days(5 * 366);
        let mut guard = 0usize;
        while candidate <= horizon && guard < 10_000 {
            guard += 1;
            if !self.months.matches(candidate.month()) {
                // Jump to the 1st of the next month at 00:00.
                let (next_year, next_month) = if candidate.month() == 12 {
                    (candidate.year() + 1, 1)
                } else {
                    (candidate.year(), candidate.month() + 1)
                };
                candidate = local_ymd_hm(next_year, next_month, 1, 0, 0)?;
                continue;
            }
            let day_of_month = self.days.matches(candidate.day());
            let weekday = candidate.weekday().num_days_from_sunday();
            let day_of_week = self.weekdays.matches(weekday);
            let day_ok = if self.days.any && self.weekdays.any {
                true
            } else if self.days.any {
                day_of_week
            } else if self.weekdays.any {
                day_of_month
            } else {
                day_of_month || day_of_week
            };
            if !day_ok {
                // Jump to the next day at 00:00.
                let next_date = candidate.date_naive().succ_opt()?;
                candidate =
                    local_ymd_hm(next_date.year(), next_date.month(), next_date.day(), 0, 0)?;
                continue;
            }
            if !self.hours.matches(candidate.hour()) {
                // Jump to the next local hour at :00 in UTC so stepping into an
                // ambiguous autumn DST hour never aborts with `None`.
                let mins_to_next_hour = 60 - i64::from(candidate.minute());
                let next_utc = (candidate.with_timezone(&chrono::Utc)
                    + Duration::minutes(mins_to_next_hour))
                .with_second(0)?
                .with_nanosecond(0)?;
                candidate = next_utc.with_timezone(&Local);
                continue;
            }
            if !self.minutes.matches(candidate.minute()) {
                candidate += Duration::minutes(1);
                continue;
            }
            return Some(candidate);
        }
        None
    }
}

fn local_ymd_hm(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Local>> {
    use chrono::TimeZone;
    let naive = chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, 0)?;
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => Some(dt),
        chrono::LocalResult::Ambiguous(early, _) => Some(early),
        chrono::LocalResult::None => {
            // Spring-forward DST gap: step forward by 1 hour.
            let shifted = naive + Duration::hours(1);
            Local.from_local_datetime(&shifted).earliest()
        }
    }
}

fn parse_weekdays(field: &str) -> Result<FieldSet, CronParseError> {
    let mut set = parse_field(field, 0, 7)?;
    // 7 is an alias for Sunday (0).
    if set.values.get(7).copied().unwrap_or(false) {
        set.values[0] = true;
    }
    set.values.truncate(7);
    Ok(set)
}

fn parse_field(field: &str, min: u32, max: u32) -> Result<FieldSet, CronParseError> {
    let any = field == "*";
    let mut values = vec![false; (max + 1) as usize];
    for part in field.split(',') {
        let (range, step, has_step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step
                    .parse()
                    .map_err(|_| CronParseError(format!("bad step in `{part}`")))?;
                if step == 0 {
                    return Err(CronParseError(format!("zero step in `{part}`")));
                }
                (range, step, true)
            }
            None => (part, 1, false),
        };
        let (start, end) = if range == "*" {
            (min, max)
        } else if let Some((start, end)) = range.split_once('-') {
            let start: u32 = start
                .parse()
                .map_err(|_| CronParseError(format!("bad range start in `{part}`")))?;
            let end: u32 = end
                .parse()
                .map_err(|_| CronParseError(format!("bad range end in `{part}`")))?;
            (start, end)
        } else {
            let value: u32 = range
                .parse()
                .map_err(|_| CronParseError(format!("bad value in `{part}`")))?;
            if has_step {
                (value, max)
            } else {
                (value, value)
            }
        };
        if start < min || end > max || start > end {
            return Err(CronParseError(format!("`{part}` out of range {min}-{max}")));
        }
        let mut value = start;
        while value <= end {
            values[value as usize] = true;
            let Some(next) = value.checked_add(step) else {
                break;
            };
            value = next;
        }
    }
    Ok(FieldSet { values, any })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid local time")
    }

    #[test]
    fn parses_and_rejects_bad_expressions() {
        assert!(CronExpression::parse("*/5 * * * *").is_ok());
        assert!(CronExpression::parse("0 9 * * 1-5").is_ok());
        assert!(CronExpression::parse("3 9 15 6 *").is_ok());
        assert!(CronExpression::parse("bad").is_err());
        assert!(CronExpression::parse("60 * * * *").is_err());
        assert!(CronExpression::parse("* 24 * * *").is_err());
        assert!(CronExpression::parse("*/0 * * * *").is_err());
        assert!(CronExpression::parse("* * 0 * *").is_err());
        assert!(CronExpression::parse("* * * 13 *").is_err());
    }

    #[test]
    fn matches_minute_hour_and_month() {
        let expr = CronExpression::parse("30 14 * * *").unwrap();
        assert!(expr.matches(&local(2026, 10, 8, 14, 30)));
        assert!(!expr.matches(&local(2026, 10, 8, 14, 31)));
        assert!(!expr.matches(&local(2026, 10, 8, 15, 30)));
    }

    #[test]
    fn weekday_ranges_use_cron_numbering() {
        // Weekdays at 9:05 — 2026-10-08 is a Thursday.
        let expr = CronExpression::parse("5 9 * * 1-5").unwrap();
        assert!(expr.matches(&local(2026, 10, 8, 9, 5)));
        // 2026-10-10 is a Saturday.
        assert!(!expr.matches(&local(2026, 10, 10, 9, 5)));
        // Sunday can be 0 or 7.
        let sunday = CronExpression::parse("5 9 * * 7").unwrap();
        assert!(sunday.matches(&local(2026, 10, 11, 9, 5)));
    }

    #[test]
    fn day_fields_combine_with_or_when_restricted() {
        // Both day-of-month and day-of-week restricted → OR.
        let expr = CronExpression::parse("0 0 15 * 5").unwrap();
        assert!(expr.matches(&local(2026, 10, 15, 0, 0))); // 15th (a Thursday)
        assert!(expr.matches(&local(2026, 10, 9, 0, 0))); // a Friday
        assert!(!expr.matches(&local(2026, 10, 8, 0, 0))); // Thursday, not 15th
    }

    #[test]
    fn next_after_advances_to_the_next_match() {
        let expr = CronExpression::parse("*/5 * * * *").unwrap();
        let from = local(2026, 10, 8, 10, 2);
        let next = expr.next_after(&from).unwrap();
        assert_eq!((next.hour(), next.minute()), (10, 5));

        // Steps to the next day when the hour has passed.
        let daily = CronExpression::parse("57 8 * * *").unwrap();
        let from = local(2026, 10, 8, 10, 0);
        let next = daily.next_after(&from).unwrap();
        assert_eq!((next.day(), next.hour(), next.minute()), (9, 8, 57));
    }

    #[test]
    fn parse_field_handles_huge_step_without_overflow_and_supports_start_step_ranges() {
        let huge = CronExpression::parse("5-10/4294967295 * * * *").unwrap();
        assert!(huge.matches(&local(2026, 10, 8, 10, 5)));
        assert!(!huge.matches(&local(2026, 10, 8, 10, 0)));
        assert!(!huge.matches(&local(2026, 10, 8, 10, 4)));

        let start_step = CronExpression::parse("5/15 * * * *").unwrap();
        assert!(start_step.matches(&local(2026, 10, 8, 10, 5)));
        assert!(start_step.matches(&local(2026, 10, 8, 10, 20)));
        assert!(start_step.matches(&local(2026, 10, 8, 10, 35)));
        assert!(start_step.matches(&local(2026, 10, 8, 10, 50)));
        assert!(!start_step.matches(&local(2026, 10, 8, 10, 0)));
    }
}
