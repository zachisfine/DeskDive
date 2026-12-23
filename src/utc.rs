/// Gregorian civil date from Unix days (Howard Hinnant's civil_from_days).
/// March starts the year, placing the leap day at the end of each cycle.
pub(crate) fn civil_date(day: u64) -> (u64, u32, u32) {
    let days = day + 719_468;
    let era = days / 146_097;
    let d = days % 146_097;
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let ordinal = d - (365 * y + y / 4 - y / 100);
    let m = (5 * ordinal + 2) / 153;
    let dom = ordinal - (153 * m + 2) / 5 + 1;
    let month = (m + 2) % 12 + 1;
    let year = era * 400 + y + u64::from(month <= 2);
    (year, month as u32, dom as u32)
}

#[cfg(test)]
mod tests {
    use super::civil_date;

    #[test]
    fn unix_epoch_and_december_2026() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(20_809), (2026, 12, 22));
    }

    #[test]
    fn leap_days() {
        assert_eq!(civil_date(11_016), (2000, 2, 29));
        assert_eq!(civil_date(19_782), (2024, 2, 29));
    }
}
