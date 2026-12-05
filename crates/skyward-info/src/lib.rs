use anyhow::{anyhow, bail, Context, Result};
use skyward_config::DeviceConfig;
use skyward_sys::{prop, ToldOnce};
use skyward_vab::{Slot, SnapshotState};
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Mutex;

/// Version of this build, shown on the About page.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const CPU: &str = "/sys/devices/system/cpu";
const POWER_SUPPLY: &str = "/sys/class/power_supply";
const SYS_BLOCK: &str = "/sys/class/block";

/// What the recovery shows about the device. A source that may legitimately
/// be absent (no battery driver loaded, build properties missing from the
/// recovery ramdisk) is an `Option`; a source that exists but cannot be read
/// or parsed is an error. The installed system's partitions are the one
/// source the recovery has to do without: where their build properties
/// cannot be read, the details are as where nothing is mounted, and the
/// log says why.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub model: String,
    pub codename: String,
    pub soc: Option<skyward_config::Names>,
    pub cpu: Cpu,
    /// `MemTotal` in KiB.
    pub ram_kib: u64,
    /// Panel resolution as width × height in pixels.
    pub panel: Option<(u32, u32)>,
    /// Marketed screen diagonal in inches.
    pub screen: Option<f32>,
    pub os_version: Option<String>,
    pub android: Option<String>,
    /// The locale the installed system is built to start in, such as
    /// `zh-CN`.
    pub locale: Option<String>,
    /// The time zone the installed system is built to start in, by its
    /// name in the tz database, such as `Asia/Shanghai`.
    pub time_zone: Option<String>,
    pub security_patch: Option<PatchLevel>,
    pub kernel: String,
    pub storage: Storage,
    pub battery: Option<Battery>,
    pub slot: Option<Slot>,
    pub snapshot: SnapshotState,
    pub boot: Boot,
}

