//! macOS Apple Silicon power and performance monitoring via IOKit SMC and IOReport FFI.
//!
//! No subprocess, no parsing, no `sudo`. All reads go directly to kernel interfaces.
//!
//! # Quick start
//!
//! ```no_run
//! // Averaged metrics over a 1-second window
//! let mut sampler = power_monitor::Sampler::new().unwrap();
//! let m = sampler.get_metrics(1000);
//! println!("CPU {:.2} W  GPU {:.2} W  sys {:.2} W", m.cpu_power, m.gpu_power, m.sys_power);
//! println!("PCPU {:.0}% @ {} MHz", m.pcpu.utilization * 100.0, m.pcpu.freq_mhz);
//! ```
//!
//! # Individual subsystems
//!
//! ```no_run
//! // SMC snapshot (power, temp, fans, voltage, current, battery)
//! let mut smc = power_monitor::Smc::open().unwrap();
//! let snap = smc.snapshot();
//! println!("System power: {:.1} W", snap.power.system);
//! println!("GPU temp: {:.1} °C", snap.thermal.gpu);
//! if snap.battery.is_present() {
//!     println!("Battery: {:.0}%", snap.battery.state_of_charge());
//! }
//!
//! // Arbitrary SMC key (see Apple SMC reverse-engineering docs)
//! if let Some(t) = smc.read_f32(b"Tp0a") {
//!     println!("P-cluster temp: {:.1} °C", t);
//! }
//! ```
//!
//! ```no_run
//! // Raw IOReport multi-group sampling — full control over channel routing
//! let mut ior = power_monitor::MultiGroupSampler::new().unwrap();
//! std::thread::sleep(std::time::Duration::from_millis(500));
//! let _interval_ms = ior.sample();
//! for ch in ior.channels() {
//!     println!("{}/{}: {:?}", ch.group.label(), ch.channel, ch.kind);
//! }
//! ```
//!
//! # Platform
//!
//! This crate compiles and runs **only on macOS** (Apple Silicon or Intel for SMC reads;
//! IOReport state channels require Apple Silicon for CPU/GPU utilisation data).

// TODO: publish to crates.io, Homebrew formula, MacPorts port
#![cfg(target_os = "macos")]

pub mod event;
mod fan;
pub mod ffi;
pub mod ioreport;
pub mod memory;
pub mod sampler;
pub mod serialize;
pub mod soc;

pub use event::{EventHook, SamplerEvent, set_event_hook};

pub use ioreport::{
    ChannelGroup,
    ChannelKind,
    ChannelSample,
    EnergyAccumulator,
    EnergyModel, // EnergyModel is a type alias for EnergySampler
    EnergyReading,
    EnergySampler,
    EnergyUnit,
    MultiGroupSampler,
    RawChannel,
    StateResidency,
};
pub use memory::{MemoryInfo, SwapInfo, read_memory, read_swap};
pub use sampler::{ClusterMetrics, Metrics, Sampler};
pub use soc::{PerfLevel, SocInfo};

/// Convenience alias for `Result<T, SmcError>`.
pub type SmcResult<T> = Result<T, SmcError>;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem;

// ── IOKit / Mach FFI ──────────────────────────────────────────────────────────

type IOReturn = i32;
type IOConnectT = u32;
type MachPortT = u32;

const KERNEL_INDEX_SMC: u32 = 2;
const SMC_CMD_WRITE_BYTES: u8 = 6;
const SMC_CMD_READ_BYTES: u8 = 5;
const SMC_CMD_GET_KEY_FROM_INDEX: u8 = 8;
const SMC_CMD_READ_KEYINFO: u8 = 9;

/// `kIOReturnUnderrun` — the driver returned less data than expected.
const KIO_RETURN_UNDERRUN: IOReturn = 0xE000_02E7_u32 as i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct SmcKeyData {
    key: u32,
    vers: [u8; 6],
    p_limit_data: [u8; 16],
    key_info: SmcKeyInfoData,
    result: u8,
    status: u8,
    data8: u8,
    data32: u32,
    bytes: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SmcKeyInfoData {
    data_size: u32,
    data_type: u32,
    data_attributes: u8,
}

impl SmcKeyData {
    /// A zeroed request for `command` on `key`.
    fn request(command: u8, key: u32) -> Self {
        // SAFETY: every field is a plain integer or integer array.
        let mut req = unsafe { mem::zeroed::<Self>() };
        req.key = key;
        req.data8 = command;
        req
    }
}

unsafe extern "C" {
    fn mach_task_self() -> MachPortT;
    fn IOServiceGetMatchingService(main_port: MachPortT, matching: *const c_void) -> u32;
    fn IOServiceMatching(name: *const u8) -> *const c_void;
    fn IOServiceOpen(
        service: u32,
        task: MachPortT,
        conn_type: u32,
        connect: *mut IOConnectT,
    ) -> IOReturn;
    fn IOServiceClose(connect: IOConnectT) -> IOReturn;
    fn IOConnectCallStructMethod(
        connection: IOConnectT,
        selector: u32,
        input: *const SmcKeyData,
        input_size: usize,
        output: *mut SmcKeyData,
        output_size: *mut usize,
    ) -> IOReturn;
    fn IOObjectRelease(object: u32) -> IOReturn;
}

const fn four_cc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

// ── Decoders ──────────────────────────────────────────────────────────────────

/// How to interpret raw SMC bytes as an `f32`.
///
/// Float / fixed-point types (`flt `, `sp78`, `ioft`) are always little-endian
/// on Apple Silicon. Multi-byte integers come in **both** byte orders; see
/// [`Endian::of_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decoder {
    /// IEEE 754 single-precision, little-endian (`flt `).
    Flt,
    /// Signed 8.8 fixed-point, little-endian (`sp78`).
    Sp78,
    /// Unsigned 16.16 fixed-point, little-endian (`ioft`).
    Ioft,
    /// Unsigned 8-bit integer (`ui8 `).
    Ui8,
    /// Unsigned 16-bit integer (`ui16`).
    Ui16(Endian),
    /// Signed 16-bit integer (`si16`).
    Si16(Endian),
    /// Unsigned 32-bit integer (`ui32`).
    Ui32(Endian),
    /// Signed 32-bit integer (`si32`).
    Si32(Endian),
}

