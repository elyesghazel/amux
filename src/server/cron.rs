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
