use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};

/// Parse a daily `HH:MM` schedule (24-hour, UTC).
pub fn parse_schedule_time(value: &str) -> Result<NaiveTime, String> {
    let value = value.trim();
    let (hour, minute) = value
        .split_once(':')
        .ok_or_else(|| format!("schedule time '{value}' must be HH:MM"))?;
    if hour.len() != 2 || minute.len() != 2 {
        return Err(format!("schedule time '{value}' must be HH:MM"));
    }
    let hour: u32 = hour
        .parse()
        .map_err(|_| format!("schedule time '{value}' has an invalid hour"))?;
    let minute: u32 = minute
        .parse()
        .map_err(|_| format!("schedule time '{value}' has an invalid minute"))?;
    if hour > 23 || minute > 59 {
        return Err(format!(
            "schedule time '{value}' is out of range (00:00-23:59)"
        ));
    }
    NaiveTime::from_hms_opt(hour, minute, 0)
        .ok_or_else(|| format!("schedule time '{value}' is invalid"))
}

/// Compute the first daily occurrence of `schedule` strictly after `now` (UTC).
pub fn next_run_after(schedule: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    next_run_after_spec("daily", None, schedule, now)
}

/// Compute the next occurrence of a repeating schedule.
///
/// - `freq`: `daily`, `weekly` or `monthly`.
/// - `day`: weekday index (0 = Sunday … 6 = Saturday) for weekly schedules,
///   day of month (1…31) for monthly schedules, ignored for daily. A day past
///   the end of a short month (e.g. the 31st in February) runs on that month's
///   last day.
/// - `schedule`: UTC start time in `HH:MM`.
pub fn next_run_after_spec(
    freq: &str,
    day: Option<i32>,
    schedule: &str,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, String> {
    let time = parse_schedule_time(schedule)?;
    let now_naive = now.naive_utc();

    let candidate = match freq.trim().to_ascii_lowercase().as_str() {
        "daily" => {
            let mut candidate = now_naive.date().and_time(time);
            if candidate <= now_naive {
                candidate += Duration::days(1);
            }
            candidate
        }
        "weekly" => {
            let target = match day {
                Some(d) if (0..=6).contains(&d) => d as u32,
                _ => {
                    return Err(format!(
                        "weekly schedule needs a day between 0 (Sunday) and 6 (Saturday), got {day:?}"
                    ));
                }
            };
            let today = now_naive.weekday().num_days_from_sunday();
            let delta = (target + 7 - today) % 7;
            let mut candidate =
                (now_naive.date() + Duration::days(delta as i64)).and_time(time);
            if candidate <= now_naive {
                candidate += Duration::days(7);
            }
            candidate
        }
        "monthly" => {
            let requested = match day {
                Some(d) if (1..=31).contains(&d) => d as u32,
                _ => {
                    return Err(format!(
                        "monthly schedule needs a day between 1 and 31, got {day:?}"
                    ));
                }
            };
            let mut year = now_naive.year();
            let mut month = now_naive.month();
            let clamp = |year: i32, month: u32| requested.min(days_in_month(year, month));
            let mut candidate = NaiveDate::from_ymd_opt(year, month, clamp(year, month))
                .expect("valid day within month")
                .and_time(time);
            if candidate <= now_naive {
                if month == 12 {
                    year += 1;
                    month = 1;
                } else {
                    month += 1;
                }
                candidate = NaiveDate::from_ymd_opt(year, month, clamp(year, month))
                    .expect("valid day within month")
                    .and_time(time);
            }
            candidate
        }
        other => {
            return Err(format!(
                "schedule frequency '{other}' must be daily, weekly or monthly"
            ));
        }
    };

    Ok(Utc.from_utc_datetime(&candidate))
}

/// Number of days in `month` (1-based) of `year`.
fn days_in_month(year: i32, month: u32) -> u32 {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
    let next_first = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .expect("valid next month start");
    (next_first - first).num_days() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn at(hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 2, hour, minute, second)
            .unwrap()
    }

    fn date_at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
            .unwrap()
    }

    #[test]
    fn parses_valid_times() {
        assert_eq!(parse_schedule_time("00:00").unwrap().hour(), 0);
        assert_eq!(parse_schedule_time("23:59").unwrap().minute(), 59);
        assert_eq!(parse_schedule_time(" 07:05 ").unwrap().hour(), 7);
    }

    #[test]
    fn rejects_invalid_times() {
        for value in ["", "12", "24:00", "12:60", "1:00", "12:0", "ab:cd"] {
            assert!(parse_schedule_time(value).is_err(), "{value} should be invalid");
        }
    }

    #[test]
    fn next_run_is_today_when_still_ahead() {
        let next = next_run_after("12:00", at(9, 30, 0)).unwrap();
        assert_eq!(next, at(12, 0, 0));
    }

    #[test]
    fn next_run_is_tomorrow_when_time_passed() {
        let next = next_run_after("09:00", at(9, 30, 0)).unwrap();
        assert_eq!(next, at(9, 0, 0) + Duration::days(1));
    }

    #[test]
    fn next_run_is_tomorrow_at_exact_time() {
        let next = next_run_after("12:00", at(12, 0, 0)).unwrap();
        assert_eq!(next, at(12, 0, 0) + Duration::days(1));
    }

    // 2026-11-02 is a Monday (weekday 1).
    #[test]
    fn weekly_runs_on_selected_weekday() {
        // Wednesday (3) still ahead this week.
        let next = next_run_after_spec("weekly", Some(3), "09:00", at(8, 0, 0)).unwrap();
        assert_eq!(next, date_at(2026, 11, 4, 9, 0));
        // Sunday (0) wraps to the following week.
        let next = next_run_after_spec("weekly", Some(0), "09:00", at(8, 0, 0)).unwrap();
        assert_eq!(next, date_at(2026, 11, 8, 9, 0));
        // Same weekday but time already passed → next week.
        let next = next_run_after_spec("weekly", Some(1), "09:00", at(10, 0, 0)).unwrap();
        assert_eq!(next, date_at(2026, 11, 9, 9, 0));
    }

    #[test]
    fn monthly_rolls_to_next_month() {
        let next = next_run_after_spec("monthly", Some(15), "03:00", at(9, 0, 0)).unwrap();
        assert_eq!(next, date_at(2026, 11, 15, 3, 0));
        let next = next_run_after_spec("monthly", Some(1), "03:00", at(9, 0, 0)).unwrap();
        assert_eq!(next, date_at(2026, 12, 1, 3, 0));
        // December rolls into the next year.
        let next = next_run_after_spec(
            "monthly",
            Some(1),
            "03:00",
            date_at(2026, 12, 15, 9, 0),
        )
        .unwrap();
        assert_eq!(next, date_at(2027, 1, 1, 3, 0));
    }

    #[test]
    fn monthly_day_is_clamped_to_short_months() {
        // The 31st in February runs on the 28th (2027 is not a leap year).
        let next = next_run_after_spec(
            "monthly",
            Some(31),
            "03:00",
            date_at(2027, 2, 1, 0, 0),
        )
        .unwrap();
        assert_eq!(next, date_at(2027, 2, 28, 3, 0));
    }

    #[test]
    fn rejects_invalid_frequency_and_day() {
        assert!(next_run_after_spec("yearly", None, "03:00", at(0, 0, 0)).is_err());
        assert!(next_run_after_spec("weekly", None, "03:00", at(0, 0, 0)).is_err());
        assert!(next_run_after_spec("weekly", Some(7), "03:00", at(0, 0, 0)).is_err());
        assert!(next_run_after_spec("monthly", Some(0), "03:00", at(0, 0, 0)).is_err());
    }
}
