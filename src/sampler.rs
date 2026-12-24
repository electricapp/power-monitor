//! High-level [`Sampler`] that aggregates SMC, IOReport, and system metrics
//! into a single [`Metrics`] snapshot over a configurable time window.
//!
//! IOReport's energy and residency channels are running totals, so the change
//! between the start and end of a window *is* the average over it: one read per
//! window is exact, and extra reads in between only cost CPU. Everything else
//! (thermals, memory, sys power) is also read once per window.
//!
//! After warm-up, the sample path is allocation-free.

use std::thread;
use std::time::Duration;

use crate::Smc;
use crate::ioreport::{ChannelGroup, ChannelKind, MultiGroupSampler, StateResidency};
use crate::memory::{self, MemoryInfo, SwapInfo};
use crate::soc::SocInfo;

/// Default number of IOReport reads per window. More reads don't change the
/// result (see the module docs), and each costs over a millisecond of CPU.
pub const N_SAMPLES: usize = 1;

/// Minimum dwell per sub-sample in milliseconds. IOReport subscriptions
/// need at least this long for the kernel to emit a delta on every
/// registered channel; going below produces noisy or zero readings.
const MIN_SUB_MS: u64 = 50;

// ── Public metric types ───────────────────────────────────────────────────────

/// CPU or GPU cluster utilisation derived from IOReport P-state residency.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct ClusterMetrics {
    /// Weighted average active frequency in MHz.
    pub freq_mhz: u32,
    /// Active fraction of total time: `0.0` = idle, `1.0` = full utilisation.
    pub utilization: f32,
}

/// Complete system snapshot averaged over a sampling window.
///
/// All power values are in **watts**, temperatures in **°C**, memory in **bytes**.
///
/// Note: `all_power = cpu_power + gpu_power + ane_power` (compute only).
/// `sys_power` is the full-system SMC rail reading and will be higher than
/// `all_power` due to DRAM, display, bus, and other subsystems.
///
/// `Metrics` is `Copy` (all fields are primitive or `Copy` structs). This lets
/// downstream code publish snapshots through lock-free single-writer cells
/// without heap traffic — see `serve_cmd`'s seqlock usage.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct Metrics {
    // ── Utilisation ──────────────────────────────────────────────────────────
    /// Lowest CPU tier: ECPU, or MCPU on M5 Pro/Max, which have no ECPU.
    pub ecpu: ClusterMetrics,
    /// Performance CPU cluster (PCPU / "Super" on M5). On M6, which has all
    /// three tiers, also its MCPU cores: they share PCPU's frequency table.
    pub pcpu: ClusterMetrics,
    /// GPU.
    pub gpu_util: f32,
    pub gpu_freq_mhz: u32,

    // ── Power (watts, from IOReport Energy Model) ─────────────────────────
    /// CPU energy model total (all "*CPU Energy" channels).
    pub cpu_power: f32,
    /// GPU energy model.
    pub gpu_power: f32,
    /// Apple Neural Engine.
    pub ane_power: f32,
    /// DRAM / memory subsystem.
    pub dram_power: f32,
    /// Total SoC compute power (cpu + gpu + ane).
    pub all_power: f32,
    /// Full system draw from SMC `PSTR`.
    pub sys_power: f32,

    // ── Memory ───────────────────────────────────────────────────────────────
    pub memory: MemoryInfo,
    pub swap: SwapInfo,

    // ── Temperature (from SMC) ────────────────────────────────────────────
    pub cpu_temp: f32,
    pub gpu_temp: f32,

    // ── Fan (from SMC) ────────────────────────────────────────────────────
    /// Higher-duty fan's current RPM. Zero on fanless hardware.
    pub fan_rpm: u32,
    /// Higher-duty fan's max RPM. Zero on fanless hardware. The TUI / dashboard
    /// use `fan_rpm / fan_max_rpm` for the duty cycle.
    pub fan_max_rpm: u32,

    /// Wall-clock duration of the full sample window in milliseconds
    /// (sum of all sub-sample IOReport intervals).
    pub interval_ms: f32,
}