/// Byte order of a multi-byte integer key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

/// Key attribute bit marking an integer key as little-endian.
///
/// Undocumented, inferred on an M5: 79 of the 82 integer keys whose byte order
/// is evident from their value follow it.
const SMC_ATTR_LITTLE_ENDIAN: u8 = 0x04;

impl Endian {
    /// Byte order of the integer key `key`.
    ///
    /// Keys the Linux driver for Apple's SMC (`macsmc`) knows about follow its
    /// rules, which are tested on more chips than we have: `#KEY` is
    /// big-endian, and battery keys are little-endian except `B0RM`, which was
    /// big-endian before system firmware 27. Others go by their attributes.
    fn of_key(key: u32, attributes: u8, firmware_27: bool) -> Self {
        let little = match &key.to_be_bytes() {
            b"#KEY" => false,
            b"B0RM" => firmware_27,
            [b'B', b'0', ..] => true,
            _ => attributes & SMC_ATTR_LITTLE_ENDIAN != 0,
        };
        if little { Endian::Little } else { Endian::Big }
    }

    /// Convert between this byte order and native. Its own inverse, so it
    /// serves both decoding and encoding.
    fn order<const N: usize>(self, mut bytes: [u8; N]) -> [u8; N] {
        let native = if cfg!(target_endian = "little") {
            Endian::Little
        } else {
            Endian::Big
        };
        if self != native {
            bytes.reverse();
        }
        bytes
    }
}

impl Decoder {
    /// Pick the decoder for an SMC type code, or `None` if it's unsupported.
    fn for_type(data_type: [u8; 4], endian: Endian) -> Option<Self> {
        Some(match &data_type {
            b"flt " => Decoder::Flt,
            b"sp78" => Decoder::Sp78,
            b"ioft" => Decoder::Ioft,
            b"ui8 " => Decoder::Ui8,
            b"ui16" => Decoder::Ui16(endian),
            b"si16" => Decoder::Si16(endian),
            b"ui32" => Decoder::Ui32(endian),
            b"si32" => Decoder::Si32(endian),
            _ => return None,
        })
    }

    fn decode(self, bytes: &[u8; 32]) -> f32 {
        match self {
            Decoder::Flt => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            Decoder::Sp78 => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 256.0,
            Decoder::Ioft => {
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 65536.0
            }
            Decoder::Ui8 => bytes[0] as f32,
            Decoder::Ui16(e) => u16::from_ne_bytes(e.order([bytes[0], bytes[1]])) as f32,
            Decoder::Si16(e) => i16::from_ne_bytes(e.order([bytes[0], bytes[1]])) as f32,
            Decoder::Ui32(e) => {
                u32::from_ne_bytes(e.order([bytes[0], bytes[1], bytes[2], bytes[3]])) as f32
            }
            Decoder::Si32(e) => {
                i32::from_ne_bytes(e.order([bytes[0], bytes[1], bytes[2], bytes[3]])) as f32
            }
        }
    }

    fn encode(self, value: f32, bytes: &mut [u8; 32]) {
        match self {
            Decoder::Flt => bytes[..4].copy_from_slice(&value.to_le_bytes()),
            Decoder::Sp78 => bytes[..2].copy_from_slice(&((value * 256.0) as i16).to_le_bytes()),
            Decoder::Ioft => bytes[..4].copy_from_slice(&((value * 65536.0) as u32).to_le_bytes()),
            Decoder::Ui8 => bytes[0] = value as u8,
            Decoder::Ui16(e) => {
                bytes[..2].copy_from_slice(&e.order((value as u16).to_ne_bytes()));
            }
            Decoder::Si16(e) => {
                bytes[..2].copy_from_slice(&e.order((value as i16).to_ne_bytes()));
            }
            Decoder::Ui32(e) => {
                bytes[..4].copy_from_slice(&e.order((value as u32).to_ne_bytes()));
            }
            Decoder::Si32(e) => {
                bytes[..4].copy_from_slice(&e.order((value as i32).to_ne_bytes()));
            }
        }
    }
}

// ── Key table ─────────────────────────────────────────────────────────────────

/// Pre-resolved SMC key: encoded four-cc, cached data size/type, decoder.
#[derive(Clone, Copy)]
struct ResolvedKey {
    key: u32,
    data_size: u32,
    data_type: u32,
    decoder: Decoder,
}

// Key indices into the pre-resolved array.
// Power
const K_PSTR: usize = 0; // system total rail
const K_PPBR: usize = 1; // SoC package base rail
const K_PHPC: usize = 2; // P-core (HPC) cluster
const K_PDTR: usize = 3; // intermediate DC rail (NOT DRAM — see VD0R)
const K_PCPT: usize = 4; // CPU package total
const K_PGTR: usize = 5; // GPU rail (absent on some SKUs)
const K_PANT: usize = 6; // Apple Neural Engine
const K_PSDC: usize = 7; // SoC domain
const K_PBUS: usize = 8; // bus power
// Temperature
const K_TP04: usize = 9; // E-cluster aggregate
const K_TP0A: usize = 10; // P-cluster aggregate
const K_TG0D: usize = 11; // GPU die D
const K_TW0P: usize = 12; // wireless module
const K_TA0P: usize = 13; // ambient air (present on Pro/Max; absent on base)
const K_TS0S: usize = 14; // SSD
const K_TB0P: usize = 15; // battery proximity (absent on desktops)
const K_TC0P: usize = 16; // CPU proximity
const K_TG0A: usize = 17; // GPU die A
const K_TG0P: usize = 18; // GPU proximity
const K_TM0A: usize = 19; // memory controller
// Fan
const K_FNUM: usize = 20; // number of fans (ui8)
const K_F0AC: usize = 21; // fan 0 actual RPM
const K_F0TG: usize = 22; // fan 0 target RPM
const K_F0MN: usize = 23; // fan 0 min RPM
const K_F0MX: usize = 24; // fan 0 max RPM
const K_F1AC: usize = 25; // fan 1 actual RPM
const K_F1TG: usize = 26; // fan 1 target RPM
const K_F1MN: usize = 27; // fan 1 min RPM
const K_F1MX: usize = 28; // fan 1 max RPM
// Voltage
const K_VP0R: usize = 29; // 12 V supply rail
const K_VD0R: usize = 30; // ~20 V intermediate DC rail (VD0R × ID0R ≈ PDTR)
const K_VC0C: usize = 31; // CPU core VDD
const K_VG0C: usize = 32; // GPU core VDD
// Current
const K_ID0R: usize = 33; // current on VD0R rail
const K_IC0C: usize = 34; // CPU core current
const K_IG0C: usize = 35; // GPU core current
// Battery (all absent / zero on non-portable hardware)
const K_B0AV: usize = 36; // voltage, mV
const K_B0AC: usize = 37; // current, mA  (negative = discharging)
const K_B0AP: usize = 38; // average power, mW (negative = discharging)
const K_B0RM: usize = 39; // remaining capacity, mAh
const K_B0FC: usize = 40; // full-charge capacity, mAh

