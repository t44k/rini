//! Sunlight mode: the colours inverted so the screen stays readable in bright light, by the
//! ambient light sensor or by hand.
//!
//! The inversion is the monitor's gamma table run backwards (on top of night light's or a gamma
//! client's), so it costs nothing to draw, direct scanout keeps working and screenshots keep the
//! real colours. Surfaces that should keep theirs (videos, windows a rule names) are drawn
//! inverted already (`render::spared`), and the table turns them back.
//!
//! The sensor is read on the status thread (`ui::sysinfo`), which wakes every two seconds
//! anyway: a read takes about 100 ms (the sensor hub wakes the sensor and waits for a sample) but
//! hardly any CPU, and nothing reads it while sunlight mode doesn't follow it or the screens are
//! off.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::output::Output;
use tracing::warn;

use crate::config::SunlightConfig;
use crate::state::{Rini, State};

/// Where the kernel lists iio devices (the light sensors among them).
pub const IIO_ROOT: &str = "/sys/bus/iio/devices";

// ---------------------------------------------------------------- the sensor's verdict

/// When the light says invert, and when back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub on_lux: f64,
    pub off_lux: f64,
    pub hold: Duration,
}

impl From<&SunlightConfig> for Thresholds {
    fn from(config: &SunlightConfig) -> Self {
        Thresholds { on_lux: f64::from(config.on_lux), off_lux: f64::from(config.off_lux), hold: config.hold() }
    }
}

/// What the light sensor says: bright enough to invert or not, switching only once the light
/// has stayed past a threshold for the hold.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sensor {
    pub bright: bool,
    /// Since when the light has been past the threshold the other way.
    pending: Option<Instant>,
}

impl Sensor {
    /// Takes a reading; true when the verdict changed.
    pub fn feed(&mut self, lux: f64, now: Instant, t: &Thresholds) -> bool {
        let past = if self.bright { lux <= t.off_lux } else { lux >= t.on_lux };
        if !past {
            self.pending = None;
            return false;
        }
        let since = *self.pending.get_or_insert(now);
        if now.saturating_duration_since(since) < t.hold {
            return false;
        }
        self.bright = !self.bright;
        self.pending = None;
        true
    }

    /// How long the light has been past the threshold the other way.
    pub fn pending_for(&self, now: Instant) -> Option<Duration> {
        self.pending.map(|since| now.saturating_duration_since(since))
    }
}

/// The override after switching by hand to `on`, where the sensor (when followed) says
/// `verdict`: none when they agree, so switching to what the sensor says goes back to it.
pub fn manual_for(on: bool, verdict: Option<bool>) -> Option<bool> {
    (on != verdict.unwrap_or(false)).then_some(on)
}

/// Inverted or not: by hand while that lasts, else as the sensor says (when followed).
pub fn active(verdict: Option<bool>, manual: Option<bool>) -> bool {
    manual.or(verdict).unwrap_or(false)
}

// ---------------------------------------------------------------- gamma tables

/// A gamma table that leaves colours as they are: `size` entries per channel (red, green, blue).
pub fn identity_ramp(size: usize) -> Vec<u16> {
    let last = (size.max(2) - 1) as u64;
    (0..size).map(|i| (i as u64 * 0xffff / last) as u16).cycle().take(size * 3).collect()
}

/// `ramp` run backwards channel by channel: dark becomes light, and the ramp's own tint (night
/// light's) still applies to what's shown.
pub fn reverse_ramp(ramp: &[u16], size: usize) -> Vec<u16> {
    if size == 0 {
        return ramp.to_vec();
    }
    ramp.chunks(size).flat_map(|channel| channel.iter().rev().copied()).collect()
}

