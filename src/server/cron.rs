//! Wall-clock helpers for schedules (#26) and parked agents (#31): local
//! time through libc (`localtime_r`, so `TZ` and `/etc/localtime` apply), and
//! a five-field cron expression with its next matching minute.

/// A broken-down time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tm {
    pub year: i32,
    /// 1-12
    pub month: u32,
    /// 1-31
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    /// 0 = Sunday
    pub weekday: u32,
}

/// Converts Unix seconds to a broken-down time: `local` in the daemon,
/// `utc` (or a test zone) in tests.
pub type Zone = fn(i64) -> Tm;

fn from_libc(tm: &libc::tm) -> Tm {
    Tm {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        weekday: tm.tm_wday as u32,
    }
}

/// The daemon's local time.
pub fn local(secs: i64) -> Tm {
    let t = secs as libc::time_t;
    // SAFETY: localtime_r only writes the tm we pass.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    from_libc(&tm)
}

#[cfg(test)]
pub fn utc(secs: i64) -> Tm {
    let t = secs as libc::time_t;
    // SAFETY: gmtime_r only writes the tm we pass.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&t, &mut tm) };
    from_libc(&tm)
}

/// `YYYY-MM-DD HH:MM` in `zone`.
pub fn format(zone: Zone, secs: i64) -> String {
    let t = zone(secs);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute
    )
}

/// A five-field cron expression (minute hour day-of-month month day-of-week)
/// in local time. Fields take `*`, numbers, `a-b`, `*/n`, `a-b/n` and lists;
/// months and weekdays also take names (`jan`, `mon`), Sunday is 0 or 7. When
/// both day fields are restricted a day matching either runs, as in classic
/// cron. Macros: `@hourly`, `@daily`/`@midnight`, `@weekly`, `@monthly`,
/// `@yearly`/`@annually`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minute: u64,
    hour: u64,
    day: u64,
    month: u64,
    weekday: u64,
    any_day: bool,
    any_weekday: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

#[cfg(test)]
thread_local! {
    /// `next_after` calls on this thread, for tests that bound the work.
    pub static NEXT_AFTER_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Upper bound on the minutes and hours `next_after` steps through: about
/// five years of hours, enough for `0 0 29 2 *`.
const MAX_STEPS: usize = 5 * 366 * 24 + 24 * 60;

fn number(s: &str, names: &[&str], base: u32) -> Result<u32, String> {
    if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(s)) {
        return Ok(i as u32 + base);
    }
    s.parse()
        .map_err(|_| format!("'{s}' is not a number or a name"))
}

fn field(spec: &str, lo: u32, hi: u32, names: &[&str], base: u32) -> Result<u64, String> {
    let mut bits = 0u64;
    for part in spec.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step.parse().map_err(|_| format!("bad step in '{part}'"))?;
                if step == 0 {
                    return Err(format!("step 0 in '{part}'"));
                }
                if step > hi {
                    return Err(format!("step {step} in '{part}' is over {hi}"));
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (from, to) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (number(a, names, base)?, number(b, names, base)?)
        } else {
            let a = number(range, names, base)?;
            // `5/15` means from 5 to the end in steps of 15.
            (a, if part.contains('/') { hi } else { a })
        };
        if from < lo || to > hi || from > to {
            return Err(format!("'{part}' is outside {lo}-{hi}"));
        }
        let mut v = from;
        while v <= to {
            bits |= 1 << v;
            match v.checked_add(step) {
                Some(next) => v = next,
                None => break,
            }
        }
    }
    Ok(bits)
}