const KEY_COUNT: usize = 41;

/// Prefixes of the CPU core temperature sensors. The first group with any key
/// present is used in full.
///
/// Which keys exist differs on every chip, but the prefixes don't: `Tp` is the
/// performance cores, always the hottest. M3 has no `Tp`; its cores are under
/// `Te`, `Tf0` and `Tf4`.
const CPU_TEMP_PREFIXES: [&[&[u8]]; 2] = [&[b"Tp"], &[b"Te", b"Tf0", b"Tf4"]];

/// Prefixes of the GPU die temperature sensors, chosen the same way.
const GPU_TEMP_PREFIXES: [&[&[u8]]; 2] = [&[b"Tg"], &[b"Tf1", b"Tf2"]];

/// Hottest reading believed, in °C. Silicon throttles well below this, so
/// anything above is not a temperature.
const MAX_PLAUSIBLE_TEMP: f32 = 125.0;

/// Max of present readings, `f32::NAN` when all inputs are `None`.
fn max_present(reads: impl IntoIterator<Item = Option<f32>>) -> f32 {
    reads.into_iter().flatten().fold(f32::NAN, f32::max)
}

const ALL_KEYS: [&[u8; 4]; KEY_COUNT] = [
    // power
    b"PSTR", b"PPBR", b"PHPC", b"PDTR", b"PCPT", b"PGTR", b"PANT", b"PSDC", b"PBUS",
    // temperature
    b"Tp04", b"Tp0a", b"Tg0d", b"TW0P", b"TA0P", b"Ts0S", b"Tb0P", b"TC0P", b"Tg0a", b"TG0P",
    b"Tm0a", // fan
    b"FNum", b"F0Ac", b"F0Tg", b"F0Mn", b"F0Mx", b"F1Ac", b"F1Tg", b"F1Mn", b"F1Mx",
    // voltage
    b"VP0R", b"VD0R", b"VC0C", b"VG0C", // current
    b"ID0R", b"IC0C", b"IG0C", // battery
    b"B0AV", b"B0AC", b"B0AP", b"B0RM", b"B0FC",
];

// ── Error ─────────────────────────────────────────────────────────────────────

/// Errors returned by [`Smc::open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SmcError {
    /// `IOServiceGetMatchingService` found no `AppleSMC` service.
    /// Usually means the process is running in an environment without SMC access
    /// (VM, Docker, or non-macOS).
    ServiceNotFound,
    /// `IOServiceOpen` failed with the given `kern_return_t` code.
    OpenFailed(i32),
}

impl std::fmt::Display for SmcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SmcError::ServiceNotFound => write!(f, "AppleSMC service not found"),
            SmcError::OpenFailed(kr) => write!(f, "IOServiceOpen failed: kern_return_t {kr}"),
        }
    }
}

impl std::error::Error for SmcError {}

/// Errors returned by [`Smc::write_f32`] and fan control methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SmcWriteError {
    /// The SMC key does not exist on this hardware or uses an unsupported type.
    KeyNotFound,
    /// `IOConnectCallStructMethod` failed with the given `kern_return_t` code.
    /// Common cause: writing without root privileges. Small positive codes are
    /// the SMC's own in-band status (e.g. `0x84` = key not found).
    IoError(i32),
    /// The value to write is non-finite (NaN/±∞) or otherwise outside the safe
    /// range for the key. Rejected before touching hardware — e.g. refusing to
    /// command a fan to 0 RPM when its max-RPM key reads back as 0.
    InvalidValue,
}

impl std::fmt::Display for SmcWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SmcWriteError::KeyNotFound => write!(f, "SMC key not found on this hardware"),
            SmcWriteError::IoError(kr) => write!(f, "SMC write failed: kern_return_t {kr}"),
            SmcWriteError::InvalidValue => {
                write!(f, "refused to write an unsafe/out-of-range SMC value")
            }
        }
    }
}

impl std::error::Error for SmcWriteError {}

// ── Smc ───────────────────────────────────────────────────────────────────────

/// Connection to the Apple SMC with pre-resolved key metadata.
///
/// Open once with [`Smc::open`]. Each [`Smc::snapshot`] issues one kernel
/// call per key (41 calls total). Reads of individual sub-groups are cheaper.
///
/// `Smc` is `Send` but not `Sync` — do not share across threads without
/// external synchronisation.
pub struct Smc {
    conn: IOConnectT,
    keys: [Option<ResolvedKey>; KEY_COUNT],
    // Arbitrary-key resolution cache for `read_f32`. Populated lazily; absent
    // keys are stored as `None` so the two-call resolve path isn't repeated.
    cache: RefCell<HashMap<u32, Option<ResolvedKey>>>,
    // CPU core + GPU die temp sensors found at `open()`.
    cpu_temp_keys: Vec<ResolvedKey>,
    gpu_temp_keys: Vec<ResolvedKey>,
    /// System firmware 27 or later, which changed `B0RM`'s byte order.
    firmware_27: bool,
}

// SAFETY: IOConnectT is a Mach port that is safe to move across threads.
// RefCell<HashMap> is Send (but not Sync, which is fine — Smc is !Sync).
unsafe impl Send for Smc {}

