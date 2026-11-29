use crate::waveform::{made, scaled, share, ticks, RATE, TICKS_RATE};
use anyhow::{anyhow, ensure, Context, Result};
use evdev::raw_stream::RawDevice;
use skyward_config::Strength;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// linux/input-event-codes.h
const EV_FF: u16 = 0x15;
const FF_PERIODIC: u16 = 0x51;
const FF_CUSTOM: u16 = 0x5d;

const SYSFS_VIBRATOR: &str = "/sys/class/leds/vibrator";

/// The ticks play at this share of the drive the driver gives samples at in
/// full, whatever the slider says: the 17 Ultra's own system plays them at
/// 3527 mV of the 8500 mV its device tree gives.
const TICKS_STRENGTH: f32 = 0.415;
/// How long the ticks stay loaded once their samples have run out, as the
/// phone's own system leaves them: the motor comes to rest on its own
/// before taking them away brakes it.
const TICKS_REST: Duration = Duration::from_millis(40);

/// The vibration motor, played either through the kernel's force-feedback
/// events or through an Awinic/OPlus `/sys/class/leds/vibrator` LED class
/// node on phones whose driver exposes no force-feedback input device.
pub struct Haptics {
    strength: Strength,
    backend: Backend,
}

enum Backend {
    ForceFeedback {
        dev: File,
        click: Click,
        ticks: Click,
        /// Whether the driver is given the strength in the samples it plays.
        scale_samples: bool,
        /// The click playing, by its slot and its count, until it is taken
        /// away; a click taken away early by the next is not taken away again.
        playing: Arc<Mutex<Option<(i16, u64)>>>,
        clicks: u64,
    },
    SysfsVibrator {
        dir: PathBuf,
        click_index: Option<i16>,
    },
}

/// What a click is.
enum Click {
    /// A waveform the driver keeps, by its number. The driver says how long
    /// it plays as it loads it.
    Kept(i16),
    /// Samples made at the motor's resonant frequency, which the driver
    /// plays as they are, at `rate` a second.
    Samples { data: Vec<i8>, rate: u32 },
}

impl Haptics {
    /// Open the vibration motor (preferring `EV_FF`, falling back to
    /// `/sys/class/leds/vibrator`) and prepare its click and ticks.
    pub fn open(cfg: &skyward_config::Haptics) -> Result<Haptics> {
        let hz = resonance(&cfg.resonance)?;
        match motor() {
            Ok((path, dev)) => {
                let click = match cfg.click {
                    Some(id) => {
                        eprintln!("haptics {}: clicks with waveform {id}, ticks made for a motor swinging at {hz} Hz", path.display());
                        Click::Kept(id)
                    }
                    None => {
                        eprintln!("haptics {}: clicks and ticks made for a motor swinging at {hz} Hz", path.display());
                        Click::Samples { data: made(hz), rate: RATE }
                    }
                };
                let ticks = Click::Samples { data: ticks(hz), rate: TICKS_RATE };
                Ok(Haptics {
                    strength: cfg.strength,
                    backend: Backend::ForceFeedback {
                        dev,
                        click,
                        ticks,
                        scale_samples: cfg.scale_samples,
                        playing: Arc::new(Mutex::new(None)),
                        clicks: 0,
                    },
                })
            }
            Err(ff_err) => {
                let dir = PathBuf::from(SYSFS_VIBRATOR);
                if dir.join("activate").exists() || dir.join("oplus_activate").exists() {
                    eprintln!("haptics {}: sysfs LED vibrator (motor resonance {hz} Hz)", dir.display());
                    Ok(Haptics {
                        strength: cfg.strength,
                        backend: Backend::SysfsVibrator { dir, click_index: cfg.click },
                    })
                } else {
                    Err(ff_err)
                }
            }
        }
    }

    /// One short click at the strength the slider's `position` gives, after
    /// taking away one still playing. Gives how long it plays.
    pub fn click(&mut self, position: f32) -> Result<Duration> {
        self.start(false, share(&self.strength, position))
    }

    /// The ticks of the screen going off, as strong as the phone's own
    /// system plays them whatever the slider says. Gives how long they play.
    pub fn ticks(&mut self) -> Result<Duration> {
        self.start(true, TICKS_STRENGTH)
    }

    /// Play the ticks, or else the click, at `share` of its full strength,
    /// after taking away what still plays.
    fn start(&mut self, ticks: bool, share: f32) -> Result<Duration> {
        match &mut self.backend {
            Backend::ForceFeedback { dev, click, ticks: ticks_wave, scale_samples, playing, clicks } => {
                let mut guard = playing.lock().expect("no thread panics while it holds the click playing");
                if let Some((slot, _)) = guard.take() {
                    erase(dev, slot).context("take away the click still playing")?;
                }
                let effect = if ticks { &*ticks_wave } else { &*click };
                let loaded = upload(dev, effect, share, *scale_samples).context("load the click")?;
                play(dev, loaded.slot).context("play the click")?;
                *clicks += 1;
                let this = (loaded.slot, *clicks);
                *guard = Some(this);
                drop(guard);
                let dev_clone = dev.try_clone().context("share the motor")?;
                let length = loaded.length + if ticks { TICKS_REST } else { Duration::ZERO };
                // Timed from now: a thread may wait a while before it first runs.
                let until = Instant::now() + length;
                let playing_clone = playing.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(until.saturating_duration_since(Instant::now()));
                    let mut guard = playing_clone.lock().expect("no thread panics while it holds the click playing");
                    if *guard == Some(this) {
                        *guard = None;
                        if let Err(e) = erase(&dev_clone, this.0) {
                            eprintln!("take away the click: {e}");
                        }
                    }
                });
                Ok(length)
            }
            Backend::SysfsVibrator { dir, click_index } => {
                play_sysfs(dir, *click_index, ticks, share)
            }
        }
    }
}

