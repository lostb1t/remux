//! A yearly window a catalog is in season for, such as December 1 to 26.
//! Outside it the library refresh skips the catalog, so it makes no provider
//! calls, and drops its members, so the collections built on it are empty and
//! leave the browse views until the window opens again.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// A day of the year as month and day, written `MM-DD`. February 29 is
/// allowed; in other years a window that ends on it ends on February 28.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct MonthDay {
    month: u32,
    day: u32,
}

impl MonthDay {
    fn of(date: NaiveDate) -> Self {
        Self {
            month: date.month(),
            day: date.day(),
        }
    }
}

impl FromStr for MonthDay {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("'{s}' is not a day of the year (MM-DD)");
        let (month, day) = s
            .trim()
            .split_once('-')
            .ok_or_else(invalid)?;
        let month: u32 = month
            .parse()
            .map_err(|_| invalid())?;
        let day: u32 = day
            .parse()
            .map_err(|_| invalid())?;
        // 2000 is a leap year, so February 29 is valid here.
        NaiveDate::from_ymd_opt(2000, month, day).ok_or_else(invalid)?;
        Ok(Self { month, day })
    }
}

impl TryFrom<String> for MonthDay {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl fmt::Display for MonthDay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}-{:02}", self.month, self.day)
    }
}

impl From<MonthDay> for String {
    fn from(d: MonthDay) -> Self {
        d.to_string()
    }
}

/// The days of every year from `from` to `to`, both included. A window whose
/// `to` comes before its `from` runs over the new year (`12-15` to `01-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct YearlyWindow {
    pub from: MonthDay,
    pub to: MonthDay,
}

impl YearlyWindow {
    pub fn contains(&self, date: NaiveDate) -> bool {
        let day = MonthDay::of(date);
        if self.from <= self.to {
            self.from <= day && day <= self.to
        } else {
            day >= self.from || day <= self.to
        }
    }
}

/// Whether a catalog with this window (or none) is in season on `date`.
pub fn in_season(window: Option<&YearlyWindow>, date: NaiveDate) -> bool {
    window.is_none_or(|w| w.contains(date))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(from: &str, to: &str) -> YearlyWindow {
        YearlyWindow {
            from: from
                .parse()
                .unwrap(),
            to: to
                .parse()
                .unwrap(),
        }
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn window_within_one_year_includes_both_ends() {
        let christmas = window("12-01", "12-26");
        assert!(!christmas.contains(day(2026, 11, 30)));
        assert!(christmas.contains(day(2026, 12, 1)));
        assert!(christmas.contains(day(2026, 12, 26)));
        assert!(!christmas.contains(day(2026, 12, 27)));
        assert!(!christmas.contains(day(2027, 7, 4)));
    }

    #[test]
    fn window_that_wraps_the_year_end_covers_december_and_january() {
        let holidays = window("12-15", "01-06");
        assert!(holidays.contains(day(2026, 12, 15)));
        assert!(holidays.contains(day(2026, 12, 31)));
        assert!(holidays.contains(day(2027, 1, 1)));
        assert!(holidays.contains(day(2027, 1, 6)));
        assert!(!holidays.contains(day(2027, 1, 7)));
        assert!(!holidays.contains(day(2026, 12, 14)));
        assert!(!holidays.contains(day(2026, 6, 1)));
    }

    #[test]
    fn single_day_window_and_leap_day() {
        let valentines = window("02-14", "02-14");
        assert!(valentines.contains(day(2027, 2, 14)));
        assert!(!valentines.contains(day(2027, 2, 15)));
        let to_leap_day = window("02-20", "02-29");
        assert!(to_leap_day.contains(day(2027, 2, 28)));
        assert!(to_leap_day.contains(day(2028, 2, 29)));
        assert!(!to_leap_day.contains(day(2027, 3, 1)));
    }

    #[test]
    fn no_window_is_always_in_season() {
        assert!(in_season(None, day(2026, 6, 1)));
        assert!(!in_season(Some(&window("10-01", "10-31")), day(2026, 6, 1)));
    }

    #[test]
    fn month_day_parses_and_rejects() {
        assert_eq!(
            "1-5"
                .parse::<MonthDay>()
                .unwrap()
                .to_string(),
            "01-05"
        );
        for bad in ["13-01", "02-30", "00-10", "12", "ab-cd", "04-31"] {
            assert!(
                bad.parse::<MonthDay>()
                    .is_err(),
                "{bad} must not parse"
            );
        }
        let w: YearlyWindow =
            serde_json::from_value(serde_json::json!({"from": "10-01", "to": "11-02"}))
                .unwrap();
        assert_eq!(w, window("10-01", "11-02"));
        assert!(
            serde_json::from_value::<YearlyWindow>(
                serde_json::json!({"from": "10-41", "to": "11-02"})
            )
            .is_err()
        );
    }
}