/// Whether buffers of this format are video frames (YUV): what browsers hand over as a video's
/// own surface.
pub fn is_yuv(format: Fourcc) -> bool {
    use Fourcc as F;
    matches!(
        format,
        F::Nv12
            | F::Nv15
            | F::Nv16
            | F::Nv21
            | F::Nv24
            | F::Nv42
            | F::Nv61
            | F::P010
            | F::P012
            | F::P016
            | F::P210
            | F::Q401
            | F::Q410
            | F::Yuyv
            | F::Yvyu
            | F::Uyvy
            | F::Vyuy
            | F::Ayuv
            | F::Xyuv8888
            | F::Vuy888
            | F::Vuy101010
            | F::Y210
            | F::Y212
            | F::Y216
            | F::Y410
            | F::Y412
            | F::Y416
            | F::Yuv410
            | F::Yuv411
            | F::Yuv420
            | F::Yuv422
            | F::Yuv444
            | F::Yvu410
            | F::Yvu411
            | F::Yvu420
            | F::Yvu422
            | F::Yvu444
            | F::Yuv420_8bit
            | F::Yuv420_10bit
    )
}

// ---------------------------------------------------------------- reading the sensor

/// The ambient light sensors (iio devices named `als`) under `root`.
pub fn find_als(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|dir| std::fs::read_to_string(dir.join("name")).is_ok_and(|name| name.trim() == "als"))
        .collect();
    found.sort();
    found
}

/// One sensor's light in lux: its processed value, else raw plus offset times scale.
pub fn read_lux(dir: &Path) -> Option<f64> {
    let read = |name: &str| -> Option<f64> { std::fs::read_to_string(dir.join(name)).ok()?.trim().parse().ok() };
    if let Some(lux) = read("in_illuminance_input") {
        return Some(lux.max(0.0));
    }
    let raw = read("in_illuminance_raw")?;
    let offset = read("in_illuminance_offset").unwrap_or(0.0);
    let scale = read("in_illuminance_scale").unwrap_or(1.0);
    Some(((raw + offset) * scale).max(0.0))
}

/// What the status thread found when it looked at the light.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LightReading {
    /// The brightest sensor's lux, and how long the read took.
    Lux { lux: f64, took: Duration },
    /// No light sensor answered.
    NoSensor,
}

/// Reads the light sensors on the status thread; looks for them again now and then while none
/// answers (the sensor hub may come up late).
pub struct LightReader {
    root: PathBuf,
    sensors: Vec<PathBuf>,
    looked: Option<Instant>,
}

impl LightReader {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LightReader { root: root.into(), sensors: Vec::new(), looked: None }
    }

    pub fn read(&mut self) -> LightReading {
        let now = Instant::now();
        if self.sensors.is_empty() && self.looked.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(30)) {
            self.sensors = find_als(&self.root);
            self.looked = Some(now);
        }
        // The brightest: a sensor in shadow (or a second view of the same one) doesn't win.
        let lux = self.sensors.iter().filter_map(|dir| read_lux(dir)).reduce(f64::max);
        match lux {
            Some(lux) => LightReading::Lux { lux, took: now.elapsed() },
            None => {
                self.sensors.clear();
                LightReading::NoSensor
            }
        }
    }
}

// ---------------------------------------------------------------- at runtime

/// What sunlight mode does on one monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSunlight {
    /// Its colours inverted or not.
    Applied(bool),
    /// Left out (`[[output]] sunlight = false`).
    Excluded,
    /// No gamma table to change (nested, headless, or the driver has none).
    NoGamma,
}

/// Sunlight mode's state between readings.
#[derive(Default)]
pub struct SunlightState {
    pub sensor: Sensor,
    /// The last reading, when it came, and how long it took.
    pub lux: Option<f64>,
    pub read_at: Option<Instant>,
    pub took: Option<Duration>,
    /// Whether a light sensor answered (`None`: not looked yet).
    pub has_sensor: Option<bool>,
    /// Switched by hand, until the sensor's verdict next changes.
    pub manual: Option<bool>,
    /// Inverted now (as last applied).
    pub active: bool,
    /// What sunlight mode does on each monitor (from the last look).
    pub outputs: HashMap<String, OutputSunlight>,
    /// Some monitor is inverted now (the brightness follows this, not `active`: with nothing to
    /// invert, nested or headless, it's left alone).
    pub inverting: bool,
    /// The brightness (percent) from before sunlight mode turned it up.
    pub boost: Option<u8>,
    /// Tells the status thread to read the sensor (it's following it and a screen is on).
    pub gate: Arc<AtomicBool>,
}