fn play_sysfs(dir: &Path, click_index: Option<i16>, ticks: bool, share: f32) -> Result<Duration> {
    let gain_val = ((share.clamp(0.0, 1.0) * 128.0).round() as u32).clamp(16, 128);
    let gain_path = dir.join("gain");
    if gain_path.exists() {
        let _ = fs::write(&gain_path, gain_val.to_string());
    }
    let duration_node = if dir.join("oplus_duration").exists() {
        dir.join("oplus_duration")
    } else {
        dir.join("duration")
    };
    let activate_node = if dir.join("oplus_activate").exists() {
        dir.join("oplus_activate")
    } else {
        dir.join("activate")
    };
    if ticks {
        let _ = fs::write(&activate_node, "0");
        fs::write(&duration_node, "10").with_context(|| format!("write {}", duration_node.display()))?;
        fs::write(&activate_node, "1").with_context(|| format!("write {}", activate_node.display()))?;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(45));
            let _ = fs::write(&duration_node, "10");
            let _ = fs::write(&activate_node, "1");
        });
        return Ok(Duration::from_millis(55));
    }
    let _ = fs::write(&activate_node, "0");
    if let Some(idx) = click_index.filter(|&i| i > 0)
        && dir.join("index").exists()
    {
        fs::write(dir.join("index"), idx.to_string()).context("write vibrator waveform index")?;
        fs::write(&activate_node, "1").with_context(|| format!("write {}", activate_node.display()))?;
        return Ok(Duration::from_millis(12));
    }
    fs::write(&duration_node, "12").with_context(|| format!("write {}", duration_node.display()))?;
    fs::write(&activate_node, "1").with_context(|| format!("write {}", activate_node.display()))?;
    Ok(Duration::from_millis(12))
}

/// Play the configured click once at the slider's `position`, or else the
/// ticks of the screen going off, saying how strongly and for how long, for
/// trying out a motor.
pub fn probe(cfg: &skyward_config::Haptics, position: f32, ticks: bool) -> Result<()> {
    let mut haptics = Haptics::open(cfg)?;
    let (what, strength, length) = if ticks {
        ("ticks", TICKS_STRENGTH, haptics.ticks()?)
    } else {
        ("click", share(&cfg.strength, position), haptics.click(position)?)
    };
    // Once it has played out, what played goes with the device as the
    // command ends.
    std::thread::sleep(length);
    println!("played the {what} at {strength:.3} of the full strength, {} ms long", length.as_millis());
    Ok(())
}

/// The first input device under /dev/input that takes periodic
/// force-feedback effects, opened for writing.
fn motor() -> Result<(PathBuf, File)> {
    for (path, dev) in evdev::raw_stream::enumerate() {
        if takes_periodic(&dev) {
            let file = OpenOptions::new().read(true).write(true).open(&path).with_context(|| format!("open {}", path.display()))?;
            return Ok((path, file));
        }
    }
    Err(anyhow!("no input device takes force-feedback effects"))
}

fn takes_periodic(dev: &RawDevice) -> bool {
    dev.supported_ff().is_some_and(|ff| ff.contains(evdev::FFEffectCode::FF_PERIODIC))
}

/// Parse a motor's resonant frequency text into hertz: drivers report either
/// tenths of a hertz (`"1724"`, `"1755"`) or whole/decimal hertz (`"134 Hz"`,
/// `"134.8"`). LRA motors resonate below 500 Hz, so values `>= 500` are tenths.
fn parse_resonance(text: &str, file: &str) -> Result<f32> {
    let raw: f32 = text
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .with_context(|| format!("{file} holds {text:?}"))?;
    ensure!(raw > 0.0 && raw.is_finite(), "{file} says the motor swings at 0 Hz");
    Ok(if raw >= 500.0 { raw / 10.0 } else { raw })
}

/// The motor's resonant frequency in hertz, from the file the driver says
/// it in.
fn resonance(file: &str) -> Result<f32> {
    let text = fs::read_to_string(file).with_context(|| format!("read {file}"))?;
    parse_resonance(&text, file)
}

/// A click as the driver loaded it: the slot the kernel keeps it in, and
/// how long it plays.
struct Loaded {
    slot: i16,
    length: Duration,
}