impl Smc {
    /// Open the SMC and pre-resolve all keys. One-time cost (~200 kernel calls).
    pub fn open() -> Result<Self, SmcError> {
        let conn = unsafe {
            let matching = IOServiceMatching(c"AppleSMC".as_ptr() as *const u8);
            if matching.is_null() {
                return Err(SmcError::ServiceNotFound);
            }

            let service = IOServiceGetMatchingService(0, matching);
            if service == 0 {
                return Err(SmcError::ServiceNotFound);
            }

            let mut conn: IOConnectT = 0;
            let kr = IOServiceOpen(service, mach_task_self(), 0, &mut conn);
            IOObjectRelease(service);
            if kr != 0 {
                return Err(SmcError::OpenFailed(kr));
            }
            conn
        };

        let mut smc = Smc {
            conn,
            keys: [None; KEY_COUNT],
            cache: RefCell::new(HashMap::new()),
            cpu_temp_keys: Vec::new(),
            gpu_temp_keys: Vec::new(),
            firmware_27: false,
        };
        // How the Linux driver tells: this key shrank from 4 bytes to 1. Must
        // come before anything is resolved.
        smc.firmware_27 = smc
            .lookup(four_cc(b"BCF0"))
            .is_some_and(|info| info.data_size == 1);

        for (i, key_bytes) in ALL_KEYS.iter().enumerate() {
            smc.keys[i] = smc.resolve_key(key_bytes);
        }

        smc.cpu_temp_keys = smc.find_sensors(&CPU_TEMP_PREFIXES);
        smc.gpu_temp_keys = smc.find_sensors(&GPU_TEMP_PREFIXES);

        Ok(smc)
    }

    /// Read a pre-resolved key by index. One kernel call. Returns `0.0` if the
    /// key was absent at `open()` or the kernel call fails.
    #[inline]
    fn read(&self, idx: usize) -> f32 {
        let Some(rk) = self.keys[idx] else { return 0.0 };
        self.read_resolved(rk).unwrap_or(0.0)
    }

    /// Issue one SMC command. Every read, write and lookup goes through here so
    /// all three ways it can fail are always checked: the mach call itself, a
    /// short reply, and the SMC's in-band status. The last matters most —
    /// AppleSMC returns mach success with a non-zero `result` (e.g. `0x84` =
    /// key not found) when the operation didn't happen.
    fn call(&self, req: &SmcKeyData) -> Result<SmcKeyData, i32> {
        const SIZE: usize = mem::size_of::<SmcKeyData>();
        // SAFETY: `SmcKeyData` is plain integers, so all-zero is valid, and
        // both pointers cover `SIZE` bytes for the duration of the call.
        let mut out = unsafe { mem::zeroed::<SmcKeyData>() };
        let mut out_size = SIZE;
        let kr = unsafe {
            IOConnectCallStructMethod(
                self.conn,
                KERNEL_INDEX_SMC,
                req,
                SIZE,
                &mut out,
                &mut out_size,
            )
        };
        if kr != 0 {
            return Err(kr);
        }
        if out_size < SIZE {
            return Err(KIO_RETURN_UNDERRUN);
        }
        if out.result != 0 {
            return Err(i32::from(out.result));
        }
        Ok(out)
    }

    /// Execute a single SMC read for an already-resolved key. Returns `None`
    /// when the read fails (distinct from a key legitimately reading 0).
    #[inline]
    fn read_resolved(&self, rk: ResolvedKey) -> Option<f32> {
        let mut req = SmcKeyData::request(SMC_CMD_READ_BYTES, rk.key);
        req.key_info.data_size = rk.data_size;
        let out = self.call(&req).ok()?;
        Some(rk.decoder.decode(&out.bytes))
    }

    /// Read an arbitrary SMC key by its four-CC code.
    ///
    /// The first call for a given key costs two kernel calls (resolve + read);
    /// subsequent calls for the same key hit an in-memory cache and cost one.
    /// Absent keys are cached too — they don't re-trigger resolve on retry.
    ///
    /// Supported SMC data types: `flt ` (IEEE 754 float), `sp78` (signed 8.8
    /// fixed-point), `ioft` (unsigned 16.16 fixed-point), `ui8`, `ui16`, `si16`,
    /// `ui32`, `si32`. Keys using other types return `None`.
    ///
    /// Returns `None` if the key is absent on this hardware or uses an unsupported type.
    pub fn read_f32(&self, key: &[u8; 4]) -> Option<f32> {
        let key_u32 = four_cc(key);
        // Hot path: cache hit takes only an immutable borrow.
        if let Some(&entry) = self.cache.borrow().get(&key_u32) {
            return entry.and_then(|rk| self.read_resolved(rk));
        }
        let resolved = self.resolve_key(key);
        self.cache.borrow_mut().insert(key_u32, resolved);
        resolved.and_then(|rk| self.read_resolved(rk))
    }

    /// Write a resolved key. One kernel call. Returns `Err` with the
    /// `kern_return_t` or SMC status on failure.
    fn write_resolved(&self, rk: ResolvedKey, value: f32) -> Result<(), i32> {
        let mut req = SmcKeyData::request(SMC_CMD_WRITE_BYTES, rk.key);
        req.key_info.data_size = rk.data_size;
        req.key_info.data_type = rk.data_type;
        rk.decoder.encode(value, &mut req.bytes);
        self.call(&req).map(|_| ())
    }

    /// Write a value to an arbitrary SMC key by its four-CC code.
    ///
    /// The value is encoded according to the key's data type (discovered
    /// automatically). Requires root privileges for most keys.
    ///
    /// Returns `Err` if the key is absent or the kernel rejects the write.
    pub fn write_f32(&self, key: &[u8; 4], value: f32) -> Result<(), SmcWriteError> {
        // Never encode a non-finite value: the integer encoders saturate NaN to
        // 0, which would silently command e.g. a fan target of 0 RPM. Reject at
        // the single write choke-point so no caller can slip one through.
        if !value.is_finite() {
            return Err(SmcWriteError::InvalidValue);
        }
        let key_u32 = four_cc(key);
        if let Some(&entry) = self.cache.borrow().get(&key_u32) {
            return match entry {
                Some(rk) => self
                    .write_resolved(rk, value)
                    .map_err(SmcWriteError::IoError),
                None => Err(SmcWriteError::KeyNotFound),
            };
        }
        let resolved = self.resolve_key(key);
        self.cache.borrow_mut().insert(key_u32, resolved);
        match resolved {
            Some(rk) => self
                .write_resolved(rk, value)
                .map_err(SmcWriteError::IoError),
            None => Err(SmcWriteError::KeyNotFound),
        }
    }