impl SunlightState {
    /// What the sensor says, when it's followed and there is one.
    pub fn verdict(&self, config: &SunlightConfig) -> Option<bool> {
        (config.auto && self.has_sensor == Some(true)).then_some(self.sensor.bright)
    }

    /// Inverted or not, now.
    pub fn wanted(&self, config: &SunlightConfig) -> bool {
        active(self.verdict(config), self.manual)
    }

    /// Whether `output`'s colours are inverted now (spared surfaces are drawn inverted then).
    pub fn inverted(&self, output: &Output) -> bool {
        self.outputs.get(&output.name()) == Some(&OutputSunlight::Applied(true))
    }
}

impl Rini {
    /// Whether the status thread should read the light: sunlight mode follows it and a screen
    /// is on.
    pub fn sync_sunlight_gate(&self) {
        let wanted = self.config.sunlight.auto && self.monitors_active && !self.outputs.is_empty();
        self.sunlight.gate.store(wanted, Ordering::Relaxed);
    }
}

impl State {
    /// A look at the light from the status thread.
    pub fn sunlight_sample(&mut self, reading: LightReading) {
        let now = Instant::now();
        let lb = &mut self.rini;
        let thresholds = Thresholds::from(&lb.config.sunlight);
        match reading {
            LightReading::Lux { lux, took } => {
                let first = lb.sunlight.has_sensor != Some(true);
                lb.sunlight.has_sensor = Some(true);
                lb.sunlight.lux = Some(lux);
                lb.sunlight.took = Some(took);
                lb.sunlight.read_at = Some(now);
                if lb.sunlight.sensor.feed(lux, now, &thresholds) {
                    // The light changed: what was set by hand gives way.
                    lb.sunlight.manual = None;
                    self.sunlight_apply();
                } else if first {
                    self.sunlight_apply();
                }
            }
            LightReading::NoSensor => {
                if lb.sunlight.has_sensor != Some(false) {
                    lb.sunlight.has_sensor = Some(false);
                    lb.sunlight.lux = None;
                    self.sunlight_apply();
                }
            }
        }
        let lb = &mut self.rini;
        lb.sync_sunlight_gate();
        if lb.refresh_monitors_cx() {
            lb.refresh_panel();
        }
    }

    /// Switches sunlight mode by hand (`None`: the other way from now) until the sensor's
    /// verdict next changes, or back to the sensor.
    pub fn set_sunlight(&mut self, on: Option<bool>, back_to_sensor: bool) {
        let lb = &mut self.rini;
        let verdict = lb.sunlight.verdict(&lb.config.sunlight);
        lb.sunlight.manual = if back_to_sensor {
            None
        } else {
            let on = on.unwrap_or(!lb.sunlight.wanted(&lb.config.sunlight));
            manual_for(on, verdict)
        };
        self.sunlight_apply();
    }

    /// What sunlight mode should do on `output` now.
    pub fn sunlight_for(&self, output: &Output) -> OutputSunlight {
        let lb = &self.rini;
        if !lb.config.output_sunlight(&output.name(), &crate::backend::udev::output_description(output)) {
            OutputSunlight::Excluded
        } else if self.backend.gamma_size(output).is_none() {
            OutputSunlight::NoGamma
        } else {
            OutputSunlight::Applied(lb.sunlight.wanted(&lb.config.sunlight))
        }
    }

