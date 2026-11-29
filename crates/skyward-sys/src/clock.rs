use anyhow::{anyhow, bail, Result};

/// The vendor persist partition, where Android's time daemon keeps how far
/// the real time runs ahead of the phone's real-time clock.
pub const PERSIST: &str = "/dev/block/by-name/persist";

/// Where the recovery mounts persist while it reads, read-only, when it is
/// not mounted already.
pub const MOUNT: &str = "/skyward/persist";

/// The time daemon's offset for the time of day, relative to persist's root:
/// milliseconds as a little-endian u64.
pub const OFFSET: &str = "time/ats_2";

/// The real-time clock's count of seconds. On Qualcomm phones it runs from
/// whenever the PMIC last lost power, and Android never sets it; on MediaTek
/// phones Android writes the real Unix epoch directly to the PMIC RTC.
pub const RTC: &str = "/sys/class/rtc/rtc0/since_epoch";

/// Minimum Unix timestamp (2020-01-01T00:00:00Z) treated as a direct epoch
/// reading when `persist/time/ats_2` is absent.
const MIN_DIRECT_EPOCH_S: u64 = 1_577_836_800;

/// The offset an ats_ file holds, in milliseconds. A daemon that never had
/// the time stores none, and nothing can be told from the RTC alone.
pub fn offset(bytes: &[u8]) -> Result<u64> {
    let raw: [u8; 8] = bytes.try_into().map_err(|_| anyhow!("an offset is 8 bytes, this one is {}", bytes.len()))?;
    match u64::from_le_bytes(raw) {
        0 => bail!("the time daemon has stored no offset yet"),
        ms => Ok(ms),
    }
}

/// The real time, in Unix milliseconds, from the RTC's count of seconds and
/// the time daemon's offset.
pub fn wall(rtc_s: u64, offset_ms: u64) -> u64 {
    rtc_s * 1000 + offset_ms
}

/// Resolve the real time in Unix milliseconds from `rtc_s` and an optional
/// `ats_2` payload (`None` when the phone stores no `ats_2` file).
pub fn resolve_wall(rtc_s: u64, ats_bytes: Option<&[u8]>) -> Result<u64> {
    match ats_bytes {
        Some(bytes) => Ok(wall(rtc_s, offset(bytes)?)),
        None if rtc_s >= MIN_DIRECT_EPOCH_S => Ok(rtc_s * 1000),
        None => bail!("no persist time offset and RTC ({rtc_s} s) holds no Unix epoch"),
    }
}

/// Set the system clock to the real time and return it, in Unix
/// milliseconds: the RTC's count plus the offset Android left on persist, or
/// the RTC's direct Unix epoch on platforms without `ats_2`.
#[cfg(target_os = "android")]
pub fn set_from_rtc() -> Result<u64> {
    use anyhow::Context;
    use std::fs;
    use std::io::ErrorKind;
    use std::path::Path;

    let rtc = fs::read_to_string(RTC).with_context(|| format!("read {RTC}"))?;
    let rtc_s: u64 = rtc.trim().parse().with_context(|| format!("{RTC} holds {rtc:?}"))?;

    let read_ats = |root: &Path| -> Result<Option<Vec<u8>>> {
        let p = root.join(OFFSET);
        match fs::read(&p) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
        }
    };

    // An earlier run of the recovery service may have left persist mounted
    // where the phone's own programs use it, writable, and then it cannot
    // be mounted read-only besides.
    let ats = if Path::new(PERSIST).exists() {
        match skyward_block::mount::points_of(skyward_block::devnum(PERSIST)?)?.first() {
            Some(at) => read_ats(at)?,
            None => {
                let mount = Path::new(MOUNT);
                fs::create_dir_all(mount).with_context(|| format!("make {}", mount.display()))?;
                skyward_block::mount::mount_ro(Path::new(PERSIST), mount)?;
                let read = read_ats(mount);
                skyward_block::mount::umount(mount)?;
                read?
            }
        }
    } else {
        None
    };

    let now = resolve_wall(rtc_s, ats.as_deref())?;
    let ts = libc::timespec { tv_sec: (now / 1000) as libc::time_t, tv_nsec: ((now % 1000) * 1_000_000) as libc::c_long };
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(std::io::Error::last_os_error()).context("set the system clock");
    }
    Ok(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offset_and_the_rtc_make_the_time() {
        // A 13 Ultra on 2026-10-19: its RTC had counted 411912 seconds and
        // ats_2 held 1791968239417 ms; the computer's clock said
        // 1792380150 at that moment.
        let held = 1_791_968_239_417u64.to_le_bytes();
        let now = resolve_wall(411_912, Some(&held)).unwrap();
        assert!(now / 1000 >= 1_792_380_150 && now / 1000 <= 1_792_380_152, "{now}");
    }

    #[test]
    fn direct_epoch_rtc_is_accepted_when_ats_offset_is_absent() {
        assert_eq!(resolve_wall(1_795_443_155, None).unwrap(), 1_795_443_155_000);
        assert!(resolve_wall(411_912, None).is_err(), "uptime-style small RTC without ats_2 is refused");
    }

    #[test]
    fn an_offset_never_stored_or_cut_short_is_refused() {
        assert!(offset(&[0; 8]).is_err());
        assert!(offset(&[1, 2, 3]).is_err());
    }
}