    // ── Key enumeration ──────────────────────────────────────────────────────

    /// Total number of SMC keys on this machine (reads the `#KEY` meta-key).
    pub fn key_count(&self) -> u32 {
        // #KEY is a ui32 key that stores the total key count.
        self.read_f32(b"#KEY").unwrap_or(0.0) as u32
    }

    /// Return the four-CC key name at the given index, or `None` on error.
    ///
    /// Iterate from `0..key_count()` to enumerate every available SMC key.
    pub fn key_at_index(&self, index: u32) -> Option<[u8; 4]> {
        let mut req = SmcKeyData::request(SMC_CMD_GET_KEY_FROM_INDEX, 0);
        req.data32 = index;
        match self.call(&req).ok()?.key {
            0 => None,
            key => Some(key.to_be_bytes()),
        }
    }

    /// Return all SMC key names present on this machine.
    ///
    /// Iterates every key by index — costs `key_count()` kernel calls.
    pub fn all_keys(&self) -> Vec<[u8; 4]> {
        let count = self.key_count();
        (0..count).filter_map(|i| self.key_at_index(i)).collect()
    }

    /// Every key starting with `prefix`. The SMC keeps its keys sorted, so this
    /// takes a dozen calls to find the first instead of listing thousands.
    fn keys_with_prefix(&self, prefix: &[u8]) -> Vec<[u8; 4]> {
        let count = self.key_count();
        let (mut low, mut high) = (0, count);
        while low < high {
            let mid = low + (high - low) / 2;
            match self.key_at_index(mid) {
                Some(key) if &key[..] < prefix => low = mid + 1,
                Some(_) => high = mid,
                None => return Vec::new(),
            }
        }
        (low..count)
            .map_while(|i| self.key_at_index(i))
            .take_while(|key| key.starts_with(prefix))
            .collect()
    }

    /// Resolve the sensors of the first group that has any.
    fn find_sensors(&self, groups: &[&[&[u8]]]) -> Vec<ResolvedKey> {
        groups
            .iter()
            .map(|prefixes| {
                prefixes
                    .iter()
                    .flat_map(|prefix| self.keys_with_prefix(prefix))
                    .filter_map(|key| self.resolve_key(&key))
                    .collect::<Vec<_>>()
            })
            .find(|keys| !keys.is_empty())
            .unwrap_or_default()
    }

    /// Return raw key metadata: `(data_size, data_type_fourcc, data_attributes)`.
    pub fn key_info(&self, key: &[u8; 4]) -> Option<(u32, [u8; 4], u8)> {
        let info = self.lookup(four_cc(key))?;
        Some((
            info.data_size,
            info.data_type.to_be_bytes(),
            info.data_attributes,
        ))
    }

    // ── Grouped reads ────────────────────────────────────────────────────────

    /// Read just the full-system power rail (`PSTR`). One kernel call —
    /// prefer this over [`Self::read_power`] when only the system total is needed.
    pub fn read_system_power(&self) -> f32 {
        self.read(K_PSTR)
    }

    /// Returns `(cpu_c, gpu_c)`, each the max of populated per-core / per-die
    /// sensors, or `f32::NAN` when no key in the group resolves on this SKU.
    /// Rail-off sentinels (negative on Apple Silicon) pass through verbatim
    /// — caller is responsible for filtering implausible values.
    pub fn read_cpu_gpu_temps(&self) -> (f32, f32) {
        let hottest = |keys: &[ResolvedKey]| {
            max_present(
                keys.iter()
                    .map(|&key| self.read_resolved(key).filter(|t| *t <= MAX_PLAUSIBLE_TEMP)),
            )
        };
        (hottest(&self.cpu_temp_keys), hottest(&self.gpu_temp_keys))
    }

    /// Read all power-rail sensors (9 keys).
    pub fn read_power(&mut self) -> PowerReading {
        PowerReading {
            system: self.read(K_PSTR),
            package: self.read(K_PPBR),
            hpc_cluster: self.read(K_PHPC),
            dc_rail: self.read(K_PDTR),
            cpu: self.read(K_PCPT),
            gpu_rail: self.read(K_PGTR),
            ane: self.read(K_PANT),
            soc: self.read(K_PSDC),
            bus: self.read(K_PBUS),
        }
    }

    /// Read all temperature sensors (11 keys).
    pub fn read_thermals(&mut self) -> ThermalReading {
        ThermalReading {
            cpu_efficiency: self.read(K_TP04),
            cpu_performance: self.read(K_TP0A),
            gpu: self.read(K_TG0D),
            wireless: self.read(K_TW0P),
            ambient: self.read(K_TA0P),
            ssd: self.read(K_TS0S),
            battery: self.read(K_TB0P),
            cpu_proximity: self.read(K_TC0P),
            gpu_a: self.read(K_TG0A),
            gpu_proximity: self.read(K_TG0P),
            memory: self.read(K_TM0A),
        }
    }

    /// Read fan state for all fans present (up to 2). Uses `FNum` to determine count.
    pub fn read_fans(&mut self) -> FanReading {
        let raw = self.read(K_FNUM);
        let count = if raw.is_finite() {
            raw.clamp(0.0, 2.0) as u8
        } else {
            0
        };
        let fan0 = if count >= 1 {
            Some(FanState {
                rpm: self.read(K_F0AC),
                target_rpm: self.read(K_F0TG),
                min_rpm: self.read(K_F0MN),
                max_rpm: self.read(K_F0MX),
            })
        } else {
            None
        };
        let fan1 = if count >= 2 {
            Some(FanState {
                rpm: self.read(K_F1AC),
                target_rpm: self.read(K_F1TG),
                min_rpm: self.read(K_F1MN),
                max_rpm: self.read(K_F1MX),
            })
        } else {
            None
        };
        FanReading {
            count,
            fans: [fan0, fan1],
        }
    }

    /// Read voltage rails (4 keys).
    pub fn read_voltages(&mut self) -> VoltageReading {
        VoltageReading {
            rail_12v: self.read(K_VP0R),
            dc_rail: self.read(K_VD0R),
            cpu_core: self.read(K_VC0C),
            gpu_core: self.read(K_VG0C),
        }
    }

