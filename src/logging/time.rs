//! Local-time `HH:MM:SS.mmm` timestamps for log lines.

/// Returns the current local wall-clock time as `HH:MM:SS.mmm`.
#[must_use]
pub fn timestamp_now() -> String {
    let Ok(dur) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return "00:00:00.000".to_owned();
    };
    let (hour, minute, second) = local_hms(dur.as_secs());
    format!("{hour:02}:{minute:02}:{second:02}.{:03}", dur.subsec_millis())
}

#[cfg(unix)]
fn local_hms(epoch_secs: u64) -> (u32, u32, u32) {
    let Ok(epoch) = libc::time_t::try_from(epoch_secs) else {
        return utc_hms(epoch_secs);
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::localtime_r(&epoch, &mut tm) };
    if result.is_null() {
        return utc_hms(epoch_secs);
    }
    (
        u32::try_from(tm.tm_hour).unwrap_or(0) % 24,
        u32::try_from(tm.tm_min).unwrap_or(0) % 60,
        u32::try_from(tm.tm_sec).unwrap_or(0) % 60,
    )
}

#[cfg(not(unix))]
fn local_hms(epoch_secs: u64) -> (u32, u32, u32) {
    utc_hms(epoch_secs)
}

fn utc_hms(epoch_secs: u64) -> (u32, u32, u32) {
    let secs_of_day = epoch_secs % 86_400;
    (
        u32::try_from(secs_of_day / 3600).unwrap_or(0),
        u32::try_from(secs_of_day / 60 % 60).unwrap_or(0),
        u32::try_from(secs_of_day % 60).unwrap_or(0),
    )
}
