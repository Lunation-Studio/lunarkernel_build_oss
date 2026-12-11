// SPDX-License-Identifier: Apache-2.0
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::source::version::Date;

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcTime {
    pub epoch: i64,
}

impl UtcTime {
    pub fn from_epoch(epoch: i64) -> Self {
        Self { epoch }
    }

    pub fn now() -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
            .unwrap_or(0);
        Self::from_epoch(secs)
    }

    pub fn date(&self) -> Date {
        Date::from_days(self.epoch.div_euclid(86_400))
    }

    fn seconds_of_day(&self) -> i64 {
        self.epoch.rem_euclid(86_400)
    }

    pub fn compact(&self) -> String {
        let secs = self.seconds_of_day();
        format!(
            "{}T{:02}{:02}{:02}",
            self.date().compact(),
            secs / 3600,
            secs % 3600 / 60,
            secs % 60
        )
    }

    pub fn kernel_timestamp(&self) -> String {
        let date = self.date();
        let secs = self.seconds_of_day();
        let weekday = WEEKDAYS[self.epoch.div_euclid(86_400).rem_euclid(7) as usize];
        format!(
            "{weekday} {} {:>2} {:02}:{:02}:{:02} UTC {}",
            MONTHS[usize::from(date.month) - 1],
            date.day,
            secs / 3600,
            secs % 3600 / 60,
            secs % 60,
            date.year
        )
    }

    pub fn iso(&self) -> String {
        let secs = self.seconds_of_day();
        format!(
            "{}T{:02}:{:02}:{:02}Z",
            self.date(),
            secs / 3600,
            secs % 3600 / 60,
            secs % 60
        )
    }
}

impl fmt::Display for UtcTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.iso())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_date_u() {
        let time = UtcTime::from_epoch(1_749_717_677);
        assert_eq!(time.kernel_timestamp(), "Thu Jun 12 08:41:17 UTC 2025");
        assert_eq!(time.compact(), "20250612T084117");
        assert_eq!(time.iso(), "2025-06-12T08:41:17Z");
        assert_eq!(
            UtcTime::from_epoch(0).kernel_timestamp(),
            "Thu Jan  1 00:00:00 UTC 1970"
        );
        assert_eq!(
            UtcTime::from_epoch(1_751_500_800).kernel_timestamp(),
            "Thu Jul  3 00:00:00 UTC 2025"
        );
    }
}