    /// Read current sensors (3 keys).
    pub fn read_currents(&mut self) -> CurrentReading {
        CurrentReading {
            dc_rail: self.read(K_ID0R),
            cpu_core: self.read(K_IC0C),
            gpu_core: self.read(K_IG0C),
        }
    }

    /// Read battery sensors (5 keys). All fields are `0.0` on desktop hardware.
    ///
    /// Check [`BatteryReading::is_present`] before using the values.
    pub fn read_battery(&mut self) -> BatteryReading {
        BatteryReading {
            voltage_mv: self.read(K_B0AV),
            // The gauge reports discharge as negative; the public field is the
            // other way round. Subtracting (not negating) keeps 0 from
            // becoming -0 on desktops.
            current_ma: 0.0 - self.read(K_B0AC),
            power_mw: self.read(K_B0AP),
            remaining_mah: self.read(K_B0RM),
            full_charge_mah: self.read(K_B0FC),
        }
    }

    /// Full snapshot: 41 kernel calls.
    pub fn snapshot(&mut self) -> SystemSnapshot {
        SystemSnapshot {
            power: self.read_power(),
            thermal: self.read_thermals(),
            fans: self.read_fans(),
            voltage: self.read_voltages(),
            current: self.read_currents(),
            battery: self.read_battery(),
        }
    }

    /// Read every CPU core temperature sensor (`Tp*`) found at `Smc::open`.
    /// Returns exactly one entry per sensor, in ascending key order. The number
    /// depends on the chip and is not the core count.
    pub fn read_per_core_cpu_temps(&self) -> Vec<f32> {
        self.cpu_temp_keys
            .iter()
            .map(|k| self.read_resolved(*k).unwrap_or(0.0))
            .collect()
    }

    // ── Fan control ─────────────────────────────────────────────────────────

    /// Number of fans present (0–2). Zero on fanless hardware.
    pub fn fan_count(&self) -> u8 {
        let raw = self.read(K_FNUM);
        if raw.is_finite() {
            raw.clamp(0.0, 2.0) as u8
        } else {
            0
        }
    }

    /// Hardware maximum RPM for the given fan index (0 or 1).
    pub fn fan_max_rpm(&self, fan: u8) -> f32 {
        match fan {
            0 => self.read(K_F0MX),
            1 => self.read(K_F1MX),
            _ => 0.0,
        }
    }

    /// Force all fans to their hardware maximum RPM. **Requires root privileges.**
    ///
    /// Immediate on M5. On M1–M4 macOS has to be made to release the fans first,
    /// so this blocks for a few seconds, and up to about 40 if that fails.
    ///
    /// On any failure mid-sequence, best-effort restores automatic control so
    /// a fan is never left stranded in forced mode. (A `SIGKILL` or crash while
    /// forced cannot be cleaned up from userspace — the fan holds its forced
    /// state until the OS thermal manager reclaims it.)
    pub fn set_fans_max(&self) -> Result<(), SmcWriteError> {
        fan::force_max(self, self.fan_count())
    }

    /// Restore all fans to automatic (OS-controlled) mode. **Requires root
    /// privileges**, unless they are automatic already.
    ///
    /// Every fan is attempted even if an earlier one fails, so one bad write
    /// can't leave the other fan forced; the first error is returned.
    pub fn set_fans_auto(&self) -> Result<(), SmcWriteError> {
        fan::restore_auto(self, self.fan_count())
    }

    // ── Internal ─────────────────────────────────────────────────────────────

    /// Fetch a key's metadata, or `None` if the key is absent.
    fn lookup(&self, key: u32) -> Option<SmcKeyInfoData> {
        let req = SmcKeyData::request(SMC_CMD_READ_KEYINFO, key);
        let info = self.call(&req).ok()?.key_info;
        (info.data_size != 0).then_some(info)
    }

    fn resolve_key(&self, key: &[u8; 4]) -> Option<ResolvedKey> {
        let key = four_cc(key);
        let info = self.lookup(key)?;
        Some(ResolvedKey {
            key,
            data_size: info.data_size,
            data_type: info.data_type,
            decoder: Decoder::for_type(
                info.data_type.to_be_bytes(),
                Endian::of_key(key, info.data_attributes, self.firmware_27),
            )?,
        })
    }
}

impl fan::FanPort for Smc {
    fn read(&self, key: &[u8; 4]) -> Option<f32> {
        self.read_f32(key)
    }

    fn write(&self, key: &[u8; 4], value: f32) -> Result<(), SmcWriteError> {
        self.write_f32(key, value)
    }

    fn pause(&self, duration: std::time::Duration) {
        std::thread::sleep(duration);
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        unsafe {
            IOServiceClose(self.conn);
        }
    }
}

// ── Reading structs ───────────────────────────────────────────────────────────

/// Power rail readings in watts. Zero for any rail absent on this SKU.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct PowerReading {
    /// `PSTR` — total system power draw from the supply rail.
    pub system: f32,
    /// `PPBR` — SoC package base rail.
    pub package: f32,
    /// `PHPC` — P-core (high-performance) cluster. Not GPU power.
    pub hpc_cluster: f32,
    /// `PDTR` — intermediate DC rail power (≈ VD0R × ID0R). Not DRAM-specific.
    pub dc_rail: f32,
    /// `PCPT` — CPU package total.
    pub cpu: f32,
    /// `PGTR` — GPU power rail. Zero if absent (e.g. some base-chip SKUs).
    pub gpu_rail: f32,
    /// `PANT` — Apple Neural Engine.
    pub ane: f32,
    /// `PSDC` — SoC power domain.
    pub soc: f32,
    /// `PBUS` — bus power.
    pub bus: f32,
}

/// Temperature readings in degrees Celsius. Zero for sensors absent on this hardware.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct ThermalReading {
    /// `Tp04` — E-cluster aggregate.
    pub cpu_efficiency: f32,
    /// `Tp0a` — P-cluster aggregate.
    pub cpu_performance: f32,
    /// `Tg0d` — GPU die D.
    pub gpu: f32,
    /// `TW0P` — wireless module.
    pub wireless: f32,
    /// `TA0P` — ambient air. Present on Pro/Max; may be zero on base chips.
    pub ambient: f32,
    /// `Ts0S` — SSD controller.
    pub ssd: f32,
    /// `Tb0P` — battery proximity. Zero on desktops.
    pub battery: f32,
    /// `TC0P` — CPU proximity.
    pub cpu_proximity: f32,
    /// `Tg0a` — GPU die A.
    pub gpu_a: f32,
    /// `TG0P` — GPU proximity.
    pub gpu_proximity: f32,
    /// `Tm0a` — memory controller.
    pub memory: f32,
}