// ── Sampler ───────────────────────────────────────────────────────────────────

/// Aggregated Apple Silicon performance sampler.
///
/// Wraps [`MultiGroupSampler`] (IOReport), [`Smc`], and system memory reads.
///
/// All scratch buffers (per-cluster state accumulators, channel sample cache)
/// are owned by the sampler. After the first [`Sampler::get_metrics`] call,
/// the sample path performs no heap allocations.
pub struct Sampler {
    multi: MultiGroupSampler,
    smc: Smc,
    pub soc: SocInfo,
    // Freq tables populated at construction time from `SocInfo`.
    ecpu_freqs: Vec<u32>,
    pcpu_freqs: Vec<u32>,
    gpu_freqs: Vec<u32>,
    // Per-cluster state accumulator scratch — persistent so names are cached
    // across calls; ticks are zeroed at the start of each window.
    ecpu_scratch: Vec<StateResidency>,
    pcpu_scratch: Vec<StateResidency>,
    gpu_scratch: Vec<StateResidency>,
    // Pre-classified per-channel routing tags, parallel to `multi.channels()`.
    // Rebuilt on schema change (channel count drift); after that, the inner
    // sample loop is a tag dispatch — no per-channel string compares.
    routing: Vec<RouteTag>,
    /// Number of IOReport reads per `get_metrics` call. Default [`N_SAMPLES`].
    samples_per_window: usize,
}

/// Per-channel routing tag, computed once at schema build and reused on the
/// hot path. Eliminates per-channel string matching in the sample loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteTag {
    /// Channel is irrelevant or has no destination.
    Skip,
    /// EnergyModel: add to `acc.gpu_joules` ("GPU Energy", or else "GPU").
    EnergyGpu,
    /// EnergyModel: add to `acc.cpu_joules` (any "*CPU Energy" channel).
    EnergyCpu,
    /// EnergyModel: add to `acc.ane_joules`.
    EnergyAne,
    /// EnergyModel: add to `acc.dram_joules`.
    EnergyDram,
    /// CpuStats P-state residency for the performance cluster (PCPU*).
    ClusterP,
    /// CpuStats P-state residency for the efficiency / mid cluster (ECPU*/MCPU*).
    ClusterEorM,
    /// GpuStats: GPUPH P-state residency.
    GpuStates,
}

impl Sampler {
    /// Open all subsystems. Returns `None` if any critical subsystem fails.
    pub fn new() -> Option<Self> {
        Self::with_samples_per_window(N_SAMPLES)
    }

    /// Open all subsystems, splitting each window into `samples` IOReport
    /// reads. The metrics are the same for any count, so there is rarely a
    /// reason to raise it above the default of 1: it adds CPU cost and
    /// lengthens the shortest possible window. Values below 1 are clamped to 1.
    pub fn with_samples_per_window(samples: usize) -> Option<Self> {
        let multi = MultiGroupSampler::new()?;
        let smc = Smc::open().ok()?;
        let soc = SocInfo::from_system();

        let pcpu_freqs = soc
            .pcpu_level()
            .filter(|l| !l.freqs_mhz.is_empty())
            .map(|l| l.freqs_mhz.clone())
            .unwrap_or_default();
        let ecpu_freqs = soc
            .ecpu_level()
            .filter(|l| !l.freqs_mhz.is_empty())
            .map(|l| l.freqs_mhz.clone())
            .unwrap_or_default();
        let gpu_freqs = soc.gpu_freqs_mhz.clone();

        Some(Sampler {
            multi,
            smc,
            soc,
            ecpu_freqs,
            pcpu_freqs,
            gpu_freqs,
            ecpu_scratch: Vec::new(),
            pcpu_scratch: Vec::new(),
            gpu_scratch: Vec::new(),
            routing: Vec::new(),
            samples_per_window: samples.max(1),
        })
    }

