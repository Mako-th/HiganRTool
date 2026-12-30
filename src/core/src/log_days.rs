//! 日付の計算と、`logs\`の古いログを消すかどうかの判定。
//! DLLのログ（`dll_…`）とローダーのログ（`loader_…`）を同じ日数で消すために1か所に置く。

use std::time::{SystemTime, UNIX_EPOCH};

/// `logs\`にログを残す日数。3日前のログは残し、4日前から消す。日付はファイル名で見る。消すのは起動するたび。
pub const KEEP_LOG_DAYS: i64 = 3;

/// 1970-01-01を0とする通算日。グレゴリオ暦で数える。
pub fn day_number(year: i64, month: i64, day: i64) -> i64 {
    // 3月を年の始まりとして数える。うるう日が年の最後に来るので月の始まりまでの日数を1つの式で出せる。
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    // 146,097 = 400年の日数、719,468 = 0年3月1日から1970年1月1日までの日数。
    era * 146_097 + doe - 719_468
}

/// `day_number`の逆。通算日を（年, 月, 日）にする。確保しない。
pub fn date_of(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// `t`をUTCの（年, 月, 日, 時, 分, 秒）にする。1970年より前の時刻は1970-01-01 00:00:00にする。
pub fn utc_parts(t: SystemTime) -> (i64, u32, u32, u64, u64, u64) {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (year, month, day) = date_of((secs / 86_400) as i64);
    let rem = secs % 86_400;
    (year, month, day, rem / 3_600, rem / 60 % 60, rem % 60)
}

/// ファイル名に使うUTCの`YYYYMMDD_HHMMSS`。
pub fn utc_stamp(t: SystemTime) -> String {
    let (y, m, d, hour, min, sec) = utc_parts(t);
    format!("{y:04}{m:02}{d:02}_{hour:02}{min:02}{sec:02}")
}

/// ファイル名の`YYYYMMDD`を（年, 月, 日）にする。
/// ASCIIの数字8文字でないものと、月が1〜12・日が1〜31の外のものは`None`。その月にある日かどうかまでは見ない。
pub fn parse_date8(digits: &str) -> Option<(i64, i64, i64)> {
    if digits.len() != 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = |r: std::ops::Range<usize>| digits[r].parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(4..6)?, num(6..8)?);
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

/// `date`のログを消してよいかどうか。`today`から`keep_days`日より前ならtrue。
/// 日付が今日より先のログは残す（PCの時計を戻したときなど）。日付はどちらも（年, 月, 日）。
pub fn is_expired(today: (i64, i64, i64), date: (i64, i64, i64), keep_days: i64) -> bool {
    let now = day_number(today.0, today.1, today.2);
    now - day_number(date.0, date.1, date.2) > keep_days
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_numbers_count_across_months_years_and_leap_days() {
        assert_eq!(day_number(1970, 1, 1), 0);
        assert_eq!(day_number(2026, 10, 14) - day_number(2026, 10, 13), 1);
        // 2028は閏年（2/29がある）、2100は閏年ではない。
        assert_eq!(day_number(2028, 3, 1) - day_number(2028, 2, 28), 2);
        assert_eq!(day_number(2100, 3, 1) - day_number(2100, 2, 28), 1);
        assert_eq!(day_number(2027, 1, 1) - day_number(2026, 12, 31), 1);
    }

    /// 1600年から2500年までの全部の日を日付に直して戻す。同じ日に戻り、日付が前の日より後になることを見る。
    #[test]
    fn every_day_turns_into_a_date_and_back() {
        let (first, last) = (day_number(1600, 1, 1), day_number(2500, 12, 31));
        assert_eq!(date_of(0), (1970, 1, 1));
        assert_eq!(date_of(first), (1600, 1, 1));
        assert_eq!(date_of(last), (2500, 12, 31));
        let mut before = date_of(first - 1);
        for n in first..=last {
            let (y, m, d) = date_of(n);
            assert_eq!(day_number(y, i64::from(m), i64::from(d)), n);
            assert!(
                (1..=12).contains(&m) && (1..=31).contains(&d),
                "{y}-{m}-{d}"
            );
            assert!((y, m, d) > before, "{y}-{m}-{d}");
            before = (y, m, d);
        }
    }

    #[test]
    fn a_time_is_split_and_stamped_in_utc() {
        let at = |s: u64| UNIX_EPOCH + std::time::Duration::from_secs(s);
        assert_eq!(utc_parts(at(951_827_696)), (2000, 2, 29, 12, 34, 56));
        assert_eq!(utc_stamp(at(951_827_696)), "20000229_123456");
        assert_eq!(utc_stamp(at(0)), "19700101_000000");
        let before_epoch = UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(utc_stamp(before_epoch), "19700101_000000");
    }

    #[test]
    fn a_date_is_read_only_from_eight_digits_with_a_real_month_and_day() {
        assert_eq!(parse_date8("20261014"), Some((2026, 10, 14)));
        for bad in [
            "2026101",
            "202610145",
            "2026101a",
            "20261310",
            "20261000",
            "20261032",
            "２０２６１０１４",
            "",
        ] {
            assert_eq!(parse_date8(bad), None, "{bad}");
        }
    }

    /// 未来の日付は消さず、月をまたいでも日数を数え違えない。
    #[test]
    fn the_fourth_day_back_is_the_first_to_expire() {
        assert_eq!(KEEP_LOG_DAYS, 3);
        let today = (2026, 10, 14);
        assert!(!is_expired(today, (2026, 10, 14), KEEP_LOG_DAYS));
        assert!(!is_expired(today, (2026, 10, 11), KEEP_LOG_DAYS));
        assert!(is_expired(today, (2026, 10, 10), KEEP_LOG_DAYS));
        assert!(is_expired(today, (2026, 9, 30), KEEP_LOG_DAYS));
        assert!(!is_expired(today, (2026, 10, 15), KEEP_LOG_DAYS), "未来");
        assert!(!is_expired((2027, 1, 1), (2026, 12, 29), KEEP_LOG_DAYS));
        assert!(is_expired((2027, 1, 1), (2026, 12, 28), KEEP_LOG_DAYS));
    }
}