    /// Brings every monitor to where sunlight mode should be now: inverts or restores the gamma
    /// tables that differ, redraws them (spared surfaces change), and on a switch flashes it and
    /// turns the brightness up or back.
    pub fn sunlight_apply(&mut self) {
        let outputs: Vec<Output> = self.rini.outputs.iter().map(|o| o.output.clone()).collect();
        let mut statuses = HashMap::new();
        for output in &outputs {
            let mut status = self.sunlight_for(output);
            let want = status == OutputSunlight::Applied(true);
            if let Some(has) = self.backend.gamma_inverted(output)
                && has != want
            {
                if let Err(err) = self.backend.set_gamma_inverted(output, want) {
                    warn!("sunlight mode on {}: {err:#}", output.name());
                    status = OutputSunlight::Applied(has);
                }
                self.rini.queue_redraw(output);
            }
            statuses.insert(output.name(), status);
        }
        let lb = &mut self.rini;
        let active = lb.sunlight.wanted(&lb.config.sunlight);
        let switched = active != lb.sunlight.active;
        lb.sunlight.active = active;
        let changed = lb.sunlight.outputs != statuses;
        if changed {
            // A spared surface is drawn differently on an inverted monitor.
            for output in &outputs {
                lb.queue_redraw(output);
            }
        }
        let inverting = statuses.values().any(|s| *s == OutputSunlight::Applied(true));
        lb.sunlight.outputs = statuses;
        if inverting != lb.sunlight.inverting {
            lb.sunlight.inverting = inverting;
            lb.sunlight_brightness(inverting);
        }
        if switched {
            lb.flash_widget("sunlight", None);
        }
        lb.sync_sunlight_gate();
        if lb.refresh_monitors_cx() || changed || switched {
            lb.refresh_menu();
            lb.refresh_panel();
        }
    }
}

