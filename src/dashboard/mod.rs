//! The live terminal dashboard.
//!
//! [`theme`] resolves the escape sequences once, [`frame`] is the output
//! buffer, and [`rows`] draws into it. A repaint builds the whole frame in the
//! buffer and writes it in one go, so nothing on screen is ever half-drawn.

pub(crate) mod frame;
pub(crate) mod rows;
pub(crate) mod theme;

use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use frame::Frame;
use power_monitor::Sampler;
use power_monitor::serialize::hostname;
use theme::{Palette, pal};

/// Inner box width — content columns between the `│` borders. Every row is
/// padded to exactly this; a row whose visible width exceeds it overflows the
/// right border. The temperature rows are the widest, so this must hold for a
/// 3-digit (>=100 C) reading, not just the common 2-digit case.
pub(crate) const INNER: usize = 56;

/// Rail ceilings the bars are scaled against, in watts.
const SYS_MAX: f32 = 40.0;
const GPU_MAX: f32 = 16.0;
const CPU_MAX: f32 = 20.0;
const ANE_MAX: f32 = 8.0;
const DRAM_MAX: f32 = 5.0;

/// Cleared by SIGINT/SIGTERM so the render loop can exit and let [`Screen`]'s
/// `Drop` restore the terminal — a default-handled signal would kill the
/// process mid-loop and leave the cursor hidden.
pub(crate) static RUNNING: AtomicBool = AtomicBool::new(true);

/// Hides the cursor for the life of the dashboard and restores it on the way
/// out, however the loop ends.
pub(crate) struct Screen;

impl Screen {
    fn open() -> Self {
        let p = pal();
        print!("{}{}{}", p.hide_cursor, p.clear, p.home);
        std::io::stdout().flush().ok();
        Screen
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let p = pal();
        println!("{}{}", p.show_cursor, p.reset);
        std::io::stdout().flush().ok();
    }
}

/// Run the dashboard until a signal clears [`RUNNING`].
pub(crate) fn run(no_color: bool) {
    let tty = std::io::stdout().is_terminal();
    theme::init(tty, theme::color_enabled(tty, no_color));
    if !tty {
        eprintln!(
            "note: the live dashboard is meant for a terminal; for scripts use 'power-monitor pipe'"
        );
    }

    let Some(mut sampler) = Sampler::new() else {
        eprintln!("error: failed to open Sampler (power-monitoring subsystems)");
        std::process::exit(1);
    };
    let _screen = Screen::open();
    let mut out = std::io::stdout().lock();
    let host = hostname();

    // Draw an immediate placeholder so the screen isn't blank for the first
    // sample window (~1s). The first real frame overwrites it from HOME.
    {
        let p = pal();
        write!(
            out,
            "{}{}collecting first sample…{}",
            p.home, p.dim, p.reset
        )
        .ok();
        out.flush().ok();
    }

    // Cached last-known temps so the badge holds a stale (dim) value through
    // rail-gated windows instead of blanking.
    let mut last_cpu_temp = f32::NAN;
    let mut last_gpu_temp = f32::NAN;
    let mut frame = Frame::new();

    while RUNNING.load(Ordering::Relaxed) {
        let m = sampler.get_metrics(1000);
        // A signal may have arrived during the sample window; if so, break
        // before drawing so `Screen`'s Drop restores the terminal cleanly.
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        let (cpu_disp, cpu_live) = rows::display_temp(m.cpu_temp, &mut last_cpu_temp);
        let (gpu_disp, gpu_live) = rows::display_temp(m.gpu_temp, &mut last_gpu_temp);

        let soc = &sampler.soc;
        let readout = Readout {
            chip_name: &soc.chip_name,
            pcpu_cores: soc.pcpu_level().map_or(0, |l| l.cores),
            ecpu_cores: soc.ecpu_level().map_or(0, |l| l.cores),
            gpu_cores: soc.gpu_cores,
            host: &host,
            m: &m,
            cpu_temp: (cpu_disp, cpu_live),
            gpu_temp: (gpu_disp, gpu_live),
        };
        compose(&mut frame, &readout);
        frame.flush(&mut out);
    }
}

/// Everything one frame draws, gathered so composition can be exercised
/// without opening the sampling subsystems.
struct Readout<'a> {
    chip_name: &'a str,
    pcpu_cores: u32,
    ecpu_cores: u32,
    gpu_cores: u32,
    host: &'a str,
    m: &'a power_monitor::Metrics,
    /// `(displayed, live)` — see [`rows::display_temp`].
    cpu_temp: (f32, bool),
    gpu_temp: (f32, bool),
}