    /// Sample metrics over `duration_ms` milliseconds.
    ///
    /// Power and utilisation cover the whole window; SMC thermals, system
    /// power, and memory are read **once** at the end of it (they change slowly
    /// compared to the sampling rate). Each IOReport read dwells at least 50 ms
    /// regardless of `duration_ms`, so the actual call duration is
    /// `max(duration_ms, samples_per_window * 50)`.
    ///
    /// # Blocking
    ///
    /// This call blocks the calling thread for the full sample duration.
    pub fn get_metrics(&mut self, duration_ms: u64) -> Metrics {
        let n = self.samples_per_window;
        let sub_ms = (duration_ms / n as u64).max(MIN_SUB_MS);
        let mut acc = Accum::default();
        reset_ticks(&mut self.ecpu_scratch);
        reset_ticks(&mut self.pcpu_scratch);
        reset_ticks(&mut self.gpu_scratch);

        for _ in 0..n {
            thread::sleep(Duration::from_millis(sub_ms));
            let interval_ms = self.multi.sample();
            if interval_ms <= 0.0 {
                // No sample: the channels still hold values already counted.
                // The next successful read covers this gap.
                continue;
            }
            acc.interval_ms += interval_ms;

            let channels = self.multi.channels();
            if self.routing.len() != channels.len() {
                self.routing.clear();
                self.routing.reserve(channels.len());
                let layout = Layout::of(channels);
                self.routing
                    .extend(channels.iter().map(|ch| classify_channel(ch, layout)));
            }

            accumulate(
                channels,
                &self.routing,
                &mut self.ecpu_scratch,
                &mut self.pcpu_scratch,
                &mut self.gpu_scratch,
                &mut acc,
            );
        }

        let ecpu = cluster_metrics(&self.ecpu_scratch, &self.ecpu_freqs);
        let pcpu = cluster_metrics(&self.pcpu_scratch, &self.pcpu_freqs);
        let gpu = cluster_metrics(&self.gpu_scratch, &self.gpu_freqs);
        let cpu_power = acc.watts(acc.cpu_joules);
        let gpu_power = acc.watts(acc.gpu_joules);
        let ane_power = acc.watts(acc.ane_joules);
        let dram_power = acc.watts(acc.dram_joules);

        let (cpu_t, gpu_t) = self.smc.read_cpu_gpu_temps();
        let sys_power = self.smc.read_system_power();
        let mem = memory::read_memory().unwrap_or_default();
        let swap = memory::read_swap().unwrap_or_default();
        let fans = self.smc.read_fans();

        // 0°C physical floor: a powered SoC sits above freezing. Anything
        // at or below 0°C is a rail-off sentinel, not a real temperature.
        let cpu_temp = if cpu_t > 0.0 { cpu_t } else { f32::NAN };
        let gpu_temp = if gpu_t > 0.0 { gpu_t } else { f32::NAN };

        // Pick the higher-duty fan when two are present; fans with no max RPM
        // are skipped so the dashboard duty calc can't divide by zero.
        let (fan_rpm, fan_max_rpm) = fans
            .fans
            .iter()
            .flatten()
            .filter(|f| f.max_rpm > 0.0)
            .max_by(|a, b| {
                a.duty_cycle()
                    .partial_cmp(&b.duty_cycle())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|f| (f.rpm as u32, f.max_rpm as u32))
            .unwrap_or((0, 0));

        Metrics {
            ecpu,
            pcpu,
            gpu_util: gpu.utilization,
            gpu_freq_mhz: gpu.freq_mhz,
            cpu_power,
            gpu_power,
            ane_power,
            dram_power,
            all_power: cpu_power + gpu_power + ane_power,
            sys_power,
            memory: mem,
            swap,
            cpu_temp,
            gpu_temp,
            fan_rpm,
            fan_max_rpm,
            interval_ms: acc.interval_ms,
        }
    }
}

/// What a chip's channel list as a whole says about how to route each channel.
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// Has efficiency cores, so MCPU cores aren't its lowest tier.
    has_ecpu: bool,
    /// Reports GPU energy as `GPU Energy`.
    has_gpu_energy: bool,
}

