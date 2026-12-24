//! The dashboard's rows, written straight into the frame buffer.
//!
//! None of these allocate: text goes into the frame, and the bars are slices
//! of a static glyph run rather than `str::repeat`.

use std::fmt::Write as _;

use super::frame::Frame;
use super::theme::{Palette, heat, pal};

/// Bar width in characters.
pub(crate) const BAR_W: usize = 24;

/// Bar sources, sliced rather than built. Both are single-character glyphs
/// repeated `BAR_W` times.
const FILLED: &str = "████████████████████████";
const EMPTY: &str = "░░░░░░░░░░░░░░░░░░░░░░░░";
const FILLED_LEN: usize = '█'.len_utf8();
const EMPTY_LEN: usize = '░'.len_utf8();

/// A `BAR_W`-wide meter, colored by how full it is.
pub(crate) fn bar(f: &mut Frame, val: f32, max: f32) {
    let Palette { dim, reset, .. } = pal();
    let frac = if max > 0.0 {
        (val / max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let n = ((frac * BAR_W as f32).round() as usize).min(BAR_W);
    // No gap between filled and empty — total is always exactly BAR_W chars.
    f.push_str(heat(frac));
    f.push_str(FILLED.get(..n * FILLED_LEN).unwrap_or(FILLED));
    f.push_str(dim);
    f.push_str(EMPTY.get(..(BAR_W - n) * EMPTY_LEN).unwrap_or(EMPTY));
    f.push_str(reset);
}

/// Left column shared by every row: `  LABEL NN%  `.
/// Fixed visual width so bars line up across sections.
fn left_col(f: &mut Frame, label: &str, pct: f32) {
    let Palette {
        bold, dim, reset, ..
    } = pal();
    write!(
        f,
        "  {bold}{label:<5}{reset} {dim}{:3.0}%{reset}  ",
        pct.clamp(0.0, 100.0)
    )
    .ok();
}

/// `  12.34 W`, dropping a decimal from 100 W up so the column stays 5 wide.
fn watts_col(f: &mut Frame, watts: f32) {
    let Palette { cyan, reset, .. } = pal();
    // 99.995 is where two decimals would round up to the wider "100.00".
    let decimals = if watts < 99.995 { 2 } else { 1 };
    write!(f, "  {cyan}{watts:5.decimals$} W{reset}").ok();
}

pub(crate) fn power(f: &mut Frame, label: &str, watts: f32, max: f32) {
    let pct = (watts / max * 100.0).clamp(0.0, 100.0);
    left_col(f, label, pct);
    bar(f, watts, max);
    watts_col(f, watts);
}

/// Power row with a trailing temperature badge: `... 1.24 W  (46°C)`.
/// `live=false` dims the badge to indicate a cached (rail-gated) reading.
pub(crate) fn power_temp(f: &mut Frame, label: &str, watts: f32, max: f32, temp: f32, live: bool) {
    let Palette { dim, reset, .. } = pal();
    let pct = (watts / max * 100.0).clamp(0.0, 100.0);
    left_col(f, label, pct);
    bar(f, watts, max);
    watts_col(f, watts);
    write!(f, "  {dim}({reset}").ok();
    temp_badge(f, temp, live);
    write!(f, "{dim}){reset}").ok();
}

pub(crate) fn util(f: &mut Frame, label: &str, util: f32, freq_mhz: u32) {
    let Palette { cyan, reset, .. } = pal();
    left_col(f, label, util * 100.0);
    bar(f, util, 1.0);
    write!(f, "  {cyan}{freq_mhz:4} MHz{reset}").ok();
}

pub(crate) fn fan(f: &mut Frame, rpm: u32, max_rpm: u32) {
    let Palette {
        bold,
        dim,
        reset,
        cyan,
        ..
    } = pal();
    if max_rpm == 0 {
        write!(f, "  {bold}FAN{reset}    {dim}—  ").ok();
        f.rule(BAR_W);
        write!(f, "  fanless{reset}").ok();
        return;
    }
    let duty = (rpm as f32 / max_rpm as f32).clamp(0.0, 1.0);
    left_col(f, "FAN", duty * 100.0);
    bar(f, duty, 1.0);
    write!(f, "  {cyan}{rpm:>4} RPM{reset}").ok();
}

pub(crate) fn mem(f: &mut Frame, label: &str, used: u64, total: u64) {
    let Palette {
        cyan, dim, reset, ..
    } = pal();
    let pct = if total > 0 {
        used as f32 / total as f32
    } else {
        0.0
    };
    left_col(f, label, pct * 100.0);
    bar(f, pct, 1.0);
    write!(
        f,
        "  {cyan}{:4.1}{reset} {dim}/ {:4.1} GB{reset}",
        gb(used),
        gb(total)
    )
    .ok();
}

/// Bytes as gibibytes, number only.
fn gb(b: u64) -> f64 {
    b as f64 / (1u64 << 30) as f64
}

pub(crate) fn temp_badge(f: &mut Frame, t: f32, live: bool) {
    let Palette {
        dim,
        reset,
        green,
        yellow,
        red,
        ..
    } = pal();
    if t.is_nan() {
        write!(f, "{dim}--°C{reset}").ok();
        return;
    }
    if !live {
        write!(f, "{dim}{t:.0}°C{reset}").ok();
        return;
    }
    let color = if t < 70.0 {
        green
    } else if t < 85.0 {
        yellow
    } else {
        red
    };
    write!(f, "{color}{t:.0}°C{reset}").ok();
}

/// Returns `(display_temp, live)`. When `current` is NaN, falls back to the
/// cached `last`; the bool says whether the displayed value is from this tick.
pub(crate) fn display_temp(current: f32, last: &mut f32) -> (f32, bool) {
    if current.is_nan() {
        (*last, false)
    } else {
        *last = current;
        (current, true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::INNER;
    use super::super::frame::visual_len;
    use super::*;
    use crate::alloc_meter::measure;

    /// Render one row on its own and hand back the text, for width checks.
    fn row(build: impl FnOnce(&mut Frame)) -> String {
        let mut f = Frame::new();
        build(&mut f);
        f.as_str().to_string()
    }

    #[test]
    fn display_temp_caches_through_nan() {
        let mut last = f32::NAN;
        let (v, live) = display_temp(46.0, &mut last);
        assert!((v - 46.0).abs() < 1e-6);
        assert!(live);

        let (v, live) = display_temp(f32::NAN, &mut last);
        assert!((v - 46.0).abs() < 1e-6);
        assert!(!live);
    }

    #[test]
    fn display_temp_first_nan_returns_nan() {
        let mut last = f32::NAN;
        let (v, live) = display_temp(f32::NAN, &mut last);
        assert!(v.is_nan());
        assert!(!live);
    }

    #[test]
    fn temp_badge_nan_renders_dashes() {
        assert!(row(|f| temp_badge(f, f32::NAN, true)).contains("--°C"));
    }

    #[test]
    fn bar_is_always_exactly_bar_w_wide() {
        for pct in [0.0_f32, 0.01, 0.5, 0.999, 1.0] {
            let drawn = row(|f| bar(f, pct, 1.0));
            assert_eq!(
                visual_len(&drawn),
                BAR_W,
                "bar at {pct} was {} wide",
                visual_len(&drawn)
            );
        }
    }

    /// Out-of-range input must not push the bar past its width or panic on the
    /// slice arithmetic.
    #[test]
    fn bar_clamps_out_of_range_input() {
        assert_eq!(visual_len(&row(|f| bar(f, 5.0, 1.0))), BAR_W);
        assert_eq!(visual_len(&row(|f| bar(f, -1.0, 1.0))), BAR_W);
        assert_eq!(visual_len(&row(|f| bar(f, 1.0, 0.0))), BAR_W);
    }

    #[test]
    fn rows_never_exceed_box_width() {
        // Every row must fit INNER so it can't overflow the right border.
        // The temp rows are the widest, so 3 digits of both watts and degrees
        // (an Ultra under load) is the binding case.
        for &t in &[46.0_f32, 100.0, 105.0, f32::NAN] {
            for &live in &[true, false] {
                for watts in [12.34, 99.996, 215.5] {
                    let drawn = row(|f| power_temp(f, "GPU", watts, 16.0, t, live));
                    assert!(
                        visual_len(&drawn) <= INNER,
                        "temp row width {} > INNER {INNER} (watts={watts}, temp={t}, live={live})",
                        visual_len(&drawn),
                    );
                }
            }
        }
        // Plain power rows and the high-magnitude SYS row too.
        assert!(visual_len(&row(|f| power(f, "SYS", 199.99, 40.0))) <= INNER);
        assert!(visual_len(&row(|f| util(f, "PCPU", 1.0, 9999))) <= INNER);
        assert!(visual_len(&row(|f| mem(f, "MEM", 99 << 30, 128 << 30))) <= INNER);
        assert!(visual_len(&row(|f| fan(f, 6550, 6550))) <= INNER);
        assert!(visual_len(&row(|f| fan(f, 0, 0))) <= INNER, "fanless row");
    }

    /// No row writer may allocate.
    #[test]
    fn row_writers_allocate_nothing() {
        let mut f = Frame::new();
        // Warm the buffer past what one pass needs.
        f.begin();
        for _ in 0..8 {
            power(&mut f, "SYS", 12.0, 40.0);
        }

        let ((), stats) = measure(|| {
            f.begin();
            power(&mut f, "SYS", 12.0, 40.0);
            power_temp(&mut f, "CPU", 8.0, 20.0, 46.0, true);
            power_temp(&mut f, "GPU", 1.0, 16.0, f32::NAN, false);
            util(&mut f, "PCPU", 0.5, 4157);
            fan(&mut f, 2553, 6550);
            fan(&mut f, 0, 0);
            mem(&mut f, "MEM", 11 << 30, 16 << 30);
        });
        assert_eq!(
            stats.count, 0,
            "row writers allocated {} times ({} bytes)",
            stats.count, stats.bytes
        );
    }
}