/// `ro.build.version.security_patch`, a calendar date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchLevel {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl FromStr for PatchLevel {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.split('-').collect();
        let [y, m, d] = parts.as_slice() else { bail!("security patch {s:?} is not YYYY-MM-DD") };
        let level = PatchLevel { year: parse(y, "patch year")?, month: parse(m, "patch month")?, day: parse(d, "patch day")? };
        if !(1..=12).contains(&level.month) || !(1..=31).contains(&level.day) {
            bail!("security patch {s:?} is not a date");
        }
        Ok(level)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cpu {
    pub cores: u32,
    /// Highest `cpuinfo_max_freq` across cores in kHz; absent until the
    /// cpufreq driver is loaded.
    pub max_khz: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Storage {
    /// Size of the userdata partition in bytes.
    pub total: u64,
    /// Free bytes on /data, counted like `File.getFreeSpace()`, while /data
    /// is mounted.
    pub free: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    Charging,
    Discharging,
    NotCharging,
    Full,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Battery {
    pub level: u8,
    pub charge: Charge,
    /// Tenths of a degree Celsius.
    pub temp: Option<i32>,
    /// Kernel `POWER_SUPPLY_HEALTH` text such as `Good`.
    pub health: Option<String>,
    pub cycles: Option<u32>,
    /// Design capacity in µAh.
    pub design: Option<u64>,
    /// Present full-charge capacity in µAh.
    pub full: Option<u64>,
    /// Voltage in µV.
    pub voltage: Option<u64>,
    /// A charger charging it quickly, as Xiaomi's Qualcomm phones tell
    /// beside their power supplies.
    pub quick: bool,
    /// A charger or a computer powers the phone, by cable or wirelessly: a
    /// power supply besides the battery is online.
    pub plugged: bool,
}

impl Battery {
    /// Whether it charges, or is full and topped up.
    pub fn charging(&self) -> bool {
        matches!(self.charge, Charge::Charging | Charge::Full)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    /// From `androidboot.vbmeta.device_state`.
    pub unlocked: Option<bool>,
    /// `androidboot.verifiedbootstate`: green, yellow, orange or red.
    pub verified: Option<String>,
}

pub fn collect(cfg: &DeviceConfig) -> Result<DeviceInfo> {
    collect_with(cfg, battery_now()?)
}

/// The phone's details with `battery` for the battery, read apart: by one
/// who reads it oftener than the rest, or who goes on without it where it
/// cannot be read, as the pages do when they come up.
pub fn collect_with(cfg: &DeviceConfig, battery: Option<Battery>) -> Result<DeviceInfo> {
    let d = &cfg.display;
    let unlocked = match skyward_block::boot_param("androidboot.vbmeta.device_state")?.as_deref() {
        None => None,
        Some("locked") => Some(false),
        Some("unlocked") => Some(true),
        Some(other) => bail!("androidboot.vbmeta.device_state {other:?}"),
    };
    let system = SystemProps::current()?;
    let market = cfg.device.market_name_prop.as_deref().and_then(|p| system.get(p)).filter(|v| !v.is_empty());
    Ok(DeviceInfo {
        // The system names the exact edition; the configured model covers a
        // system whose partitions are not mounted.
        model: system.get("ro.product.marketname").filter(|v| !v.is_empty()).or(market).unwrap_or_else(|| cfg.device.model.clone()),
        codename: cfg.device.codename.clone(),
        soc: cfg.device.soc.clone(),
        cpu: cpu(Path::new(CPU))?,
        ram_kib: mem_total(&read("/proc/meminfo")?)?,
        panel: (d.width > 0 && d.height > 0).then_some((d.width, d.height)),
        screen: d.diagonal,
        os_version: system.get(&cfg.device.os_version_prop),
        android: system.get("ro.build.version.release"),
        locale: system.get("ro.product.locale"),
        time_zone: system.get(TIME_ZONE).filter(|zone| !zone.is_empty()),
        security_patch: system.get("ro.build.version.security_patch").map(|s| s.parse()).transpose()?,
        kernel: kernel_release()?,
        storage: storage()?,
        battery,
        slot: skyward_vab::current_slot()?,
        snapshot: skyward_vab::snapshot_state()?,
        boot: Boot { unlocked, verified: skyward_block::boot_param("androidboot.verifiedbootstate")? },
    })
}

/// The property Android keeps its time zone under, by the zone's name in
/// the tz database: the one a build starts in among its build properties,
/// and the one set since among the properties init keeps.
const TIME_ZONE: &str = "persist.sys.timezone";

/// Where init keeps the properties that last from one start to the next,
/// from the top of the data partition.
const KEPT_PROPS: &str = "property/persistent_properties";

/// init's `PersistentProperties` from persistent_properties.proto.
#[derive(Clone, PartialEq, prost::Message)]
struct KeptProps {
    #[prost(message, repeated, tag = "1")]
    properties: Vec<KeptProp>,
}

/// Its `PersistentPropertyRecord`.
#[derive(Clone, PartialEq, prost::Message)]
struct KeptProp {
    #[prost(string, optional, tag = "1")]
    name: Option<String>,
    #[prost(string, optional, tag = "2")]
    value: Option<String>,
}

/// The time zone the installed system is set to, by its name in the tz
/// database, as init keeps it in the data partition mounted at `data`. A
/// data partition made afresh keeps none until the system has started from
/// it.
pub fn kept_time_zone(data: &Path) -> Result<Option<String>> {
    use prost::Message;
    let path = data.join(KEPT_PROPS);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let kept = KeptProps::decode(bytes.as_slice()).with_context(|| format!("read {} as init's kept properties", path.display()))?;
    let zone = kept.properties.into_iter().find(|p| p.name.as_deref() == Some(TIME_ZONE)).and_then(|p| p.value);
    Ok(zone.filter(|zone| !zone.is_empty()))
}

/// Build properties of the system the About page describes.
enum SystemProps {
    /// Android is running and keeps them in its property area.
    Running,
    /// Recovery is running; they come from the build.prop files of the
    /// installed system's mounted partitions, none when nothing is mounted.
    Installed(HashMap<String, String>),
}

/// Why the installed system's properties could last not be read, as the
/// log was told: the details are collected again and again.
static PROPS_UNREAD: Mutex<ToldOnce> = Mutex::new(ToldOnce::new());

impl SystemProps {
    /// A recovery has to come up whatever state the installed system's
    /// partitions are in, so properties that cannot be read are none, as
    /// where nothing is mounted, and the log is told why.
    fn current() -> Result<SystemProps> {
        if !skyward_config::ramdisk::in_recovery() {
            return Ok(SystemProps::Running);
        }
        let read = match skyward_vab::current_slot()? {
            Some(slot) => installed_props(slot),
            None => Ok(HashMap::new()),
        };
        let why = read.as_ref().err().map(|e| format!("{e:#}"));
        if PROPS_UNREAD.lock().expect("nothing panics while it is held").untold(why.as_deref()) {
            skyward_sys::kmsg(&format!("the installed system's properties could not be read, and the phone's details go without them: {}", why.unwrap_or_default()))?;
        }
        Ok(SystemProps::Installed(read.unwrap_or_default()))
    }

    fn get(&self, name: &str) -> Option<String> {
        match self {
            SystemProps::Running => prop(name),
            SystemProps::Installed(props) => props.get(name).cloned(),
        }
    }
}

/// The order init reads build.prop files in at boot; later files override
/// earlier ones.
const PROP_ORDER: [&str; 8] = ["system", "system_ext", "system_dlkm", "vendor", "vendor_dlkm", "odm_dlkm", "odm", "product"];

/// What init names the properties the bootloader passes.
const BOOT_PROPS: &str = "ro.boot.";

/// The installed system's build properties from its mounted partitions, in
/// init's order. Partitions init does not list, such as Xiaomi's mi_ext,
/// come after the ones it does. Init has the properties the bootloader
/// passes before it reads any of these, and a file may import another named
/// after them, as Xiaomi's odm imports what each hardware version sets; so
/// they come first here too, the same in a recovery as in the system.
pub fn installed_props(slot: Slot) -> Result<HashMap<String, String>> {
    let base = |m: &skyward_vab::Mounted| -> String {
        m.partition.strip_suffix(slot.suffix()).expect("mounted partitions carry the slot suffix").to_string()
    };
    let mut parts = skyward_vab::mounted_partitions(slot)?;
    parts.sort_by_key(|m| PROP_ORDER.iter().position(|b| *b == base(m)).unwrap_or(PROP_ORDER.len()));
    let mut props: HashMap<String, String> = skyward_sys::props(BOOT_PROPS).into_iter().collect();
    for m in &parts {
        let files: &[&str] = match base(m).as_str() {
            "system" => &["system/build.prop"],
            "vendor" => &["default.prop", "build.prop"],
            _ => &["build.prop", "etc/build.prop"],
        };
        for f in files {
            let path = m.mount_point.join(f);
            match fs::metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
                Ok(_) => {}
            }
            rsproperties::load_properties_from_file(&path, None, "u:r:init:s0", &mut props)
                .with_context(|| format!("read {}", path.display()))?;
        }
    }
    Ok(props)
}

fn read(path: impl AsRef<Path>) -> Result<String> {
    let p = path.as_ref();
    Ok(fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?.trim().to_string())
}

/// `None` when the file does not exist; any other failure is an error.
fn read_opt(path: impl AsRef<Path>) -> Result<Option<String>> {
    let p = path.as_ref();
    match fs::read_to_string(p) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn parse<T: FromStr>(s: &str, what: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    s.parse().map_err(|e| anyhow!("{what}: {s:?}: {e}"))
}

fn parse_opt<T: FromStr>(path: impl AsRef<Path>, what: &str) -> Result<Option<T>>
where
    T::Err: std::fmt::Display,
{
    read_opt(path)?.map(|s| parse(&s, what)).transpose()
}

fn cpu(root: &Path) -> Result<Cpu> {
    let ids = cpulist(&read(root.join("possible"))?)?;
    let mut max_khz: Option<u32> = None;
    for id in &ids {
        let path = root.join(format!("cpu{id}/cpufreq/cpuinfo_max_freq"));
        if let Some(khz) = parse_opt::<u32>(&path, "cpuinfo_max_freq")? {
            max_khz = Some(max_khz.map_or(khz, |m| m.max(khz)));
        }
    }
    Ok(Cpu { cores: ids.len() as u32, max_khz })
}

/// Kernel cpulist syntax: comma-separated ids and inclusive ranges (`0-3,6`).
fn cpulist(s: &str) -> Result<Vec<u32>> {
    let mut ids = Vec::new();
    for part in s.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (u32, u32) = (parse(a, "cpulist")?, parse(b, "cpulist")?);
                if a > b {
                    bail!("cpulist range {part:?} runs backwards");
                }
                ids.extend(a..=b);
            }
            None => ids.push(parse(part, "cpulist")?),
        }
    }
    Ok(ids)
}