impl Layout {
    fn of(channels: &[crate::ioreport::ChannelSample]) -> Self {
        Layout {
            has_ecpu: channels.iter().any(|ch| {
                ch.group == ChannelGroup::CpuStats
                    && classify_cpu_core(&ch.channel) == Some(CpuCore::E)
            }),
            has_gpu_energy: channels
                .iter()
                .any(|ch| ch.group == ChannelGroup::EnergyModel && ch.channel == "GPU Energy"),
        }
    }
}

/// Classify one channel into a [`RouteTag`]. Called once per channel at
/// schema-build time; the hot loop only reads tags by index.
fn classify_channel(ch: &crate::ioreport::ChannelSample, layout: Layout) -> RouteTag {
    match ch.group {
        ChannelGroup::EnergyModel => match ch.channel.as_str() {
            // The same quantity in nJ and mJ; counting both would double it.
            // macmon finds the first on every chip, so prefer it.
            "GPU Energy" => RouteTag::EnergyGpu,
            "GPU" if !layout.has_gpu_energy => RouteTag::EnergyGpu,
            n if n.ends_with("CPU Energy") => RouteTag::EnergyCpu,
            n if n.starts_with("ANE") => RouteTag::EnergyAne,
            n if n.starts_with("DRAM") => RouteTag::EnergyDram,
            _ => RouteTag::Skip,
        },
        ChannelGroup::CpuStats => match classify_cpu_core(&ch.channel) {
            Some(CpuCore::P) => RouteTag::ClusterP,
            Some(CpuCore::M) if layout.has_ecpu => RouteTag::ClusterP,
            Some(CpuCore::E | CpuCore::M) => RouteTag::ClusterEorM,
            None => RouteTag::Skip,
        },
        ChannelGroup::GpuStats if ch.channel == "GPUPH" => RouteTag::GpuStates,
        _ => RouteTag::Skip,
    }
}

/// Add one IOReport sample to the window: energy to `acc`, and per-core P-state
/// residency to the cluster scratch buffers.
fn accumulate(
    channels: &[crate::ioreport::ChannelSample],
    routing: &[RouteTag],
    ecpu_scratch: &mut Vec<StateResidency>,
    pcpu_scratch: &mut Vec<StateResidency>,
    gpu_scratch: &mut Vec<StateResidency>,
    acc: &mut Accum,
) {
    for (ch, &tag) in channels.iter().zip(routing) {
        match (tag, &ch.kind) {
            (RouteTag::EnergyGpu, &ChannelKind::Energy(raw)) => {
                acc.gpu_joules += ch.unit.to_joules(raw);
            }
            (RouteTag::EnergyCpu, &ChannelKind::Energy(raw)) => {
                acc.cpu_joules += ch.unit.to_joules(raw);
            }
            (RouteTag::EnergyAne, &ChannelKind::Energy(raw)) => {
                acc.ane_joules += ch.unit.to_joules(raw);
            }
            (RouteTag::EnergyDram, &ChannelKind::Energy(raw)) => {
                acc.dram_joules += ch.unit.to_joules(raw);
            }
            (RouteTag::ClusterP, ChannelKind::States(states)) => add_ticks(pcpu_scratch, states),
            (RouteTag::ClusterEorM, ChannelKind::States(states)) => add_ticks(ecpu_scratch, states),
            (RouteTag::GpuStates, ChannelKind::States(states)) => add_ticks(gpu_scratch, states),
            _ => {}
        }
    }
}

// ── CPU cluster classifier ────────────────────────────────────────────────────

/// Which kind of core a `CPU Stats` channel belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuCore {
    /// Performance (`PCPU*`).
    P,
    /// Mid-tier (`MCPU*`, M5 Pro/Max and M6).
    M,
    /// Efficiency (`ECPU*`).
    E,
}

/// Strip the `DIE_N_` prefix IOReport prepends on Ultra / multi-die SoCs.
#[inline]
fn strip_die_prefix(name: &str) -> &str {
    let Some(rest) = name.strip_prefix("DIE_") else {
        return name;
    };
    // After `DIE_` expect one or more digits then `_`.
    match rest.bytes().position(|b| b == b'_') {
        Some(idx) if rest.as_bytes()[..idx].iter().all(u8::is_ascii_digit) => &rest[idx + 1..],
        _ => name,
    }
}