impl Rini {
    /// Turns the brightness all the way up as sunlight mode comes on, and back to where it was
    /// as it goes off (unless it was changed in between).
    fn sunlight_brightness(&mut self, on: bool) {
        let now = crate::ui::media::read_backlight(Path::new("/sys/class/backlight"));
        if on {
            if self.config.sunlight.max_brightness
                && let Some(level) = now
                && level < 100
            {
                self.sunlight.boost = Some(level);
                self.media_action(crate::config::action::MediaAction::SetBrightness(100));
            }
        } else if let Some(saved) = self.sunlight.boost.take()
            // Changed by hand while inverted: theirs stays. (Still at `saved`: the boost hasn't
            // gone through yet, and setting it again cancels it.)
            && now.is_none_or(|level| level == 100 || level == saved)
        {
            self.media_action(crate::config::action::MediaAction::SetBrightness(saved));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(on: f64, off: f64, hold: u64) -> Thresholds {
        Thresholds { on_lux: on, off_lux: off, hold: Duration::from_secs(hold) }
    }

    #[test]
    fn switches_after_the_hold() {
        let t = t(1500.0, 400.0, 6);
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut sensor = Sensor::default();
        assert!(!sensor.feed(20.0, at(0), &t));
        // Bright from 2 s on: inverted 6 s later.
        assert!(!sensor.feed(2000.0, at(2), &t));
        assert!(!sensor.feed(2500.0, at(4), &t));
        assert_eq!(sensor.pending_for(at(5)), Some(Duration::from_secs(3)));
        assert!(!sensor.feed(1800.0, at(6), &t));
        assert!(sensor.feed(1600.0, at(8), &t));
        assert!(sensor.bright && sensor.pending_for(at(8)).is_none());
        // Between the thresholds nothing changes, and a dip there starts the hold over.
        assert!(!sensor.feed(900.0, at(10), &t));
        assert!(!sensor.feed(300.0, at(12), &t));
        assert!(!sensor.feed(900.0, at(14), &t));
        assert!(!sensor.feed(300.0, at(16), &t));
        assert!(!sensor.feed(300.0, at(20), &t));
        assert!(sensor.feed(400.0, at(22), &t));
        assert!(!sensor.bright);
    }

    #[test]
    fn without_a_hold_at_once() {
        let mut sensor = Sensor::default();
        let now = Instant::now();
        assert!(sensor.feed(1500.0, now, &t(1500.0, 400.0, 0)));
        assert!(sensor.bright);
        assert!(sensor.feed(10.0, now, &t(1500.0, 400.0, 0)));
    }

    #[test]
    fn by_hand_until_the_light_changes() {
        // Bright: switching off by hand holds; switching back on is the sensor again.
        assert_eq!(manual_for(false, Some(true)), Some(false));
        assert_eq!(manual_for(true, Some(true)), None);
        assert!(!active(Some(true), Some(false)));
        assert!(active(Some(true), None));
        // Not followed (or no sensor): by hand only, off is nothing to hold.
        assert_eq!(manual_for(true, None), Some(true));
        assert_eq!(manual_for(false, None), None);
        assert!(active(None, Some(true)) && !active(None, None));

        let mut state = SunlightState { has_sensor: Some(true), ..Default::default() };
        let mut config = SunlightConfig::default();
        state.sensor.bright = true;
        assert_eq!(state.verdict(&config), Some(true));
        config.auto = false;
        assert_eq!(state.verdict(&config), None);
        assert!(!state.wanted(&config));
        state.manual = Some(true);
        assert!(state.wanted(&config));
    }

    #[test]
    fn ramps_backwards() {
        let identity = identity_ramp(256);
        assert_eq!(identity.len(), 768);
        assert_eq!((identity[0], identity[255], identity[256]), (0, 65535, 0));
        let inverted = reverse_ramp(&identity, 256);
        assert_eq!((inverted[0], inverted[255]), (65535, 0));
        assert_eq!((inverted[512], inverted[767]), (65535, 0));
        assert_eq!(reverse_ramp(&inverted, 256), identity);
        // Night light's tint stays on what's shown: white (index 0 now) keeps its warmth.
        let warm = crate::night::ramp(256, crate::night::kelvin_rgb(3500));
        let both = reverse_ramp(&warm, 256);
        assert_eq!(both[0], 65535);
        assert_eq!(both[512], warm[767]);
        assert!(both[512] < 65535 && both[767] == 0);
    }

    #[test]
    fn video_formats() {
        assert!(is_yuv(Fourcc::Nv12) && is_yuv(Fourcc::P010) && is_yuv(Fourcc::Yuyv) && is_yuv(Fourcc::Yuv420));
        assert!(!is_yuv(Fourcc::Argb8888) && !is_yuv(Fourcc::Xrgb8888) && !is_yuv(Fourcc::Abgr2101010));
    }

    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rini-sunlight-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn device(root: &Path, n: u32, files: &[(&str, &str)]) {
        let dir = root.join(format!("iio:device{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, value) in files {
            std::fs::write(dir.join(name), format!("{value}\n")).unwrap();
        }
    }

    #[test]
    fn reads_the_brightest_sensor() {
        let root = fixture("als");
        device(&root, 0, &[("name", "prox"), ("in_illuminance_raw", "999999")]);
        device(
            &root,
            1,
            &[("name", "als"), ("in_illuminance_raw", "19000"), ("in_illuminance_offset", "0"), ("in_illuminance_scale", "0.001000000")],
        );
        device(&root, 2, &[("name", "als"), ("in_illuminance_raw", "250"), ("in_illuminance_offset", "10")]);
        assert_eq!(find_als(&root).len(), 2);
        assert_eq!(read_lux(&root.join("iio:device1")), Some(19.0));
        // No scale counts as 1.
        assert_eq!(read_lux(&root.join("iio:device2")), Some(260.0));
        let mut reader = LightReader::new(&root);
        assert!(matches!(reader.read(), LightReading::Lux { lux, .. } if lux == 260.0));
        // The processed value wins.
        device(&root, 3, &[("name", "als"), ("in_illuminance_input", "1234.5"), ("in_illuminance_raw", "1")]);
        assert_eq!(read_lux(&root.join("iio:device3")), Some(1234.5));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_sensor() {
        let root = fixture("none");
        device(&root, 0, &[("name", "hinge")]);
        assert!(find_als(&root).is_empty());
        assert_eq!(LightReader::new(&root).read(), LightReading::NoSensor);
        assert_eq!(LightReader::new(root.join("missing")).read(), LightReading::NoSensor);
        let _ = std::fs::remove_dir_all(&root);
    }
}