fn mem_total(meminfo: &str) -> Result<u64> {
    let line = meminfo
        .lines()
        .find(|l| l.starts_with("MemTotal:"))
        .ok_or_else(|| anyhow!("MemTotal missing from /proc/meminfo"))?;
    let kib = line["MemTotal:".len()..]
        .trim()
        .strip_suffix("kB")
        .ok_or_else(|| anyhow!("MemTotal is not in kB: {line:?}"))?;
    parse(kib.trim(), "MemTotal")
}

fn kernel_release() -> Result<String> {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return Err(std::io::Error::last_os_error()).context("uname");
    }
    let release = unsafe { CStr::from_ptr(u.release.as_ptr()) };
    Ok(release.to_str().context("kernel release is not UTF-8")?.to_string())
}

fn storage() -> Result<Storage> {
    let link = Path::new(skyward_block::BY_NAME).join("userdata");
    let dev = fs::canonicalize(&link).with_context(|| format!("resolve {}", link.display()))?;
    let name = dev.file_name().ok_or_else(|| anyhow!("{} has no device name", dev.display()))?;
    let sectors: u64 = parse(&read(Path::new(SYS_BLOCK).join(name).join("size"))?, "block size")?;
    let data = Path::new("/data");
    let free = if is_mountpoint(data)? { Some(skyward_block::mount::space(data).context("read the room in /data")?.free) } else { None };
    Ok(Storage { total: sectors * 512, free })
}