/// State of one fan.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct FanState {
    /// Actual RPM.
    pub rpm: f32,
    /// Target RPM (set by thermal manager).
    pub target_rpm: f32,
    /// Minimum RPM (hardware limit).
    pub min_rpm: f32,
    /// Maximum RPM (hardware limit).
    pub max_rpm: f32,
}

impl FanState {
    /// Duty cycle as a fraction in `[0, 1]`, derived from actual vs max RPM.
    pub fn duty_cycle(&self) -> f32 {
        if self.max_rpm > 0.0 {
            (self.rpm / self.max_rpm).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// All fans on this machine. Supports up to two fans (Mac Studio, Mac Pro).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct FanReading {
    /// Number of fans reported by `FNum`. Zero on fanless hardware (MacBook Air).
    pub count: u8,
    /// Fan 0 and fan 1 state. Index corresponds to `F0*` / `F1*` SMC keys.
    /// `None` when the fan does not exist.
    pub fans: [Option<FanState>; 2],
}

/// Voltage readings. Zero for rails absent on this hardware.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct VoltageReading {
    /// `VP0R` — 12 V supply rail.
    pub rail_12v: f32,
    /// `VD0R` — intermediate DC rail (~20 V on Mac Studio). Not DRAM voltage.
    /// This is the supply side of the main SoC power delivery network.
    pub dc_rail: f32,
    /// `VC0C` — CPU core VDD.
    pub cpu_core: f32,
    /// `VG0C` — GPU core VDD.
    pub gpu_core: f32,
}

/// Current readings in amperes. Zero for absent sensors.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct CurrentReading {
    /// `ID0R` — current on the VD0R rail (pairs with [`VoltageReading::dc_rail`]).
    pub dc_rail: f32,
    /// `IC0C` — CPU core current.
    pub cpu_core: f32,
    /// `IG0C` — GPU core current.
    pub gpu_core: f32,
}

/// Battery readings. **All fields are `0.0` on desktop hardware.**
///
/// Check [`BatteryReading::is_present`] before using values.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct BatteryReading {
    /// `B0AV` — battery voltage in millivolts.
    pub voltage_mv: f32,
    /// `B0AC` with the sign flipped — current in milliamps. Negative = charging.
    pub current_ma: f32,
    /// `B0AP` — average power in milliwatts. Negative = discharging.
    pub power_mw: f32,
    /// `B0RM` — remaining charge in milliamp-hours.
    pub remaining_mah: f32,
    /// `B0FC` — full-charge capacity in milliamp-hours.
    pub full_charge_mah: f32,
}

impl BatteryReading {
    /// `true` if a battery is present (full-charge capacity > 0).
    pub fn is_present(&self) -> bool {
        self.full_charge_mah > 0.0
    }

