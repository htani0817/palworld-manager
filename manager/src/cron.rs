//! cron 式（分 時 日 月 曜）の解析と、次の実行時刻の計算。
//!
//! - `Mode::Aps`: 定期再起動用。APScheduler と同じく「日」と「曜」は両方とも一致が必要。
//!   曜日は mon〜sun の名前だけ受け付ける（数字は Python 版と同じく拒否）。
//! - `Mode::Std`: バックアップ用の一般的な cron。日と曜が両方指定されたときはどちらか一致で実行。
//!   曜日は 0〜7（0 と 7 は日曜）か sun〜sat。

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Timelike};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Aps,
    Std,
}

#[derive(Clone, Debug)]
pub struct Cron {
    minutes: u64,
    hours: u32,
    /// bit 1〜31
    days: u32,
    /// bit 1〜12
    months: u16,
    /// bit 0=月 … 6=日
    dows: u8,
    day_star: bool,
    dow_star: bool,
    mode: Mode,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const DOWS_MON: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn name_index(s: &str, names: &[&str]) -> Option<u32> {
    names.iter().position(|n| n.eq_ignore_ascii_case(s)).map(|i| i as u32)
}

/// 1 フィールドを解析して、該当する値の集合（ビット）を返す。
/// `value` は 1 要素を数値にする関数（範囲外や不正は Err）。
fn parse_field(
    field: &str,
    min: u32,
    max: u32,
    label: &str,
    value: &dyn Fn(&str) -> Result<u32, String>,
) -> Result<(u64, bool), String> {
    let mut bits: u64 = 0;
    let star = field == "*";
    for part in field.split(',') {
        if part.is_empty() {
            return Err(format!("{label}の指定が不正です: {field}"));
        }
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u32 = s.parse().map_err(|_| format!("{label}の間隔が不正です: {part}"))?;
                if step == 0 {
                    return Err(format!("{label}の間隔は 1 以上にしてください: {part}"));
                }
                (r, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a)?, value(b)?)
        } else {
            let v = value(range)?;
            // 「5/10」のような書き方は 5 から最大値まで
            if part.contains('/') { (v, max) } else { (v, v) }
        };
        if lo > hi {
            return Err(format!("{label}の範囲が逆順です: {part}"));
        }
        let mut v = lo;
        while v <= hi {
            bits |= 1u64 << v;
            v += step;
        }
    }
    Ok((bits, star))
}

fn number(s: &str, min: u32, max: u32, label: &str) -> Result<u32, String> {
    let v: u32 = s.parse().map_err(|_| format!("{label}の値が不正です: {s}"))?;
    if v < min || v > max {
        return Err(format!("{label}は {min}〜{max} で指定してください: {s}"));
    }
    Ok(v)
}