/// A directory is a mountpoint when it lives on a different filesystem from
/// its parent.
fn is_mountpoint(path: &Path) -> Result<bool> {
    let parent = path.parent().ok_or_else(|| anyhow!("{} has no parent", path.display()))?;
    let here = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let up = fs::metadata(parent).with_context(|| format!("stat {}", parent.display()))?;
    Ok(here.dev() != up.dev())
}

/// The battery as it is now.
pub fn battery_now() -> Result<Option<Battery>> {
    battery(Path::new(POWER_SUPPLY))
}

/// The first power supply whose type is `Battery`; `None` while no fuel-gauge
/// driver is loaded.
fn battery(root: &Path) -> Result<Option<Battery>> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", root.display())),
    };
    let mut dirs: Vec<_> = entries.map(|e| e.map(|e| e.path())).collect::<Result<_, _>>()?;
    dirs.sort();
    let mut first = None;
    let mut plugged = false;
    for dir in dirs {
        match read_opt(dir.join("type"))?.as_deref() {
            Some("Battery") => {
                if first.is_none() && parse_opt::<u8>(dir.join("capacity"), "capacity").ok().flatten().is_some() {
                    first = Some(dir);
                }
            }
            Some("Unknown") => {
                // Fuel gauges such as MediaTek's `mtk-gauge` report type
                // `Unknown` with `online = 1` permanently; only external port
                // supplies (`usb`, `ac`, `mains`, `main`, `pc_port`, `wireless`)
                // count toward `plugged`.
                if dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    matches!(n, "usb" | "ac" | "mains" | "main" | "pc_port" | "wireless")
                }) {
                    plugged |= online(&dir)?;
                }
            }
            Some(_) => plugged |= online(&dir)?,
            None => {}
        }
    }
    let Some(dir) = first else { return Ok(None) };
    let charge = match read(dir.join("status"))?.as_str() {
        "Charging" => Charge::Charging,
        "Discharging" => Charge::Discharging,
        "Not charging" => Charge::NotCharging,
        "Full" => Charge::Full,
        "Unknown" => Charge::Unknown,
        other => bail!("{}: status {other:?}", dir.display()),
    };
    plugged |= matches!(charge, Charge::Charging);
    let voltage = parse_opt::<u64>(dir.join("voltage_now"), "voltage_now")?.map(|v| {
        // OPlus/MediaTek gauges report millivolts (e.g. 4354) instead of µV.
        if v > 0 && v < 100_000 { v * 1000 } else { v }
    });
    let oplus_chg = root.with_file_name("oplus_chg");
    let quick = parse_opt::<u8>(root.with_file_name("qcom-battery").join("quick_charge_type"), "quick_charge_type")?
        .is_some_and(|k| (1..=4).contains(&k))
        || parse_opt::<u32>(oplus_chg.join("battery/voocchg_ing"), "voocchg_ing")?.is_some_and(|v| v > 0)
        || parse_opt::<u32>(oplus_chg.join("battery/fast_charge"), "fast_charge")?.is_some_and(|v| v > 0)
        || parse_opt::<u32>(oplus_chg.join("usb/fast_chg_type"), "fast_chg_type")?.is_some_and(|v| v > 0);
    let design = match vivo_cms_design(root)? {
        Some(uah) => Some(uah),
        None => parse_opt::<i64>(dir.join("charge_full_design"), "charge_full_design")?
            .and_then(|v| u64::try_from(v).ok())
            .map(scale_uah),
    };
    let full = parse_opt::<i64>(dir.join("charge_full"), "charge_full")?
        .and_then(|v| u64::try_from(v).ok())
        .map(scale_uah);
    Ok(Some(Battery {
        level: parse(&read(dir.join("capacity"))?, "capacity")?,
        charge,
        temp: parse_opt(dir.join("temp"), "temp")?,
        health: read_opt(dir.join("health"))?,
        cycles: parse_opt::<i32>(dir.join("cycle_count"), "cycle_count")?.and_then(|c| u32::try_from(c).ok()),
        design,
        full,
        voltage,
        // How quickly the charger charges: Qualcomm quick_charge_type 1..=4 or
        // OPLUS SUPERVOOC / PD fast charge nodes under oplus_chg.
        quick,
        plugged,
    }))
}

