//! Local wall-clock time, for the dashboard's status bar.
//!
//! `std::time` offers no calendar conversion, so this goes straight to
//! `localtime_r` rather than pulling in a date crate for one line of output.

#[repr(C)]
struct LibcTm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const u8,
}

unsafe extern "C" {
    fn time(tloc: *mut i64) -> i64;
    fn localtime_r(clock: *const i64, result: *mut LibcTm) -> *mut LibcTm;
}

/// The fields the status bar renders.
pub(crate) struct LocalTime {
    pub(crate) hour: i32,
    pub(crate) minute: i32,
    pub(crate) day: i32,
    /// 0-based month, as `tm_mon` reports it.
    month: i32,
}

impl LocalTime {
    /// Index into a 12-element month-name table, clamped so a nonsense
    /// `tm_mon` cannot read out of bounds.
    pub(crate) fn month_index(&self) -> usize {
        self.month.clamp(0, 11) as usize
    }
}

/// Local time now, or `None` if the C library declines to convert it.
pub(crate) fn local_now() -> Option<LocalTime> {
    let mut tm = LibcTm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    // SAFETY: `time` with a null out-param returns the epoch seconds by value;
    // `localtime_r` writes into `tm`, which outlives the call.
    unsafe {
        let t = time(std::ptr::null_mut());
        if localtime_r(&t, &mut tm).is_null() {
            return None;
        }
    }
    Some(LocalTime {
        hour: tm.tm_hour,
        minute: tm.tm_min,
        day: tm.tm_mday,
        month: tm.tm_mon,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_now_returns_a_plausible_time() {
        let Some(t) = local_now() else {
            panic!("localtime_r declined to convert the current time");
        };
        assert!((0..24).contains(&t.hour));
        assert!((0..60).contains(&t.minute));
        assert!((1..=31).contains(&t.day));
        assert!(t.month_index() < 12);
    }

    #[test]
    fn month_index_clamps_out_of_range() {
        for month in [-5, 0, 11, 99] {
            let t = LocalTime {
                hour: 0,
                minute: 0,
                day: 1,
                month,
            };
            assert!(t.month_index() < 12);
        }
    }
}