impl Cron {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let expr = expr.trim();
        let expanded = match expr.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ if expr.starts_with('@') => return Err(format!("unknown macro '{expr}'")),
            _ => expr,
        };
        if expr.len() > 200 {
            return Err("cron expression too long".into());
        }
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err("a cron expression has five fields: minute hour day month weekday".into());
        };
        let mut weekdays = field(weekday, 0, 7, &DAYS, 0)?;
        if weekdays & (1 << 7) != 0 {
            weekdays |= 1;
        }
        Ok(Self {
            minute: field(minute, 0, 59, &[], 0)?,
            hour: field(hour, 0, 23, &[], 0)?,
            day: field(day, 1, 31, &[], 0)?,
            month: field(month, 1, 12, &MONTHS, 1)?,
            weekday: weekdays,
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        })
    }

    fn day_matches(&self, t: &Tm) -> bool {
        let day = self.day & (1 << t.day) != 0;
        let weekday = self.weekday & (1 << t.weekday) != 0;
        match (self.any_day, self.any_weekday) {
            (false, false) => day || weekday,
            _ => day && weekday,
        }
    }

    /// The first minute after `after` (Unix seconds) that matches, in Unix
    /// seconds, within about five years. A wall-clock minute that repeats
    /// when the clocks go back runs once.
    pub fn next_after(&self, after: i64, zone: Zone) -> Option<i64> {
        #[cfg(test)]
        NEXT_AFTER_CALLS.with(|c| c.set(c.get() + 1));
        let mut t = after.div_euclid(60) * 60 + 60;
        for _ in 0..MAX_STEPS {
            let tm = zone(t);
            if self.month & (1 << tm.month) == 0
                || !self.day_matches(&tm)
                || self.hour & (1 << tm.hour) == 0
            {
                // To the next full local hour.
                t += i64::from(60 - tm.minute) * 60;
                continue;
            }
            if self.minute & (1 << tm.minute) == 0 {
                t += 60;
                continue;
            }
            let earlier = zone(t - 3600);
            if (earlier.day, earlier.hour, earlier.minute) == (tm.day, tm.hour, tm.minute) {
                t += 60;
                continue;
            }
            return Some(t);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2027-01-15 08:00 UTC, a Friday.
    const FRI_0800: i64 = 1_800_000_000;

    fn next(expr: &str, after: i64) -> String {
        let t = Cron::parse(expr).unwrap().next_after(after, utc).unwrap();
        format(utc, t)
    }

    #[test]
    fn five_fields_match_as_in_cron() {
        assert_eq!(format(utc, FRI_0800), "2027-01-15 08:00");
        assert_eq!(next("* * * * *", FRI_0800), "2027-01-15 08:01");
        assert_eq!(next("30 9 * * *", FRI_0800), "2027-01-15 09:30");
        assert_eq!(next("0 8 * * *", FRI_0800), "2027-01-16 08:00");
        assert_eq!(next("*/15 * * * *", FRI_0800 + 60), "2027-01-15 08:15");
        assert_eq!(next("5/20 * * * *", FRI_0800), "2027-01-15 08:05");
        assert_eq!(next("0 9 * * mon-fri", FRI_0800), "2027-01-15 09:00");
        assert_eq!(next("0 7 * * 1-5", FRI_0800), "2027-01-18 07:00");
        assert_eq!(next("0 0 * * 7", FRI_0800), "2027-01-17 00:00");
        assert_eq!(next("0 0 1 mar *", FRI_0800), "2027-03-01 00:00");
        assert_eq!(next("0 12 1,20 * *", FRI_0800), "2027-01-20 12:00");
        // Both day fields restricted: either one.
        assert_eq!(next("0 0 13 * fri", FRI_0800), "2027-01-22 00:00");
        assert_eq!(next("0 0 29 2 *", FRI_0800), "2028-02-29 00:00");
        assert_eq!(next("@daily", FRI_0800), "2027-01-16 00:00");
        assert_eq!(next("@hourly", FRI_0800), "2027-01-15 09:00");
        assert!(
            Cron::parse("0 0 31 2 *")
                .unwrap()
                .next_after(FRI_0800, utc)
                .is_none()
        );
    }

    #[test]
    fn bad_expressions_are_refused() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "x * * * *",
            "@reboot",
            // A step past the field's end: refused, never an overflow.
            "1/4294967295 * * * *",
            "*/4294967295 * * * *",
            "* * * * */8",
            "*/60 * * * *",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Cron::parse("*/59 */23 */31 */12 */7").is_ok());
    }

    /// UTC+2 before `FALL_BACK`, UTC+1 from it: 01:00-02:00 local happens twice.
    const FALL_BACK: i64 = FRI_0800 + 17 * 3600 - 3600; // 2027-01-16 00:00 UTC
    fn falls_back(secs: i64) -> Tm {
        utc(secs + if secs < FALL_BACK { 7200 } else { 3600 })
    }

    #[test]
    fn a_repeated_wall_clock_minute_runs_once() {
        let cron = Cron::parse("30 1 * * *").unwrap();
        // 01:30 at UTC+2 is 23:30 UTC the day before the switch.
        let first = cron.next_after(FALL_BACK - 7200, falls_back).unwrap();
        assert_eq!(first, FALL_BACK - 1800);
        let second = cron.next_after(first, falls_back).unwrap();
        assert_eq!(falls_back(second).day, falls_back(first).day + 1);
    }
}