/// Samples handed to the driver to play as they are, as its
/// `custom_fifo_data` lays them out.
#[repr(C)]
struct Samples {
    /// Unused by the driver.
    index: u32,
    length: u32,
    rate: u32,
    data: *const i8,
}

/// Load `click` at `share` of its full strength as a custom periodic
/// effect in a slot of its own. The driver drives the motor at the click's
/// highest voltage times the magnitude; where it is given the strength in
/// the samples it plays, `scale_samples`, they are made that share of
/// themselves and the magnitude is the full one.
fn upload(dev: &File, click: &Click, share: f32, scale_samples: bool) -> Result<Loaded> {
    let share = share.clamp(0.0, 1.0);
    // Kept until the driver has copied what the effect points to.
    let lighter = match click {
        Click::Samples { data, .. } if scale_samples => Some(scaled(data, share)),
        _ => None,
    };
    // The driver tells the two kinds apart by the length in bytes of what
    // the effect points to, and loads nothing for any other length, though
    // the upload still succeeds. For a waveform it keeps it reads the
    // waveform's number from the first of three values and writes how long
    // it plays into the other two, in whole seconds and then milliseconds.
    let mut kept: [i16; 3] = [0; 3];
    let mut samples = Samples { index: 0, length: 0, rate: RATE, data: std::ptr::null() };
    let (len, data) = match click {
        Click::Kept(id) => {
            kept[0] = *id;
            (std::mem::size_of_val(&kept), kept.as_mut_ptr())
        }
        Click::Samples { data, rate } => {
            samples.length = u32::try_from(data.len())?;
            samples.rate = *rate;
            samples.data = lighter.as_deref().unwrap_or(data).as_ptr();
            (std::mem::size_of::<Samples>(), (&mut samples as *mut Samples).cast::<i16>())
        }
    };
    let periodic = libc::ff_periodic_effect {
        waveform: FF_CUSTOM,
        period: 0,
        magnitude: if lighter.is_some() { i16::MAX } else { (share * f32::from(i16::MAX)).round() as i16 },
        offset: 0,
        phase: 0,
        envelope: libc::ff_envelope { attack_length: 0, attack_level: 0, fade_length: 0, fade_level: 0 },
        custom_len: len as u32,
        custom_data: data,
    };
    let mut effect = libc::ff_effect {
        type_: FF_PERIODIC,
        id: -1,
        direction: 0,
        trigger: libc::ff_trigger { button: 0, interval: 0 },
        replay: libc::ff_replay { length: 0, delay: 0 },
        u: [0; 4],
    };
    // The union holds the periodic effect; it is exactly as large.
    const _: () = assert!(std::mem::size_of::<libc::ff_periodic_effect>() == std::mem::size_of::<[u64; 4]>());
    effect.u = unsafe { std::mem::transmute::<libc::ff_periodic_effect, [u64; 4]>(periodic) };
    // EVIOCSFF: _IOW('E', 0x80, struct ff_effect)
    let size = std::mem::size_of::<libc::ff_effect>() as u32;
    let request = (1u32 << 30) | (size << 16) | (u32::from(b'E') << 8) | 0x80;
    if unsafe { libc::ioctl(dev.as_raw_fd(), request as _, &mut effect) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let length = match click {
        Click::Kept(id) => {
            let [_, seconds, millis] = kept;
            let length = Duration::from_secs(u64::try_from(seconds)?) + Duration::from_millis(u64::try_from(millis)?);
            ensure!(!length.is_zero(), "the driver loaded waveform {id} without saying how long it plays");
            length
        }
        // The queue is full before the samples start playing.
        Click::Samples { data, rate } => Duration::from_secs_f64(data.len() as f64 / f64::from(*rate)),
    };
    Ok(Loaded { slot: effect.id, length })
}

/// Start the loaded effect in slot `id`.
fn play(dev: &mut File, id: i16) -> io::Result<()> {
    let event = libc::input_event { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_: EV_FF, code: id as u16, value: 1 };
    let bytes = unsafe { std::slice::from_raw_parts((&event as *const libc::input_event).cast::<u8>(), std::mem::size_of::<libc::input_event>()) };
    dev.write_all(bytes)
}

/// Take the effect in slot `id` away, which stops it for good.
fn erase(dev: &File, id: i16) -> io::Result<()> {
    // EVIOCRMFF: _IOW('E', 0x81, int)
    let request = (1u32 << 30) | ((std::mem::size_of::<libc::c_int>() as u32) << 16) | (u32::from(b'E') << 8) | 0x81;
    if unsafe { libc::ioctl(dev.as_raw_fd(), request as _, libc::c_int::from(id)) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resonance_reads_both_tenths_of_a_hertz_and_whole_hertz() {
        assert!((parse_resonance("1724\n", "f").unwrap() - 172.4).abs() < 0.01);
        assert!((parse_resonance("1755\n", "f").unwrap() - 175.5).abs() < 0.01);
        assert!((parse_resonance("134 Hz\n", "f").unwrap() - 134.0).abs() < 0.01);
        assert!((parse_resonance("134.8\n", "f").unwrap() - 134.8).abs() < 0.01);
        assert!(parse_resonance("0\n", "f").is_err());
    }
}