    /// State of charge as a percentage in `[0, 100]`. Zero on desktops.
    pub fn state_of_charge(&self) -> f32 {
        if self.full_charge_mah > 0.0 {
            (self.remaining_mah / self.full_charge_mah * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    }

    /// `true` if the battery is currently charging (`current_ma < 0`).
    pub fn is_charging(&self) -> bool {
        self.current_ma < 0.0
    }

    /// Instantaneous battery draw in watts (positive = discharging, negative = charging).
    ///
    /// Derived from `B0AP` (mW) divided by 1000. Zero on desktops.
    pub fn power_watts(&self) -> f32 {
        -self.power_mw / 1000.0
    }

    /// Hours until the battery is empty at the current discharge rate.
    ///
    /// Returns `None` if the battery is charging, idle, or absent.
    pub fn time_to_empty_hours(&self) -> Option<f32> {
        if !self.is_present() || self.current_ma <= 0.0 {
            return None;
        }
        Some(self.remaining_mah / self.current_ma)
    }

    /// Hours until the battery is full at the current charge rate.
    ///
    /// Returns `None` if the battery is discharging, idle, or absent.
    pub fn time_to_full_hours(&self) -> Option<f32> {
        if !self.is_present() || self.current_ma >= 0.0 {
            return None;
        }
        let remaining_to_full = self.full_charge_mah - self.remaining_mah;
        if remaining_to_full <= 0.0 {
            return Some(0.0);
        }
        Some(remaining_to_full / (-self.current_ma))
    }
}

/// Complete system snapshot from a single [`Smc::snapshot`] call (41 kernel calls).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct SystemSnapshot {
    /// Power rail readings in watts.
    pub power: PowerReading,
    /// Temperature sensors in degrees Celsius.
    pub thermal: ThermalReading,
    /// Fan state and RPM.
    pub fans: FanReading,
    /// Voltage rails in volts.
    pub voltage: VoltageReading,
    /// Current sensors in amperes.
    pub current: CurrentReading,
    /// Battery state. All zeros on desktop hardware — check [`BatteryReading::is_present`].
    pub battery: BatteryReading,
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── BatteryReading ────────────────────────────────────────────────────────

    #[test]
    fn battery_not_present_when_zero_capacity() {
        let b = BatteryReading::default();
        assert!(!b.is_present());
        assert_eq!(b.state_of_charge(), 0.0);
        assert!(!b.is_charging());
    }

    #[test]
    fn battery_present_when_capacity_nonzero() {
        let b = BatteryReading {
            full_charge_mah: 5000.0,
            remaining_mah: 2500.0,
            ..Default::default()
        };
        assert!(b.is_present());
        assert!((b.state_of_charge() - 50.0).abs() < 0.01);
    }

    #[test]
    fn battery_charging_when_current_negative() {
        let b = BatteryReading {
            current_ma: -500.0,
            full_charge_mah: 5000.0,
            ..Default::default()
        };
        assert!(b.is_charging());
    }

    #[test]
    fn battery_power_watts_from_milliwatts() {
        let b = BatteryReading {
            power_mw: -5000.0, // -5000 mW = 5 W discharging
            full_charge_mah: 5000.0,
            ..Default::default()
        };
        assert!((b.power_watts() - 5.0).abs() < 1e-6);
    }

    #[test]
    fn battery_time_to_empty_only_when_discharging() {
        let discharging = BatteryReading {
            current_ma: 500.0,
            remaining_mah: 1000.0,
            full_charge_mah: 5000.0,
            ..Default::default()
        };
        assert!((discharging.time_to_empty_hours().unwrap() - 2.0).abs() < 1e-6);

        let charging = BatteryReading {
            current_ma: -500.0,
            remaining_mah: 1000.0,
            full_charge_mah: 5000.0,
            ..Default::default()
        };
        assert!(charging.time_to_empty_hours().is_none());

        let absent = BatteryReading::default();
        assert!(absent.time_to_empty_hours().is_none());
    }

    #[test]
    fn battery_time_to_full_only_when_charging() {
        let charging = BatteryReading {
            current_ma: -500.0,
            remaining_mah: 1000.0,
            full_charge_mah: 5000.0,
            ..Default::default()
        };
        assert!((charging.time_to_full_hours().unwrap() - 8.0).abs() < 1e-6);

        let discharging = BatteryReading {
            current_ma: 500.0,
            remaining_mah: 1000.0,
            full_charge_mah: 5000.0,
            ..Default::default()
        };
        assert!(discharging.time_to_full_hours().is_none());
    }

    #[test]
    fn battery_soc_clamped_to_100() {
        let b = BatteryReading {
            full_charge_mah: 100.0,
            remaining_mah: 200.0,
            ..Default::default()
        };
        assert_eq!(b.state_of_charge(), 100.0);
    }

    // ── FanState ─────────────────────────────────────────────────────────────

    #[test]
    fn fan_duty_cycle_proportional() {
        let f = FanState {
            rpm: 3000.0,
            max_rpm: 6000.0,
            ..Default::default()
        };
        assert!((f.duty_cycle() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn fan_duty_cycle_zero_when_max_zero() {
        let f = FanState::default(); // max_rpm = 0
        assert_eq!(f.duty_cycle(), 0.0);
    }

    // ── SmcError ─────────────────────────────────────────────────────────────

    #[test]
    fn smc_error_display() {
        assert_eq!(
            SmcError::ServiceNotFound.to_string(),
            "AppleSMC service not found"
        );
        assert!(
            SmcError::OpenFailed(-536870212)
                .to_string()
                .contains("-536870212")
        );
    }

    #[test]
    fn smc_error_is_copy() {
        let e = SmcError::ServiceNotFound;
        let _e2 = e; // Copy
        let _e3 = e; // still usable
    }

    // ── Decoder ──────────────────────────────────────────────────────────────

    /// Decode raw key bytes the way a live read would.
    fn decode(
        key: &[u8; 4],
        data_type: &[u8; 4],
        attributes: u8,
        firmware_27: bool,
        raw: &[u8],
    ) -> f32 {
        let mut bytes = [0u8; 32];
        bytes[..raw.len()].copy_from_slice(raw);
        let endian = Endian::of_key(four_cc(key), attributes, firmware_27);
        Decoder::for_type(*data_type, endian)
            .unwrap()
            .decode(&bytes)
    }

    /// Raw bytes and attributes captured from an M5 MacBook Pro, against what
    /// `ioreg -rn AppleSmartBattery` reported for the same quantity.
    #[test]
    fn integers_decode_in_the_right_byte_order() {
        // Cycle count: 307. Design capacity: 6249 mAh.
        assert_eq!(decode(b"B0CT", b"ui16", 0x84, false, &[0x33, 0x01]), 307.0);
        assert_eq!(decode(b"B0DC", b"ui16", 0x84, false, &[0x69, 0x18]), 6249.0);
        // Current, negative while discharging.
        assert_eq!(
            decode(b"B0AC", b"si16", 0x84, false, &[0x2A, 0xF3]),
            -3286.0
        );
        // Key count.
        assert_eq!(
            decode(b"#KEY", b"ui32", 0x80, false, &[0, 0, 0x0A, 0xDA]),
            2778.0
        );
        // Keys nobody has documented go by the attribute bit.
        assert_eq!(decode(b"AC-I", b"ui16", 0x80, false, &[0x00, 0xA1]), 161.0);
        assert_eq!(decode(b"F0CR", b"ui16", 0x84, false, &[0x96, 0x00]), 150.0);
    }

    /// Remaining capacity switched byte order with system firmware 27, and
    /// battery keys must not depend on the inferred attribute bit.
    #[test]
    fn battery_byte_order_depends_on_firmware_not_attributes() {
        for attributes in [0x80, 0x84, 0x90] {
            let b0rm = |fw, raw: [u8; 2]| decode(b"B0RM", b"ui16", attributes, fw, &raw);
            assert_eq!(b0rm(false, [0x14, 0xBA]), 5306.0);
            assert_eq!(b0rm(true, [0xBA, 0x14]), 5306.0);
            assert_eq!(
                decode(b"B0AV", b"ui16", attributes, false, &[0x10, 0x31]),
                12560.0
            );
        }
    }

    #[test]
    fn encode_round_trips_in_both_byte_orders() {
        for endian in [Endian::Little, Endian::Big] {
            for data_type in [b"ui16", b"si16", b"ui32", b"si32"] {
                let d = Decoder::for_type(*data_type, endian).unwrap();
                let mut bytes = [0u8; 32];
                d.encode(1234.0, &mut bytes);
                assert_eq!(d.decode(&bytes), 1234.0, "{d:?}");
            }
        }
    }

    #[test]
    fn unsupported_types_have_no_decoder() {
        assert!(Decoder::for_type(*b"ch8*", Endian::Big).is_none());
    }

    // ── max_present ──────────────────────────────────────────────────────────

    #[test]
    fn max_present_all_none_is_nan() {
        let v: Vec<Option<f32>> = vec![None, None, None];
        assert!(max_present(v).is_nan());
    }

    #[test]
    fn max_present_picks_max_of_some() {
        let v = vec![Some(10.0_f32), None, Some(42.5), Some(-4.5)];
        assert!((max_present(v) - 42.5).abs() < 1e-6);
    }

    #[test]
    fn max_present_single_some_passes_through() {
        let v = vec![None, Some(-4.5_f32), None];
        assert!((max_present(v) - (-4.5)).abs() < 1e-6);
    }
}