/// Fuel gauges such as Vivo's `ex-bms` (`sh366101`) report capacity in mAh
/// (e.g. `6630`) rather than µAh (`6_630_000`).
fn scale_uah(v: u64) -> u64 {
    if v > 0 && v < 100_000 { v * 1000 } else { v }
}

/// Read a single non-zero big-endian 32-bit FDT cell (`<u32>`) when present;
/// absent or multi-cell properties yield `None` so callers keep fallback
/// behavior.
fn read_fdt_u32(path: &Path) -> Result<Option<u32>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes.as_slice().try_into().ok().map(u32::from_be_bytes).filter(|&v| v > 0)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// On Vivo / iQOO Qualcomm phones driven by `vfcs-cms`, Qualcomm's
/// `qti_battery_charger` keeps the uncustomized QRD reference profile in
/// `battery/charge_full_design` (e.g. `2371000` µAh on SM8850), while the
/// phone's typical and rated capacities live on `cms`'s device-tree node and
/// its external fuel gauge (`vivo,ex-fg-psy-name`).
fn vivo_cms_design(root: &Path) -> Result<Option<u64>> {
    let cms_of = root.join("cms/device/of_node");
    if !cms_of.is_dir() {
        return Ok(None);
    }
    for prop in ["vivo,power-bigdata-capacity_max", "vivo,bat-cap-mah"] {
        if let Some(mah) = read_fdt_u32(&cms_of.join(prop))? {
            return Ok(Some(u64::from(mah) * 1000));
        }
    }
    if let Some(psy) = read_opt(cms_of.join("vivo,ex-fg-psy-name"))? {
        let psy = psy.trim_end_matches('\0').trim();
        if !psy.is_empty() {
            return Ok(parse_opt::<i64>(root.join(psy).join("charge_full_design"), "charge_full_design")?
                .and_then(|v| u64::try_from(v).ok())
                .filter(|&v| v > 0)
                .map(scale_uah));
        }
    }
    Ok(None)
}

/// Whether the power supply in `dir` says a charger or a computer is
/// attached to it.
fn online(dir: &Path) -> Result<bool> {
    let path = dir.join("online");
    said_online(fs::read_to_string(&path)).with_context(|| format!("read {}", path.display()))
}