/// Strip the `EACC_` / `PACC0_` core-complex prefix M6 adds.
#[inline]
fn strip_complex_prefix(name: &str) -> &str {
    match name.split_once('_') {
        Some((complex, rest))
            if complex.is_ascii()
                && complex.get(1..4) == Some("ACC")
                && complex[4..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            rest
        }
        _ => name,
    }
}

/// Classify an IOReport `CPU Stats` channel name by core type.
///
/// Prefix-anchored (after stripping the die and complex) so a stray substring
/// like `"APCPU"` can't accidentally route to the P-cluster.
#[inline]
fn classify_cpu_core(name: &str) -> Option<CpuCore> {
    let stem = strip_complex_prefix(strip_die_prefix(name));
    match stem.get(..4)? {
        "PCPU" => Some(CpuCore::P),
        "MCPU" => Some(CpuCore::M),
        "ECPU" => Some(CpuCore::E),
        _ => None,
    }
}

// ── State buffer helpers ──────────────────────────────────────────────────────

/// Zero every tick counter while preserving state names (allocation-free).
#[inline]
fn reset_ticks(accum: &mut [StateResidency]) {
    for s in accum {
        s.ticks = 0;
    }
}

/// Accumulate residency ticks from `src` into `accum` element-wise.
///
/// States `accum` doesn't have yet are copied from `src`; that's the only path
/// that allocates, and only until `accum` has grown to the longest channel in
/// the cluster. Cores with differing P-state counts therefore still add up.
fn add_ticks(accum: &mut Vec<StateResidency>, src: &[StateResidency]) {
    let known = accum.len();
    for (a, s) in accum.iter_mut().zip(src) {
        a.ticks += s.ticks;
    }
    if let Some(new) = src.get(known..) {
        accum.extend_from_slice(new);
    }
}

// ── Utilisation math ──────────────────────────────────────────────────────────

/// Returns `true` for P-state names that represent idle/off conditions.
#[inline]
fn is_idle_state(name: &str) -> bool {
    matches!(name, "IDLE" | "DOWN" | "OFF" | "SWOFF")
}

/// Compute weighted average frequency and utilisation from P-state residency data.
///
/// # Arguments
///
/// - `states`: P-state residency from [`ChannelKind::States`], in P-state order.
/// - `freqs`: frequency table in MHz from [`SocInfo`], aligned to active (non-idle)
///   P-states. Pass an empty slice when frequencies are unavailable.
///
/// # Returns
///
/// `(weighted_avg_freq_mhz, utilization_fraction)` where utilization ∈ `[0.0, 1.0]`.
pub fn calc_utilization(states: &[StateResidency], freqs: &[u32]) -> (u32, f32) {
    // Single pass: total ticks, active ticks, and freq-weighted accumulators.
    // Idle states are skipped wherever they appear (prefix today, but a future
    // schema may interleave them — checking inside the loop is robust).
    let mut total_ticks: u64 = 0;
    let mut active_ticks: u64 = 0;
    let mut weighted: f64 = 0.0;
    let mut covered: u64 = 0;
    let mut active_idx: usize = 0;

    for s in states {
        total_ticks += s.ticks;
        if is_idle_state(&s.name) {
            continue;
        }
        active_ticks += s.ticks;
        // Active P-states beyond the freq table contribute to utilisation but
        // not the weighted-frequency average (no MHz known for them).
        if let Some(&f) = freqs.get(active_idx) {
            weighted += f64::from(f) * s.ticks as f64;
            covered += s.ticks;
        }
        active_idx += 1;
    }

    if total_ticks == 0 || active_ticks == 0 {
        return (0, 0.0);
    }

    let utilization = active_ticks as f32 / total_ticks as f32;
    let avg_freq = if covered > 0 {
        (weighted / covered as f64) as u32
    } else {
        0
    };
    (avg_freq, utilization)
}

