//! Checks the sensor code against what macOS itself reports, on whatever Mac
//! this runs on. SMC keys, IOReport channels and frequency tables differ on
//! every chip, so this is the first thing to run on a new one:
//!
//! ```text
//! cargo test --test hardware -- --nocapture
//! ```
//!
//! Read-only. Skipped in virtual machines, which have none of this hardware.

#![cfg(target_os = "macos")]

use std::process::Command;

use power_monitor::{Sampler, Smc, SocInfo};

fn stdout(command: &str, args: &[&str]) -> String {
    let out = Command::new(command).args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The chip under test, or `None` in a virtual machine.
fn chip() -> Option<String> {
    if stdout("/usr/sbin/sysctl", &["-n", "kern.hv_vmm_present"]).trim() == "1" {
        eprintln!("virtual machine: skipped");
        return None;
    }
    Some(SocInfo::from_system().chip_name)
}

#[test]
fn battery_agrees_with_macos() {
    let Some(chip) = chip() else { return };
    let report = stdout("/usr/sbin/ioreg", &["-rn", "AppleSmartBattery"]);
    let macos = |name: &str| -> Option<f32> {
        let line = report
            .lines()
            .find_map(|l| l.trim().strip_prefix(&format!("\"{name}\" = ")))?;
        // Negative numbers are printed as their unsigned 64-bit equivalent.
        Some(line.parse::<u64>().ok()? as i64 as f32)
    };
    let (Some(voltage), Some(full), Some(remaining), Some(current)) = (
        macos("Voltage"),
        macos("AppleRawMaxCapacity"),
        macos("AppleRawCurrentCapacity"),
        macos("InstantAmperage"),
    ) else {
        eprintln!("{chip}: no battery");
        return;
    };

    let ours = Smc::open().unwrap().read_battery();
    eprintln!("{chip}: {ours:?}\nmacOS: {voltage} mV, {current} mA, {remaining} of {full} mAh");
    assert!((ours.voltage_mv - voltage).abs() < 0.05 * voltage);
    assert!((ours.full_charge_mah - full).abs() < 0.05 * full);
    assert!((ours.remaining_mah - remaining).abs() < 0.05 * full);
    // The two are read at different moments, so only compare a clear direction.
    if current.abs() > 500.0 {
        assert_eq!(ours.is_charging(), current > 0.0);
    }
}

#[test]
fn every_metric_has_a_source() {
    let Some(chip) = chip() else { return };
    let mut sampler = Sampler::new().unwrap();
    let m = sampler.get_metrics(300);
    eprintln!("{chip}: {m:#?}");

    assert!(
        sampler
            .soc
            .pcpu_level()
            .is_some_and(|l| !l.freqs_mhz.is_empty())
    );
    assert!(
        sampler
            .soc
            .ecpu_level()
            .is_some_and(|l| !l.freqs_mhz.is_empty())
    );
    assert!(!sampler.soc.gpu_freqs_mhz.is_empty());
    assert!(m.sys_power > 0.0);
    assert!(m.cpu_power > 0.0);
    // Something ran on some core just now: this test.
    let busiest = if m.pcpu.utilization > m.ecpu.utilization {
        m.pcpu
    } else {
        m.ecpu
    };
    assert!(busiest.utilization > 0.0 && busiest.freq_mhz > 0);

    // NaN means no sensor was found; a sensor that is powered down reads
    // negative instead.
    let (cpu, gpu) = Smc::open().unwrap().read_cpu_gpu_temps();
    assert!((10.0..=120.0).contains(&cpu), "CPU at {cpu} C");
    assert!(!gpu.is_nan(), "no GPU temperature sensor");
}

/// Only looks for the keys that fan control needs; doesn't move the fans.
#[test]
fn fan_control_keys_exist() {
    let Some(chip) = chip() else { return };
    let smc = Smc::open().unwrap();
    for fan in 0..smc.fan_count() {
        let key = |suffix: &[u8; 2]| [b'F', b'0' + fan, suffix[0], suffix[1]];
        let mode = smc.read_f32(&key(b"md")).or(smc.read_f32(&key(b"Md")));
        eprintln!(
            "{chip}: fan {fan} mode {mode:?}, max {}",
            smc.fan_max_rpm(fan)
        );
        assert!(mode.is_some(), "no mode key for fan {fan}");
        assert!(smc.fan_max_rpm(fan) > 0.0);
    }
}