impl Cron {
    pub fn parse(expr: &str, mode: Mode) -> Result<Cron, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err("cron 式は「分 時 日 月 曜」の5フィールドで指定してください".into());
        }
        let (minutes, _) = parse_field(fields[0], 0, 59, "分", &|s| number(s, 0, 59, "分"))?;
        let (hours, _) = parse_field(fields[1], 0, 23, "時", &|s| number(s, 0, 23, "時"))?;
        let (days, day_star) = parse_field(fields[2], 1, 31, "日", &|s| number(s, 1, 31, "日"))?;
        let (months, _) = parse_field(fields[3], 1, 12, "月", &|s| {
            if let Some(i) = name_index(s, &MONTHS) {
                return Ok(i + 1);
            }
            number(s, 1, 12, "月")
        })?;
        let dow_field = fields[4];
        let (dows, dow_star) = match mode {
            Mode::Aps => {
                if dow_field != "*" && dow_field.chars().any(|c| c.is_ascii_digit()) {
                    return Err("曜日は数字ではなく mon〜sun で指定してください（* は可）".into());
                }
                let (b, star) = parse_field(dow_field, 0, 6, "曜日", &|s| {
                    name_index(s, &DOWS_MON).ok_or_else(|| format!("曜日の値が不正です: {s}"))
                })?;
                (b as u8, star)
            }
            Mode::Std => {
                // 一般的な cron の 0=日曜 を、内部の 0=月曜 に直す
                let (b, star) = parse_field(dow_field, 0, 7, "曜日", &|s| {
                    if let Some(i) = name_index(s, &["sun", "mon", "tue", "wed", "thu", "fri", "sat"]) {
                        return Ok(i);
                    }
                    number(s, 0, 7, "曜日")
                })?;
                let mut out = 0u8;
                for sun_based in 0..=7u32 {
                    if b & (1 << sun_based) != 0 {
                        let mon_based = (sun_based + 6) % 7;
                        out |= 1 << mon_based;
                    }
                }
                (out, star)
            }
        };
        if minutes == 0 || hours == 0 || days == 0 || months == 0 || dows == 0 {
            return Err("cron 式に一致する時刻がありません".into());
        }
        Ok(Cron {
            minutes,
            hours: hours as u32,
            days: days as u32,
            months: months as u16,
            dows,
            day_star,
            dow_star,
            mode,
        })
    }

    fn day_matches(&self, d: NaiveDate) -> bool {
        let dom = self.days & (1 << d.day()) != 0;
        let dow = self.dows & (1 << d.weekday().num_days_from_monday()) != 0;
        match self.mode {
            Mode::Aps => dom && dow,
            Mode::Std => {
                if !self.day_star && !self.dow_star {
                    dom || dow
                } else {
                    dom && dow
                }
            }
        }
    }

    /// `after` より後（分単位）で最初に一致する時刻。5 年先まで見つからなければ None。
    pub fn next_after<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let tz = after.timezone();
        let local = after.naive_local();
        let mut t: NaiveDateTime = local.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
        let limit = t + Duration::days(366 * 5);
        while t < limit {
            if self.months & (1 << t.month()) == 0 {
                // 翌月の 1 日 0:00 へ
                let (y, m) = if t.month() == 12 { (t.year() + 1, 1) } else { (t.year(), t.month() + 1) };
                t = NaiveDate::from_ymd_opt(y, m, 1)?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            if !self.day_matches(t.date()) {
                t = t.date().succ_opt()?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            if self.hours & (1 << t.hour()) == 0 {
                t = t.date().and_hms_opt(t.hour(), 0, 0)? + Duration::hours(1);
                continue;
            }
            if self.minutes & (1 << t.minute()) == 0 {
                t += Duration::minutes(1);
                continue;
            }
            match tz.from_local_datetime(&t) {
                chrono::LocalResult::Single(d) => return Some(d),
                chrono::LocalResult::Ambiguous(a, _) => return Some(a),
                // 夏時間で存在しない時刻は飛ばす
                chrono::LocalResult::None => t += Duration::minutes(1),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::Asia::Tokyo;

    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<chrono_tz::Tz> {
        Tokyo.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap()
    }

    #[test]
    fn daily_and_weekday() {
        let c = Cron::parse("0 5 * * *", Mode::Aps).unwrap();
        assert_eq!(c.next_after(&at(2026, 12, 4, 4, 59)).unwrap(), at(2026, 12, 4, 5, 0));
        assert_eq!(c.next_after(&at(2026, 12, 4, 5, 0)).unwrap(), at(2026, 12, 5, 5, 0));
        // 2026-12-04 は金曜
        let c = Cron::parse("30 4 * * mon,thu", Mode::Aps).unwrap();
        assert_eq!(c.next_after(&at(2026, 12, 4, 0, 0)).unwrap(), at(2026, 12, 7, 4, 30));
        let c = Cron::parse("*/15 * * * *", Mode::Aps).unwrap();
        assert_eq!(c.next_after(&at(2026, 12, 4, 0, 16)).unwrap(), at(2026, 12, 4, 0, 30));
    }

    #[test]
    fn aps_rejects_numeric_dow_and_and_semantics() {
        assert!(Cron::parse("0 5 * * 1", Mode::Aps).is_err());
        assert!(Cron::parse("0 5 * *", Mode::Aps).is_err());
        // APS: 1 日かつ月曜 → 2027-02-01（月）
        let c = Cron::parse("0 0 1 * mon", Mode::Aps).unwrap();
        assert_eq!(c.next_after(&at(2026, 12, 4, 0, 0)).unwrap(), at(2027, 2, 1, 0, 0));
        // Std: 1 日または日曜 → 2026-12-06（日）
        let c = Cron::parse("0 0 1 * 0", Mode::Std).unwrap();
        assert_eq!(c.next_after(&at(2026, 12, 4, 0, 0)).unwrap(), at(2026, 12, 6, 0, 0));
    }

    #[test]
    fn month_names_and_leap() {
        let c = Cron::parse("0 0 29 feb *", Mode::Std).unwrap();
        assert_eq!(c.next_after(&at(2026, 12, 4, 0, 0)).unwrap(), at(2028, 2, 29, 0, 0));
        assert!(Cron::parse("0 0 31 2 *", Mode::Std).unwrap().next_after(&at(2026, 1, 1, 0, 0)).is_none());
    }
}