/// Draw one complete frame into `frame`.
fn compose(frame: &mut Frame, r: &Readout<'_>) {
    let m = r.m;
    let (cpu_disp, cpu_live) = r.cpu_temp;
    let (gpu_disp, gpu_live) = r.gpu_temp;

    frame.begin();
    title_row(frame, r);
    frame.empty_row(INNER);

    // Power
    frame.open_row();
    rows::power(frame, "SYS", m.sys_power, SYS_MAX);
    frame.close_row(INNER);
    frame.open_row();
    rows::fan(frame, m.fan_rpm, m.fan_max_rpm);
    frame.close_row(INNER);
    frame.rule_row(INNER);
    frame.open_row();
    rows::power_temp(frame, "GPU", m.gpu_power, GPU_MAX, gpu_disp, gpu_live);
    frame.close_row(INNER);
    frame.open_row();
    rows::power_temp(frame, "CPU", m.cpu_power, CPU_MAX, cpu_disp, cpu_live);
    frame.close_row(INNER);
    frame.open_row();
    rows::power(frame, "ANE", m.ane_power, ANE_MAX);
    frame.close_row(INNER);
    frame.open_row();
    rows::power(frame, "DRAM", m.dram_power, DRAM_MAX);
    frame.close_row(INNER);

    frame.empty_row(INNER);

    // Utilisation
    frame.open_row();
    rows::util(frame, "PCPU", m.pcpu.utilization, m.pcpu.freq_mhz);
    frame.close_row(INNER);
    frame.open_row();
    rows::util(frame, "ECPU", m.ecpu.utilization, m.ecpu.freq_mhz);
    frame.close_row(INNER);
    frame.open_row();
    rows::util(frame, "GPU", m.gpu_util, m.gpu_freq_mhz);
    frame.close_row(INNER);

    frame.empty_row(INNER);

    // Memory
    frame.open_row();
    rows::mem(frame, "MEM", m.memory.used, m.memory.total);
    frame.close_row(INNER);
    frame.open_row();
    rows::mem(frame, "SWAP", m.swap.used, m.swap.total);
    frame.close_row(INNER);

    frame.empty_row(INNER);
    status_row(frame, r.host, m.interval_ms);
}

/// Top border carrying the machine's identity:
/// `╭─ v0.1.0 · Apple M5 · 4P + 6E · 10 GPU · 16GB ────╮`.
fn title_row(f: &mut Frame, r: &Readout<'_>) {
    let Palette {
        erase_line,
        bold,
        dim,
        reset,
        ..
    } = pal();
    let (pcpu, ecpu) = (r.pcpu_cores, r.ecpu_cores);
    let total_gb = (r.m.memory.total as f64 / (1u64 << 30) as f64).round() as u32;

    f.push_str(erase_line);
    f.push_str(dim);
    f.push_str("╭─");
    f.push_str(reset);
    f.push_str(bold);

    let start = f.mark();
    write!(f, " v{} · {}", env!("CARGO_PKG_VERSION"), r.chip_name).ok();
    write!(f, " · {pcpu}P + {ecpu}E").ok();
    if r.gpu_cores > 0 {
        write!(f, " · {} GPU", r.gpu_cores).ok();
    }
    write!(f, " · {total_gb}GB ").ok();
    // Fixed chars: ╭─ (2) + ╮ (1) = 3.
    f.clip_since(start, INNER + 2 - 3);
    let title_len = f.width_since(start);

    f.push_str(reset);
    f.push_str(dim);
    f.rule((INNER + 2).saturating_sub(title_len + 3));
    f.push_str("╮");
    f.push_str(reset);
    f.push('\n');
}

/// Bottom border carrying host, clock and sample interval:
/// `╰ "host" HH:MM DD-Mon ────── 1000 ms ╯`.
fn status_row(f: &mut Frame, host: &str, interval_ms: f32) {
    let Palette {
        erase_line,
        dim,
        reset,
        ..
    } = pal();
    f.push_str(erase_line);
    f.push_str(dim);
    f.push_str("╰");

    // ` {n} ms ` — one space, the digits, then " ms ".
    let interval = interval_ms.max(0.0).round() as u64;
    let right = decimal_digits(interval) + 5;

    let start = f.mark();
    f.push_str(" \"");
    let host_start = f.mark();
    f.push_str(host);
    // Everything else on the left: ` "` + `" ` + `HH:MM DD-Mon` + ` `.
    f.clip_since(host_start, INNER.saturating_sub(right + 2 + 2 + 12 + 1));
    f.push_str("\" ");
    clock(f);
    f.push(' ');
    let left = f.width_since(start);

    // Fixed chars: ╰ (1) + ╯ (1) = 2.
    f.rule((INNER + 2).saturating_sub(left + right + 2));
    write!(f, " {interval} ms ").ok();
    f.push('╯');
    f.push_str(reset);
    f.push('\n');
}

/// Decimal digits in `n`, for laying out a line before writing it.
const fn decimal_digits(n: u64) -> usize {
    match n.checked_ilog10() {
        Some(log) => log as usize + 1,
        None => 1,
    }
}