/// What a power supply's `online` file says, as reading it went. A supply
/// without one has no say, and one whose driver cannot tell yet, as
/// Qualcomm's USB-C connector cannot early in a boot, answers "try again":
/// either is taken as offline, and the next reading asks again.
fn said_online(read: std::io::Result<String>) -> std::io::Result<bool> {
    match read {
        Ok(s) => Ok(s.trim() == "1"),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock) => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpulist_ranges_and_singles() {
        assert_eq!(cpulist("0-7").unwrap(), (0..8).collect::<Vec<_>>());
        assert_eq!(cpulist("0-3,6,8-9").unwrap(), vec![0, 1, 2, 3, 6, 8, 9]);
        assert_eq!(cpulist("0").unwrap(), vec![0]);
        assert!(cpulist("3-1").is_err());
        assert!(cpulist("").is_err());
    }

    #[test]
    fn mem_total_from_meminfo() {
        // Values reported by a Xiaomi 17 Ultra.
        let text = "MemTotal:       15472464 kB\nMemFree:         2381608 kB\n";
        assert_eq!(mem_total(text).unwrap(), 15_472_464);
        assert!(mem_total("MemFree: 1 kB\n").is_err());
    }

    #[test]
    fn the_time_zone_the_system_is_set_to_is_read_from_what_init_keeps() {
        use prost::Message;
        let record = |name: &str, value: &str| KeptProp { name: Some(name.into()), value: Some(value.into()) };
        let data = tempfile::tempdir().unwrap();
        assert_eq!(kept_time_zone(data.path()).unwrap(), None, "a data partition made afresh");
        let file = data.path().join(KEPT_PROPS);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let kept = KeptProps { properties: vec![record("persist.sys.locale", "tr-TR"), record(TIME_ZONE, "Europe/Istanbul"), record("persist.sys.timezone_confidence", "100")] };
        fs::write(&file, kept.encode_to_vec()).unwrap();
        assert_eq!(kept_time_zone(data.path()).unwrap().as_deref(), Some("Europe/Istanbul"));
        fs::write(&file, KeptProps { properties: vec![record("persist.sys.locale", "tr-TR"), record(TIME_ZONE, "")] }.encode_to_vec()).unwrap();
        assert_eq!(kept_time_zone(data.path()).unwrap(), None, "a system that has set none");
        fs::write(&file, [0xff, 0xff, 0xff]).unwrap();
        assert!(kept_time_zone(data.path()).is_err(), "a file that is not init's");
    }

    #[test]
    fn patch_level_parses_dates_only() {
        let p: PatchLevel = "2026-10-01".parse().unwrap();
        assert_eq!(p, PatchLevel { year: 2026, month: 10, day: 1 });
        assert!("2026-13-01".parse::<PatchLevel>().is_err());
        assert!("2026-10".parse::<PatchLevel>().is_err());
        assert!("October 2026".parse::<PatchLevel>().is_err());
    }

    #[test]
    fn kernel_release_is_readable() {
        assert!(!kernel_release().unwrap().is_empty());
    }

    #[test]
    fn a_battery_charged_quickly_says_so_beside_the_power_supplies() {
        // The 17 Ultra's in the recovery, on a charger it charges slowly on.
        let class = tempfile::tempdir().unwrap();
        let supplies = class.path().join("power_supply");
        let bat = supplies.join("battery");
        fs::create_dir_all(&bat).unwrap();
        for (name, value) in [("type", "Battery"), ("status", "Charging"), ("capacity", "96"), ("temp", "377")] {
            fs::write(bat.join(name), format!("{value}\n")).unwrap();
        }
        let b = battery(&supplies).unwrap().expect("a battery");
        assert_eq!((b.level, b.temp, b.quick), (96, Some(377), false), "a phone that does not tell charges as it may");
        let qcom = class.path().join("qcom-battery");
        fs::create_dir_all(&qcom).unwrap();
        fs::write(qcom.join("quick_charge_type"), "0\n").unwrap();
        assert!(!battery(&supplies).unwrap().expect("a battery").quick);
        fs::write(qcom.join("quick_charge_type"), "3\n").unwrap();
        assert!(battery(&supplies).unwrap().expect("a battery").quick, "turbo charging is quick");
    }

    #[test]
    fn the_phone_is_plugged_in_while_a_power_supply_besides_the_battery_is_online() {
        // The 13 Ultra's power supplies in the recovery.
        let class = tempfile::tempdir().unwrap();
        let supplies = class.path().join("power_supply");
        let supply = |name: &str, files: &[(&str, &str)]| {
            let dir = supplies.join(name);
            fs::create_dir_all(&dir).unwrap();
            for (file, value) in files {
                fs::write(dir.join(file), format!("{value}\n")).unwrap();
            }
        };
        supply("battery", &[("type", "Battery"), ("status", "Discharging"), ("capacity", "80")]);
        supply("usb", &[("type", "USB"), ("online", "0")]);
        supply("wireless", &[("type", "Wireless"), ("online", "0")]);
        supply("ucsi-source-psy-soc:qcom,pmic_glink:qcom,ucsi1", &[("type", "USB"), ("online", "0")]);
        assert!(!battery(&supplies).unwrap().expect("a battery").plugged, "on its battery alone");
        supply("usb", &[("type", "USB_PD"), ("online", "1")]);
        supply("ucsi-source-psy-soc:qcom,pmic_glink:qcom,ucsi1", &[("online", "1")]);
        assert!(battery(&supplies).unwrap().expect("a battery").plugged, "on a charger's cable");
        supply("usb", &[("type", "USB"), ("online", "0")]);
        supply("ucsi-source-psy-soc:qcom,pmic_glink:qcom,ucsi1", &[("online", "0")]);
        supply("wireless", &[("online", "1")]);
        assert!(battery(&supplies).unwrap().expect("a battery").plugged, "on a wireless charger");
    }

    #[test]
    fn a_power_supply_that_cannot_tell_yet_is_taken_as_offline() {
        use std::io::Error;
        assert!(said_online(Ok("1\n".into())).unwrap());
        assert!(!said_online(Ok("0\n".into())).unwrap());
        assert!(!said_online(Err(Error::from(ErrorKind::WouldBlock))).unwrap(), "Qualcomm's USB-C connector early in a boot");
        assert!(!said_online(Err(Error::from(ErrorKind::NotFound))).unwrap(), "a supply without the file");
        assert!(said_online(Err(Error::from(ErrorKind::PermissionDenied))).is_err(), "anything else is an error");
    }

    #[test]
    fn dummy_negative_capacity_supplies_are_skipped_and_millivolt_gauges_are_scaled() {
        let class = tempfile::tempdir().unwrap();
        let supplies = class.path().join("power_supply");
        let dummy = supplies.join("aa-mtk-battery");
        fs::create_dir_all(&dummy).unwrap();
        for (k, v) in [("type", "Battery"), ("status", "Unknown"), ("capacity", "-1")] {
            fs::write(dummy.join(k), format!("{v}\n")).unwrap();
        }
        let real = supplies.join("battery");
        fs::create_dir_all(&real).unwrap();
        for (k, v) in [("type", "Battery"), ("status", "Discharging"), ("capacity", "82"), ("voltage_now", "4354")] {
            fs::write(real.join(k), format!("{v}\n")).unwrap();
        }
        let b = battery(&supplies).unwrap().expect("real battery");
        assert_eq!(b.level, 82);
        assert_eq!(b.voltage, Some(4_354_000));
    }

    #[test]
    fn mtk_gauge_stays_ignored_while_oplus_charging_and_supervooc_report_accurately() {
        let class = tempfile::tempdir().unwrap();
        let supplies = class.path().join("power_supply");
        let supply = |name: &str, files: &[(&str, &str)]| {
            let dir = supplies.join(name);
            fs::create_dir_all(&dir).unwrap();
            for (file, value) in files {
                fs::write(dir.join(file), format!("{value}\n")).unwrap();
            }
        };
        supply("battery", &[("type", "Battery"), ("status", "Discharging"), ("capacity", "74"), ("voltage_now", "4037")]);
        supply("mtk-battery", &[("type", "Battery"), ("status", "Unknown"), ("capacity", "-1")]);
        supply("mtk-gauge", &[("type", "Unknown"), ("online", "1")]);
        supply("primary_chg", &[("type", "USB"), ("online", "0")]);
        supply("usb", &[("type", "Unknown"), ("online", "0")]);

        let unplugged = battery(&supplies).unwrap().expect("battery");
        assert!(!unplugged.plugged, "mtk-gauge online=1 must not mark the phone plugged in");
        assert!(!unplugged.quick);

        supply("usb", &[("online", "1")]);
        supply("battery", &[("status", "Charging")]);
        let plugged = battery(&supplies).unwrap().expect("battery");
        assert!(plugged.plugged, "usb port online marks the phone plugged in");
        assert!(!plugged.quick);

        let oplus_bat = class.path().join("oplus_chg/battery");
        fs::create_dir_all(&oplus_bat).unwrap();
        fs::write(oplus_bat.join("voocchg_ing"), "1\n").unwrap();
        let supervooc = battery(&supplies).unwrap().expect("battery");
        assert!(supervooc.plugged);
        assert!(supervooc.quick, "OPLUS SUPERVOOC fast charging is quick");
    }

    #[test]
    fn negative_cycle_count_or_capacity_sentinel_becomes_none_instead_of_error() {
        let class = tempfile::tempdir().unwrap();
        let supplies = class.path().join("power_supply");
        let bat = supplies.join("battery");
        fs::create_dir_all(&bat).unwrap();
        for (k, v) in [("type", "Battery"), ("status", "Discharging"), ("capacity", "90"), ("cycle_count", "-61"), ("charge_full", "-61")] {
            fs::write(bat.join(k), format!("{v}\n")).unwrap();
        }
        let b = battery(&supplies).unwrap().expect("battery");
        assert_eq!(b.level, 90);
        assert_eq!(b.cycles, None);
        assert_eq!(b.full, None);
    }

    #[test]
    fn vivo_cms_typical_and_external_bms_override_qrd_design_capacity() {
        // iQOO 15 (PD2505): Qualcomm's battery node retains the Pakala QRD
        // 2371 mAh profile while Vivo's cms_v5 FDT node and bq_bms fuel gauge
        // carry the real 7000 mAh typical and 6630 mAh rated capacities.
        let class = tempfile::tempdir().unwrap();
        let supplies = class.path().join("power_supply");
        let bat = supplies.join("battery");
        let bms = supplies.join("bq_bms");
        let cms_of = supplies.join("cms/device/of_node");
        fs::create_dir_all(&bat).unwrap();
        fs::create_dir_all(&bms).unwrap();
        fs::create_dir_all(&cms_of).unwrap();
        for (k, v) in [
            ("type", "Battery"),
            ("status", "Charging"),
            ("capacity", "35"),
            ("charge_full_design", "2371000"),
            ("charge_full", "6671000"),
        ] {
            fs::write(bat.join(k), format!("{v}\n")).unwrap();
        }
        for (k, v) in [("type", "Unknown"), ("charge_full_design", "6630"), ("charge_full", "6671000")] {
            fs::write(bms.join(k), format!("{v}\n")).unwrap();
        }
        fs::write(cms_of.join("vivo,power-bigdata-capacity_max"), 7000u32.to_be_bytes()).unwrap();
        fs::write(cms_of.join("vivo,bat-cap-mah"), 6630u32.to_be_bytes()).unwrap();
        fs::write(cms_of.join("vivo,ex-fg-psy-name"), b"bq_bms\0").unwrap();

        let b = battery(&supplies).unwrap().expect("battery");
        assert_eq!(b.design, Some(7_000_000));
        assert_eq!(b.full, Some(6_671_000));

        fs::remove_file(cms_of.join("vivo,power-bigdata-capacity_max")).unwrap();
        assert_eq!(battery(&supplies).unwrap().unwrap().design, Some(6_630_000));

        // Unexpected multi-cell FDT layout falls back to vivo,ex-fg-psy-name
        // (`bq_bms/charge_full_design` in mAh) rather than failing.
        fs::write(cms_of.join("vivo,bat-cap-mah"), [0u8; 8]).unwrap();
        assert_eq!(battery(&supplies).unwrap().unwrap().design, Some(6_630_000));

        fs::remove_file(cms_of.join("vivo,ex-fg-psy-name")).unwrap();
        assert_eq!(battery(&supplies).unwrap().unwrap().design, Some(2_371_000));
    }
}