fn cluster_metrics(states: &[StateResidency], freqs: &[u32]) -> ClusterMetrics {
    let (freq_mhz, utilization) = calc_utilization(states, freqs);
    ClusterMetrics {
        freq_mhz,
        utilization,
    }
}

// ── Window accumulator ────────────────────────────────────────────────────────

/// Energy and time summed over one window. Kept in joules so that the division
/// by time happens once, weighting every part of the window equally.
#[derive(Default)]
struct Accum {
    cpu_joules: f64,
    gpu_joules: f64,
    ane_joules: f64,
    dram_joules: f64,
    interval_ms: f32,
}

impl Accum {
    /// Average watts over the window; zero if nothing was sampled.
    fn watts(&self, joules: f64) -> f32 {
        if self.interval_ms > 0.0 {
            (joules / (f64::from(self.interval_ms) / 1000.0)) as f32
        } else {
            0.0
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn sr(name: &str, ticks: u64) -> StateResidency {
        StateResidency {
            name: name.into(),
            ticks,
        }
    }

    // ── is_idle_state ─────────────────────────────────────────────────────────

    #[test]
    fn idle_state_names_recognized() {
        for name in ["IDLE", "DOWN", "OFF", "SWOFF"] {
            assert!(is_idle_state(name), "{name} should be idle");
        }
    }

    #[test]
    fn active_state_names_not_idle() {
        for name in ["V0P7", "V1P18", "P1", "P2", "1308 MHz", "NON_IDLE", ""] {
            assert!(!is_idle_state(name), "{name} should not be idle");
        }
    }

    // ── calc_utilization ──────────────────────────────────────────────────────

    #[test]
    fn all_idle_returns_zero() {
        let states = vec![sr("IDLE", 10_000)];
        let (freq, util) = calc_utilization(&states, &[]);
        assert_eq!(util, 0.0);
        assert_eq!(freq, 0);
    }

    #[test]
    fn all_active_returns_one() {
        let states = vec![sr("V0P7", 10_000)];
        let (freq, util) = calc_utilization(&states, &[1000]);
        assert!((util - 1.0).abs() < 1e-6);
        assert_eq!(freq, 1000);
    }

    #[test]
    fn half_idle_half_active() {
        let states = vec![sr("IDLE", 5_000), sr("V0P5", 5_000)];
        let (freq, util) = calc_utilization(&states, &[2000]);
        assert!((util - 0.5).abs() < 1e-6);
        assert_eq!(freq, 2000);
    }

    #[test]
    fn weighted_freq_two_active_states() {
        // 1000 ticks @ 1000 MHz, 3000 ticks @ 3000 MHz → avg = (1000+9000)/4000 = 2500
        let states = vec![sr("IDLE", 0), sr("V0P1", 1_000), sr("V0P3", 3_000)];
        let (freq, util) = calc_utilization(&states, &[1000, 3000]);
        assert!((util - 1.0).abs() < 1e-6, "util={util}");
        assert_eq!(freq, 2500);
    }

    #[test]
    fn empty_freq_table_gives_zero_mhz_but_correct_util() {
        let states = vec![sr("IDLE", 1_000), sr("V0P7", 1_000)];
        let (freq, util) = calc_utilization(&states, &[]);
        assert!((util - 0.5).abs() < 1e-6);
        assert_eq!(freq, 0);
    }

    #[test]
    fn zero_total_ticks_returns_zero() {
        let states = vec![sr("IDLE", 0), sr("V0P7", 0)];
        let (freq, util) = calc_utilization(&states, &[1000]);
        assert_eq!(util, 0.0);
        assert_eq!(freq, 0);
    }

    #[test]
    fn multiple_idle_states_all_skipped() {
        let states = vec![
            sr("IDLE", 8_000),
            sr("DOWN", 1_000),
            sr("V0P1", 500),
            sr("V0P2", 500),
        ];
        let (_, util) = calc_utilization(&states, &[1000, 2000]);
        assert!((util - 0.1).abs() < 1e-6, "util={util}");
    }

    // ── add_ticks ──────────────────────────────────────────────────────────

    #[test]
    fn add_ticks_into_empty_clones_source() {
        let mut accum = Vec::new();
        let src = vec![sr("IDLE", 100), sr("V0P1", 50)];
        add_ticks(&mut accum, &src);
        assert_eq!(accum.len(), 2);
        assert_eq!(accum[0].ticks, 100);
        assert_eq!(accum[1].ticks, 50);
    }

    #[test]
    fn add_ticks_accumulates_by_index() {
        let mut accum = vec![sr("IDLE", 100), sr("V0P1", 50)];
        let src = vec![sr("IDLE", 200), sr("V0P1", 75)];
        add_ticks(&mut accum, &src);
        assert_eq!(accum[0].ticks, 300);
        assert_eq!(accum[1].ticks, 125);
        assert_eq!(accum[0].name, "IDLE");
    }

    /// Channels of different lengths in one cluster must not wipe each other.
    #[test]
    fn add_ticks_keeps_every_core_when_state_counts_differ() {
        let long = [sr("IDLE", 10), sr("P1", 20), sr("P2", 30)];
        let short = [sr("IDLE", 1), sr("P1", 2)];
        for order in [[&long[..], &short[..]], [&short[..], &long[..]]] {
            let mut accum = Vec::new();
            for src in order {
                add_ticks(&mut accum, src);
            }
            let ticks: Vec<u64> = accum.iter().map(|s| s.ticks).collect();
            assert_eq!(ticks, [11, 22, 30]);
        }
    }

    // ── accumulate ───────────────────────────────────────────────────────────

    fn channel(
        group: ChannelGroup,
        name: &str,
        kind: ChannelKind,
    ) -> crate::ioreport::ChannelSample {
        crate::ioreport::ChannelSample {
            group,
            channel: name.into(),
            kind,
            ..Default::default()
        }
    }

    fn route(channels: &[crate::ioreport::ChannelSample]) -> Vec<RouteTag> {
        let layout = Layout::of(channels);
        channels
            .iter()
            .map(|ch| classify_channel(ch, layout))
            .collect()
    }

    /// Channel names per chip, as listed by macmon.
    #[test]
    fn cpu_cores_route_correctly_on_every_chip() {
        use RouteTag::{ClusterEorM as Low, ClusterP as High};
        for (chip, cores) in [
            ("M1-M5", &[("ECPU0", Low), ("PCPU0", High)][..]),
            ("M5 Max", &[("MCPU0", Low), ("PCPU0", High)]),
            (
                "Ultra",
                &[("DIE_0_ECPU_CPU0", Low), ("DIE_1_PCPU1_CPU0", High)],
            ),
            (
                "M6",
                &[
                    ("EACC_ECPU0", Low),
                    ("PACC0_MCPU2", High),
                    ("PACC0_PCPU0", High),
                ],
            ),
        ] {
            let channels: Vec<_> = cores
                .iter()
                .map(|(name, _)| {
                    channel(
                        ChannelGroup::CpuStats,
                        name,
                        ChannelKind::States(Vec::new()),
                    )
                })
                .collect();
            let want: Vec<RouteTag> = cores.iter().map(|&(_, tag)| tag).collect();
            assert_eq!(route(&channels), want, "{chip}");
        }
    }

    #[test]
    fn gpu_energy_is_counted_once_whichever_channels_exist() {
        use RouteTag::{EnergyGpu as Gpu, Skip};
        for (names, want) in [
            (&["GPU", "GPU Energy"][..], &[Skip, Gpu][..]),
            (&["GPU Energy"], &[Gpu]),
            (&["GPU"], &[Gpu]),
        ] {
            let channels: Vec<_> = names
                .iter()
                .map(|name| channel(ChannelGroup::EnergyModel, name, ChannelKind::Energy(1)))
                .collect();
            assert_eq!(route(&channels), want, "{names:?}");
        }
    }

    /// Run several reads through one window, as `get_metrics` does.
    fn window(reads: &[(f32, i64, [u64; 3])]) -> (f32, ClusterMetrics) {
        let mut acc = Accum::default();
        let (mut e, mut p, mut g) = (Vec::new(), Vec::new(), Vec::new());
        for &(ms, mj, [idle, slow, fast]) in reads {
            let channels = [
                channel(
                    ChannelGroup::EnergyModel,
                    "CPU Energy",
                    ChannelKind::Energy(mj),
                ),
                channel(
                    ChannelGroup::CpuStats,
                    "PCPU0",
                    ChannelKind::States(vec![sr("IDLE", idle), sr("P1", slow), sr("P2", fast)]),
                ),
            ];
            let routing = route(&channels);
            acc.interval_ms += ms;
            accumulate(&channels, &routing, &mut e, &mut p, &mut g, &mut acc);
        }
        (
            acc.watts(acc.cpu_joules),
            cluster_metrics(&p, &[1000, 4000]),
        )
    }

    /// Splitting a window into reads must not change the answer — including
    /// uneven reads, and a core that sleeps through most of them. Averaging the
    /// per-read frequencies instead would report 1000 MHz here, not 4000.
    #[test]
    fn splitting_a_window_does_not_change_the_result() {
        let whole = window(&[(1000.0, 5_000, [900, 0, 100])]);
        let split = window(&[
            (100.0, 4_000, [0, 0, 100]),
            (300.0, 500, [300, 0, 0]),
            (300.0, 250, [300, 0, 0]),
            (300.0, 250, [300, 0, 0]),
        ]);
        assert_eq!(whole, split);
        assert!((whole.0 - 5.0).abs() < 1e-6, "watts = {}", whole.0);
        assert_eq!(whole.1.freq_mhz, 4000);
        assert!((whole.1.utilization - 0.1).abs() < 1e-6);
    }

    #[test]
    fn a_window_without_samples_is_zero_not_nan() {
        let (watts, cluster) = window(&[]);
        assert_eq!(watts, 0.0);
        assert_eq!(cluster, ClusterMetrics::default());
    }

    #[test]
    fn reset_ticks_preserves_names() {
        let mut accum = vec![sr("IDLE", 100), sr("V0P1", 50)];
        reset_ticks(&mut accum);
        assert_eq!(accum[0].ticks, 0);
        assert_eq!(accum[1].ticks, 0);
        assert_eq!(accum[0].name, "IDLE");
        assert_eq!(accum[1].name, "V0P1");
    }

    // ── CPU cluster classifier ───────────────────────────────────────────────

    #[test]
    fn classify_bare_cluster_names() {
        assert_eq!(classify_cpu_core("PCPU"), Some(CpuCore::P));
        assert_eq!(classify_cpu_core("PCPU0"), Some(CpuCore::P));
        assert_eq!(classify_cpu_core("ECPU"), Some(CpuCore::E));
        assert_eq!(classify_cpu_core("ECPU0"), Some(CpuCore::E));
        assert_eq!(classify_cpu_core("MCPU"), Some(CpuCore::M));
        assert_eq!(classify_cpu_core("MCPU1"), Some(CpuCore::M));
    }

    #[test]
    fn classify_strips_die_prefix() {
        assert_eq!(classify_cpu_core("DIE_0_PCPU0"), Some(CpuCore::P));
        assert_eq!(classify_cpu_core("DIE_1_ECPU"), Some(CpuCore::E));
        assert_eq!(classify_cpu_core("DIE_12_MCPU"), Some(CpuCore::M));
    }

    #[test]
    fn classify_rejects_substring_matches() {
        // Must be prefix-anchored — no accidental routing for nearby names.
        assert_eq!(classify_cpu_core("APCPU"), None);
        assert_eq!(classify_cpu_core("XECPU"), None);
        assert_eq!(classify_cpu_core("GPU"), None);
        assert_eq!(classify_cpu_core(""), None);
    }

    #[test]
    fn classify_preserves_original_on_malformed_die_prefix() {
        // DIE_ without a numeric segment — not a DIE prefix, keep whole name.
        assert_eq!(classify_cpu_core("DIE_X_PCPU"), None);
        assert_eq!(classify_cpu_core("DIE_PCPU"), None);
    }
}
