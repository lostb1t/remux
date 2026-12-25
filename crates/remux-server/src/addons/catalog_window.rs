//! A yearly window a catalog is in season for, such as December 1 to 26, set
//! per catalog like its cap. Outside it the library refresh skips the
//! catalog, so it makes no provider calls, and drops its members, so the
//! collections built on it are empty and leave the browse views until the
//! window opens again.

use chrono::NaiveDate;
pub use remux_sdks::remux::YearlyWindow;

/// Whether a catalog with this window (or none) is in season on `date`.
pub fn in_season(window: Option<&YearlyWindow>, date: NaiveDate) -> bool {
    window.is_none_or(|w| w.contains(date))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_window_is_always_in_season() {
        let day = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        assert!(in_season(None, day));
        let october = YearlyWindow {
            from: "10-01"
                .parse()
                .unwrap(),
            to: "10-31"
                .parse()
                .unwrap(),
        };
        assert!(!in_season(Some(&october), day));
    }
}
