//! Fan control sequences, kept apart from the SMC connection so they can be
//! tested against a simulated controller. Getting these wrong on real hardware
//! means a fan stuck at the wrong speed.
//!
//! Chips differ in two ways. M5 names the mode key `F0md` and lets root write it
//! directly. M1–M4 name it `F0Md` and refuse the write until `Ftst` is set,
//! which makes macOS's own thermal manager let go of the fans. The M1–M4 side
//! follows the open-source Stats app (`SMC/smc.swift` in exelban/stats),
//! including its delays and retry counts.

use std::time::Duration;

use crate::SmcWriteError;

/// `kIOReturnNotPrivileged`: retrying as the same user can't help.
const NOT_PRIVILEGED: SmcWriteError = SmcWriteError::IoError(0xE000_02C1_u32 as i32);

/// Value of the mode key while a fan is under manual control. Anything else is
/// some form of automatic (0, or 3 when the thermal manager is in charge).
const FORCED: f32 = 1.0;

/// Setting this to 1 makes macOS release the fans. Absent on M5.
const UNLOCK: &[u8; 4] = b"Ftst";

/// The SMC operations fan control needs.
pub(crate) trait FanPort {
    fn read(&self, key: &[u8; 4]) -> Option<f32>;
    fn write(&self, key: &[u8; 4], value: f32) -> Result<(), SmcWriteError>;
    fn pause(&self, duration: Duration);
}

/// Force the first `fans` fans to their maximum. If anything fails, all of them
/// are handed back to automatic control before returning the error.
pub(crate) fn force_max(port: &impl FanPort, fans: u8) -> Result<(), SmcWriteError> {
    let result = (0..fans).try_for_each(|fan| force_fan_max(port, fan));
    if result.is_err() {
        let _ = restore_auto(port, fans);
    }
    result
}

/// Hand the first `fans` fans back to automatic control. Every step is tried
/// even if an earlier one fails; the first error is returned.
pub(crate) fn restore_auto(port: &impl FanPort, fans: u8) -> Result<(), SmcWriteError> {
    let mut result = Ok(());
    for fan in 0..fans {
        result = result.and(match mode_key(port, fan) {
            Some(mode) if port.read(&mode) == Some(FORCED) => {
                write_retrying(port, &mode, 0.0, 10, Duration::from_millis(50))
            }
            Some(_) => Ok(()),
            None => Err(SmcWriteError::KeyNotFound),
        });
    }
    if port.read(UNLOCK).is_some_and(|v| v != 0.0) {
        result = result.and(write_retrying(
            port,
            UNLOCK,
            0.0,
            10,
            Duration::from_millis(50),
        ));
    }
    result
}

fn force_fan_max(port: &impl FanPort, fan: u8) -> Result<(), SmcWriteError> {
    // Read the maximum before touching anything. If it's missing, forcing the
    // fan and then writing 0 would pin it *off* under load.
    let max = port
        .read(&fan_key(fan, b"Mx"))
        .filter(|rpm| rpm.is_finite() && *rpm > 0.0)
        .ok_or(SmcWriteError::InvalidValue)?;
    let mode = mode_key(port, fan).ok_or(SmcWriteError::KeyNotFound)?;
    take_control(port, &mode)?;
    let target = fan_key(fan, b"Tg");
    write_retrying(port, &target, max, 10, Duration::from_millis(50))
}

/// Switch one fan to manual control, unlocking first on chips that need it.
fn take_control(port: &impl FanPort, mode: &[u8; 4]) -> Result<(), SmcWriteError> {
    let direct = port.write(mode, FORCED);
    if matches!(direct, Ok(()) | Err(NOT_PRIVILEGED)) {
        return direct;
    }
    let Some(unlocked) = port.read(UNLOCK) else {
        return direct;
    };
    if unlocked != 1.0 {
        write_retrying(port, UNLOCK, 1.0, 100, Duration::from_millis(50))?;
        // The thermal manager takes a few seconds to notice.
        port.pause(Duration::from_secs(3));
    }
    write_retrying(port, mode, FORCED, 300, Duration::from_millis(100))
}

/// SMC writes are refused transiently while the thermal manager is mid-update.
fn write_retrying(
    port: &impl FanPort,
    key: &[u8; 4],
    value: f32,
    attempts: u32,
    delay: Duration,
) -> Result<(), SmcWriteError> {
    let mut result = port.write(key, value);
    for _ in 1..attempts {
        if matches!(result, Ok(()) | Err(NOT_PRIVILEGED)) {
            break;
        }
        port.pause(delay);
        result = port.write(key, value);
    }
    result
}

fn fan_key(fan: u8, suffix: &[u8; 2]) -> [u8; 4] {
    [b'F', b'0' + fan, suffix[0], suffix[1]]
}