/// `HH:MM DD-Mon`, from the system clock.
fn clock(f: &mut Frame) {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let Some(tm) = crate::clock::local_now() else {
        return;
    };
    let mon = MONTHS.get(tm.month_index()).copied().unwrap_or("???");
    write!(f, "{:02}:{:02} {:02}-{mon}", tm.hour, tm.minute, tm.day).ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc_meter::measure;
    use frame::visual_len;

    fn sample_readout(m: &power_monitor::Metrics) -> Readout<'_> {
        Readout {
            chip_name: "Apple M5",
            pcpu_cores: 4,
            ecpu_cores: 6,
            gpu_cores: 10,
            host: "test-host",
            m,
            cpu_temp: (61.0, true),
            gpu_temp: (54.0, false),
        }
    }

    fn loaded_metrics() -> power_monitor::Metrics {
        let mut m = power_monitor::Metrics::default();
        m.sys_power = 17.85;
        m.cpu_power = 9.84;
        m.gpu_power = 0.03;
        m.ane_power = 0.0;
        m.dram_power = 0.32;
        m.fan_rpm = 2504;
        m.fan_max_rpm = 6550;
        m.gpu_util = 0.05;
        m.gpu_freq_mhz = 338;
        m.memory.used = 12 << 30;
        m.memory.total = 16 << 30;
        m.swap.used = 8 << 30;
        m.swap.total = 10 << 30;
        m.interval_ms = 1024.0;
        m
    }

    /// A steady-state repaint must not allocate. The dashboard redraws once a
    /// second for as long as it runs, so anything here is a permanent cost.
    #[test]
    fn steady_state_repaint_allocates_nothing() {
        let m = loaded_metrics();
        let r = sample_readout(&m);
        let mut frame = Frame::new();

        compose(&mut frame, &r); // warm the buffer to capacity
        let ((), stats) = measure(|| compose(&mut frame, &r));

        assert_eq!(
            stats.count, 0,
            "a repaint allocated {} times ({} bytes)",
            stats.count, stats.bytes
        );
    }

    /// The first frame must fit the preallocated buffer, or the "one
    /// allocation" claim only holds from the second frame onward.
    #[test]
    fn first_frame_fits_the_preallocated_buffer() {
        let m = loaded_metrics();
        let mut frame = Frame::new();
        compose(&mut frame, &sample_readout(&m));
        assert!(
            frame.as_str().len() <= frame::INITIAL_CAPACITY,
            "a frame is {} bytes, past the buffer's initial capacity",
            frame.as_str().len()
        );
    }

    /// Every line of the box is exactly the same width — borders, rows, rules
    /// and both title bars.
    #[test]
    fn every_line_is_the_same_width() {
        let m = loaded_metrics();
        let mut frame = Frame::new();
        compose(&mut frame, &sample_readout(&m));

        for line in frame.as_str().lines() {
            assert_eq!(
                visual_len(line),
                INNER + 2,
                "line is {} wide, box is {}: {line:?}",
                visual_len(line),
                INNER + 2
            );
        }
    }

    /// Hardware that reports no cores or no fan must still produce a square
    /// box rather than a ragged one.
    #[test]
    fn degenerate_hardware_still_squares_the_box() {
        let m = power_monitor::Metrics::default();
        let mut frame = Frame::new();
        let r = Readout {
            chip_name: "",
            pcpu_cores: 0,
            ecpu_cores: 0,
            gpu_cores: 0,
            host: "",
            m: &m,
            cpu_temp: (f32::NAN, false),
            gpu_temp: (f32::NAN, false),
        };
        compose(&mut frame, &r);
        for line in frame.as_str().lines() {
            assert_eq!(visual_len(line), INNER + 2, "ragged line: {line:?}");
        }
    }

    /// A very long chip or host name must not push its border past the box; it
    /// is clipped instead. Fully-qualified host names do get this long.
    #[test]
    fn overlong_names_do_not_widen_the_box() {
        let m = loaded_metrics();
        let mut frame = Frame::new();
        let long = "A".repeat(200);
        let mut r = sample_readout(&m);
        r.chip_name = &long;
        r.host = &long;
        compose(&mut frame, &r);

        for line in frame.as_str().lines() {
            assert_eq!(visual_len(line), INNER + 2, "ragged line: {line:?}");
        }
        // The clock and interval survive the clipping.
        let status = frame.as_str().lines().last().unwrap_or_default();
        assert!(status.contains("1024 ms"), "{status:?}");
        assert!(status.contains("…\" "), "{status:?}");
    }

    /// Each frame starts by homing the cursor and erases every row as it
    /// overwrites it, so the pane is never blank between repaints.
    #[test]
    fn frames_repaint_in_place() {
        let m = loaded_metrics();
        let mut frame = Frame::new();
        compose(&mut frame, &sample_readout(&m));

        assert!(
            frame.as_str().starts_with(theme::COLOR.home),
            "frame must home the cursor"
        );
        assert!(
            frame.as_str().contains(theme::COLOR.erase_line),
            "rows must erase before being overwritten"
        );
        assert!(
            !frame.as_str().contains(theme::COLOR.clear),
            "a full-screen erase would blank the pane between frames"
        );
    }
}