/// The mode key as this chip spells it, or `None` if there isn't one.
fn mode_key(port: &impl FanPort, fan: u8) -> Option<[u8; 4]> {
    [fan_key(fan, b"md"), fan_key(fan, b"Md")]
        .into_iter()
        .find(|key| port.read(key).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    const REFUSED: SmcWriteError = SmcWriteError::IoError(0x82);

    /// A simulated fan controller.
    struct Fake {
        keys: RefCell<BTreeMap<[u8; 4], f32>>,
        /// Mode writes are refused until `Ftst` is 1 and this much time passed.
        unlock_delay: Option<Duration>,
        unlocked_for: Cell<Duration>,
        /// A key whose writes always fail, with the error to give.
        broken: Option<([u8; 4], SmcWriteError)>,
        writes: Cell<u32>,
    }

    impl Fake {
        fn new(keys: &[(&[u8; 4], f32)], unlock_delay: Option<Duration>) -> Self {
            Fake {
                keys: RefCell::new(keys.iter().map(|&(k, v)| (*k, v)).collect()),
                unlock_delay,
                unlocked_for: Cell::default(),
                broken: None,
                writes: Cell::default(),
            }
        }

        fn m5() -> Self {
            Self::new(
                &[(b"F0md", 0.0), (b"F0Mx", 6550.0), (b"F0Tg", 2317.0)],
                None,
            )
        }

        /// Two fans, uppercase mode keys, and a thermal manager that lets go
        /// four seconds after being asked.
        fn m1_to_m4() -> Self {
            Self::new(
                &[
                    (b"F0Md", 3.0),
                    (b"F0Mx", 5777.0),
                    (b"F0Tg", 0.0),
                    (b"F1Md", 3.0),
                    (b"F1Mx", 6241.0),
                    (b"F1Tg", 0.0),
                    (b"Ftst", 0.0),
                ],
                Some(Duration::from_secs(4)),
            )
        }

        fn get(&self, key: &[u8; 4]) -> f32 {
            self.keys.borrow()[key]
        }
    }

    impl FanPort for Fake {
        fn read(&self, key: &[u8; 4]) -> Option<f32> {
            self.keys.borrow().get(key).copied()
        }

        fn write(&self, key: &[u8; 4], value: f32) -> Result<(), SmcWriteError> {
            self.writes.set(self.writes.get() + 1);
            if let Some((broken, error)) = self.broken
                && broken == *key
            {
                return Err(error);
            }
            if !self.keys.borrow().contains_key(key) {
                return Err(SmcWriteError::KeyNotFound);
            }
            if let Some(delay) = self.unlock_delay
                && key.ends_with(b"Md")
                && self.unlocked_for.get() < delay
            {
                return Err(REFUSED);
            }
            self.keys.borrow_mut().insert(*key, value);
            Ok(())
        }

        fn pause(&self, duration: Duration) {
            if self.read(UNLOCK) == Some(1.0) {
                self.unlocked_for.set(self.unlocked_for.get() + duration);
            }
        }
    }

    #[test]
    fn m5_is_forced_directly_and_restored() {
        let smc = Fake::m5();
        assert_eq!(force_max(&smc, 1), Ok(()));
        assert_eq!((smc.get(b"F0md"), smc.get(b"F0Tg")), (1.0, 6550.0));
        assert_eq!(restore_auto(&smc, 1), Ok(()));
        assert_eq!(smc.get(b"F0md"), 0.0);
    }

    #[test]
    fn older_chips_are_unlocked_first_and_locked_again() {
        let smc = Fake::m1_to_m4();
        assert_eq!(force_max(&smc, 2), Ok(()));
        assert_eq!((smc.get(b"F0Md"), smc.get(b"F0Tg")), (1.0, 5777.0));
        assert_eq!((smc.get(b"F1Md"), smc.get(b"F1Tg")), (1.0, 6241.0));
        assert_eq!(smc.get(b"Ftst"), 1.0);

        assert_eq!(restore_auto(&smc, 2), Ok(()));
        assert_eq!((smc.get(b"F0Md"), smc.get(b"F1Md")), (0.0, 0.0));
        assert_eq!(smc.get(b"Ftst"), 0.0, "macOS must get the fans back");
    }

    #[test]
    fn a_failure_on_one_fan_releases_all_of_them() {
        let mut smc = Fake::m1_to_m4();
        smc.broken = Some((*b"F1Tg", REFUSED));
        assert_eq!(force_max(&smc, 2), Err(REFUSED));
        assert_eq!((smc.get(b"F0Md"), smc.get(b"F1Md")), (0.0, 0.0));
        assert_eq!(smc.get(b"Ftst"), 0.0);
    }

    #[test]
    fn restore_continues_past_a_fan_that_fails() {
        let mut smc = Fake::m1_to_m4();
        assert_eq!(force_max(&smc, 2), Ok(()));
        smc.broken = Some((*b"F0Md", REFUSED));
        assert_eq!(restore_auto(&smc, 2), Err(REFUSED));
        assert_eq!(smc.get(b"F1Md"), 0.0, "the second fan is still released");
        assert_eq!(smc.get(b"Ftst"), 0.0, "and so is the unlock");
    }

    #[test]
    fn without_root_it_fails_at_once_and_changes_nothing() {
        let mut smc = Fake::m1_to_m4();
        smc.broken = Some((*b"F0Md", NOT_PRIVILEGED));
        assert_eq!(force_max(&smc, 2), Err(NOT_PRIVILEGED));
        assert_eq!(smc.writes.get(), 1, "no retries, no unlock");
        assert_eq!(smc.get(b"Ftst"), 0.0);
    }

    #[test]
    fn a_missing_maximum_never_touches_the_fan() {
        for max in [0.0, f32::NAN] {
            let smc = Fake::m5();
            smc.keys.borrow_mut().insert(*b"F0Mx", max);
            assert_eq!(force_max(&smc, 1), Err(SmcWriteError::InvalidValue));
            assert_eq!(smc.writes.get(), 0);
        }
    }

    #[test]
    fn restoring_fans_that_are_already_automatic_writes_nothing() {
        for (smc, fans) in [(Fake::m5(), 1), (Fake::m1_to_m4(), 2)] {
            assert_eq!(restore_auto(&smc, fans), Ok(()));
            assert_eq!(smc.writes.get(), 0);
        }
    }
}
