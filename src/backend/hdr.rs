//! HDR, per output: `[[output]] hdr` is off, on, or on demand, which is on while a fullscreen
//! window shows an HDR picture. Switching is a modeset, so the screen goes black for a moment:
//! on demand it stays on a few seconds longer than it's wanted.
//!
//! This is the monitor's side: what it can do (its EDID), telling it what it gets (connector
//! properties smithay doesn't touch, in a commit of their own) and when to switch. What's drawn
//! then is `render::hdr`.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use libdisplay_info_sys::info as ffi;
use smithay::reexports::drm::control::atomic::AtomicModeReq;
use smithay::reexports::drm::control::property::{self, ValueType};
use smithay::reexports::drm::control::{AtomicCommitFlags, Device as ControlDevice, connector, crtc};

use crate::color::{HDR_REFERENCE, HdrOutputMetadata, OutputColor, Primaries};
use crate::config::OutputConfig;
use crate::render::hdr::HdrScene;

/// `[[output]] hdr`.
pub use super::demand::Demand as HdrSetting;

/// On demand, HDR goes off only after this long without anything to show in it: leaving a video
/// for a look at something else doesn't blank the screen twice.
pub const OFF_AFTER: Duration = Duration::from_secs(4);

/// A monitor that doesn't say how bright it gets: what the plainest HDR ones do, in cd/m².
const PEAK: f64 = 400.0;
/// SDR white never goes below this, in cd/m²: a black screen couldn't be told from a broken one.
const DARKEST_WHITE: f64 = 2.0;

// ---------------------------------------------------------------- when

/// What an output can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrSupport {
    Supported,
    /// The monitor doesn't take PQ in BT.2020 (or says nothing about it).
    Monitor,
    /// The driver has no way to send it.
    Driver,
}

impl HdrSupport {
    pub fn name(self) -> &'static str {
        match self {
            HdrSupport::Supported => "yes",
            HdrSupport::Monitor => "not by the monitor",
            HdrSupport::Driver => "not by the driver",
        }
    }
}

/// One output's HDR: what's asked for, what it can do, and what it is.
#[derive(Debug, Clone)]
pub struct HdrPolicy {
    pub setting: HdrSetting,
    /// By hand (`hdr on|off|toggle`), over the setting, until `hdr auto`.
    pub manual: Option<bool>,
    pub support: HdrSupport,
    pub enabled: bool,
    /// A switch failed: no more tries until something is asked for anew.
    pub failed: bool,
    unwanted_since: Option<Instant>,
}

impl HdrPolicy {
    pub fn new(setting: HdrSetting, support: HdrSupport) -> HdrPolicy {
        HdrPolicy { setting, manual: None, support, enabled: false, failed: false, unwanted_since: None }
    }

    /// The setting, or what was asked for by hand.
    pub fn effective(&self) -> HdrSetting {
        match self.manual {
            Some(true) => HdrSetting::On,
            Some(false) => HdrSetting::Off,
            None => self.setting,
        }
    }

    /// Whether HDR can come up on this output at all, as things are set.
    pub fn available(&self) -> bool {
        self.support == HdrSupport::Supported && !self.failed && self.effective() != HdrSetting::Off
    }

    /// The state to switch to now, if any. `wanted`: something on screen asks for it; `allowed`:
    /// nothing rules it out (sunlight mode does).
    pub fn decide(&mut self, wanted: bool, allowed: bool, now: Instant) -> Option<bool> {
        if self.support != HdrSupport::Supported || self.failed {
            return None;
        }
        let target = match self.effective() {
            _ if !allowed => false,
            HdrSetting::Off => false,
            HdrSetting::On => true,
            HdrSetting::OnDemand if wanted => {
                self.unwanted_since = None;
                true
            }
            HdrSetting::OnDemand => {
                let since = *self.unwanted_since.get_or_insert(now);
                self.enabled && now.duration_since(since) < OFF_AFTER
            }
        };
        (target != self.enabled).then_some(target)
    }

    /// How long until on-demand HDR goes off, when it's only being held: nothing may be drawn
    /// till then, so a redraw has to be asked for.
    pub fn held_for(&self, now: Instant) -> Option<Duration> {
        let since = self.unwanted_since.filter(|_| self.enabled && self.effective() == HdrSetting::OnDemand)?;
        Some(OFF_AFTER.saturating_sub(now.duration_since(since)))
    }

    /// A new setting (the config changed): tries again even after a failure, and what was
    /// switched by hand gives way to it.
    pub fn set(&mut self, setting: HdrSetting) {
        if setting != self.setting {
            self.setting = setting;
            self.manual = None;
            self.failed = false;
            self.unwanted_since = None;
        }
    }

    /// By hand: on, off, the other way from now, or (`None`) back to the setting.
    pub fn by_hand(&mut self, cmd: Option<Option<bool>>) {
        self.manual = cmd.map(|on| on.unwrap_or(!self.enabled));
        self.failed = false;
        self.unwanted_since = None;
    }
}

/// An output's HDR without its brightness (which takes reading a file): cheap enough for every
/// pass of the event loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrSummary {
    pub support: HdrSupport,
    /// Switching failed (till the setting changes or it's asked for by hand).
    pub failed: bool,
    /// The setting, or what was asked for by hand.
    pub effective: HdrSetting,
    /// It could come up as things are set.
    pub available: bool,
    pub enabled: bool,
    pub display: Option<HdrDisplay>,
}

/// An output's HDR as the rest of rini sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrInfo {
    pub setting: HdrSetting,
    pub manual: Option<bool>,
    pub support: HdrSupport,
    pub enabled: bool,
    pub failed: bool,
    /// It could come up as things are set.
    pub available: bool,
    /// What it shows (or would), when it's supported.
    pub color: Option<OutputColor>,
}

impl HdrInfo {
    pub fn new(policy: &HdrPolicy, color: Option<OutputColor>) -> HdrInfo {
        HdrInfo {
            setting: policy.setting,
            manual: policy.manual,
            support: policy.support,
            enabled: policy.enabled,
            failed: policy.failed,
            available: policy.available(),
            color,
        }
    }

    pub fn json(&self) -> serde_json::Value {
        let round = |v: f64| (v * 10.0).round() / 10.0;
        serde_json::json!({
            "setting": self.setting.name(),
            "by_hand": self.manual,
            "support": self.support.name(),
            "enabled": self.enabled,
            "failed": self.failed,
            "peak": self.color.map(|c| round(c.peak)),
            "white": self.color.map(|c| round(c.white)),
        })
    }
}

// ---------------------------------------------------------------- the monitor

/// What a monitor says about itself in its EDID.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrDisplay {
    pub primaries: Primaries,
    /// The brightest it gets, all of it lit and the darkest, in cd/m².
    pub peak: f64,
    pub average: f64,
    pub darkest: f64,
}

impl HdrDisplay {
    /// What the monitor on `connector` says; `None` when it doesn't take PQ in BT.2020.
    pub fn for_connector(device: &impl ControlDevice, connector: connector::Handle) -> Option<HdrDisplay> {
        HdrDisplay::from_edid(&EdidInfo::parse(&edid(device, connector)?)?)
    }

    /// `None` when it doesn't take PQ in BT.2020.
    fn from_edid(info: &EdidInfo) -> Option<HdrDisplay> {
        let (hdr, colorimetry, p) = info.hdr();
        if !(hdr.pq && hdr.type1 && colorimetry.bt2020_rgb) {
            return None;
        }
        let at = |c: ffi::di_chromaticity_cie1931| [f64::from(c.x), f64::from(c.y)];
        let primaries = Some(Primaries { r: at(p.primary[0]), g: at(p.primary[1]), b: at(p.primary[2]), w: at(p.default_white) })
            .filter(|c| p.has_primaries && p.has_default_white_point && c.valid())
            .unwrap_or(Primaries::SRGB);
        Some(HdrDisplay::new(
            primaries,
            f64::from(hdr.desired_content_max_luminance),
            f64::from(hdr.desired_content_max_frame_avg_luminance),
            f64::from(hdr.desired_content_min_luminance),
        ))
    }

    /// With the gaps filled in (0 is "not said").
    pub fn new(primaries: Primaries, peak: f64, average: f64, darkest: f64) -> HdrDisplay {
        let peak = if peak > 0.0 { peak } else { PEAK };
        let average = if average > 0.0 { average.min(peak) } else { peak };
        HdrDisplay { primaries, peak, average, darkest: darkest.max(0.0) }
    }

    /// How the last pass sends the picture. SDR white is what `[[output]] sdr_white` says, else
    /// where the backlight is (as a part of all it does, which is the panel fully lit), else
    /// what HDR content takes for white.
    pub fn color(&self, configured: Option<f64>, backlight: Option<f64>) -> OutputColor {
        let white = configured.or(backlight.map(|part| part * self.average)).unwrap_or(HDR_REFERENCE);
        OutputColor { primaries: self.primaries, peak: self.peak, white: white.clamp(DARKEST_WHITE, self.peak) }
    }

    fn metadata(&self) -> HdrOutputMetadata {
        HdrOutputMetadata::pq(self.primaries, self.peak, self.average, self.darkest)
    }
}

/// The connector's EDID blob, read as `smithay_drm_extras::display_info::for_connector` reads it.
fn edid(device: &impl ControlDevice, connector: connector::Handle) -> Option<Vec<u8>> {
    let props = device.get_properties(connector).ok()?;
    let (info, value) = props
        .into_iter()
        .filter_map(|(handle, value)| Some((device.get_property(handle).ok()?, value)))
        .find(|(info, _)| info.name().to_str() == Ok("EDID"))?;
    let blob = info.value_type().convert_value(value).as_blob()?;
    device.get_property_blob(blob).ok()
}

/// libdisplay-info's reading of an EDID, asked straight through its C API: libdisplay-info-rs
/// 0.4 leaves its HDR queries out for libdisplay-info 0.4, which still has them.
struct EdidInfo(NonNull<ffi::di_info>);

impl EdidInfo {
    fn parse(edid: &[u8]) -> Option<EdidInfo> {
        // SAFETY: the pointer and length are one valid slice; the di_info returned (NULL when the
        // EDID can't be read) is ours, destroyed on drop.
        NonNull::new(unsafe { ffi::di_info_parse_edid(edid.as_ptr().cast(), edid.len()) }).map(EdidInfo)
    }

    /// The HDR static metadata, the signal colorimetries taken besides the default one and the
    /// default one's primaries.
    fn hdr(&self) -> (ffi::di_hdr_static_metadata, ffi::di_supported_signal_colorimetry, ffi::di_color_primaries) {
        let info = self.0.as_ptr();
        // SAFETY: `info` is alive; none of these returns NULL, and what they point at lives as
        // long as `info`, copied out here.
        unsafe {
            (
                *ffi::di_info_get_hdr_static_metadata(info),
                *ffi::di_info_get_supported_signal_colorimetry(info),
                *ffi::di_info_get_default_color_primaries(info),
            )
        }
    }
}

impl Drop for EdidInfo {
    fn drop(&mut self) {
        // SAFETY: made by di_info_parse_edid, destroyed once.
        unsafe { ffi::di_info_destroy(self.0.as_ptr()) }
    }
}

/// A laptop panel's brightness, read again for each frame drawn in HDR. Only `brightness` (what
/// was set, from the driver's memory): `actual_brightness` asks the panel.
#[derive(Debug)]
pub struct Backlight {
    file: File,
    max: f64,
}

impl Backlight {
    /// The first one there is, as `ui::media` takes it.
    pub fn open(root: &Path) -> Option<Backlight> {
        let mut devices: Vec<_> = std::fs::read_dir(root).ok()?.flatten().map(|e| e.path()).collect();
        devices.sort();
        devices.into_iter().find_map(|dir| {
            let max: f64 = std::fs::read_to_string(dir.join("max_brightness")).ok()?.trim().parse().ok()?;
            let file = File::open(dir.join("brightness")).ok()?;
            (max > 0.0).then_some(Backlight { file, max })
        })
    }

    /// 0 to 1.
    pub fn read(&self) -> Option<f64> {
        let mut text = [0u8; 16];
        let n = self.file.read_at(&mut text, 0).ok()?;
        let now: f64 = std::str::from_utf8(&text[..n]).ok()?.trim().parse().ok()?;
        Some((now / self.max).clamp(0.0, 1.0))
    }
}

/// Whether a connector is a laptop's own panel, which the backlight is.
pub fn is_internal(connector: &str) -> bool {
    ["eDP-", "LVDS-", "DSI-"].iter().any(|kind| connector.starts_with(kind))
}

/// All there is to one output's HDR but the driver's part.
#[derive(Debug)]
pub struct OutputHdr {
    pub policy: HdrPolicy,
    pub display: Option<HdrDisplay>,
    backlight: Option<Backlight>,
    /// `[[output]] sdr_white`.
    configured: Option<f64>,
    pub scene: HdrScene,
    /// When a redraw is due to let on-demand HDR go.
    wake: Option<Instant>,
}

impl OutputHdr {
    pub fn new(config: Option<&OutputConfig>, support: HdrSupport, display: Option<HdrDisplay>, backlight: Option<Backlight>) -> OutputHdr {
        OutputHdr {
            policy: HdrPolicy::new(config.and_then(|c| c.hdr).unwrap_or_default(), support),
            display,
            backlight,
            configured: config.and_then(|c| c.sdr_white),
            scene: HdrScene::default(),
            wake: None,
        }
    }

    pub fn configure(&mut self, config: &OutputConfig) {
        self.policy.set(config.hdr.unwrap_or_default());
        self.configured = config.sdr_white;
    }

    /// What it shows (or would) now, by the backlight as it is now.
    pub fn color(&self) -> Option<OutputColor> {
        let backlight = || self.backlight.as_ref().and_then(Backlight::read);
        self.display.map(|d| d.color(self.configured, if self.configured.is_some() { None } else { backlight() }))
    }

    pub fn info(&self) -> HdrInfo {
        HdrInfo::new(&self.policy, self.color())
    }

    pub fn summary(&self) -> HdrSummary {
        let policy = &self.policy;
        HdrSummary {
            support: policy.support,
            failed: policy.failed,
            effective: policy.effective(),
            available: policy.available(),
            enabled: policy.enabled,
            display: self.display,
        }
    }

    /// What surfaces on it are converted to this frame: its scene, with room above SDR white
    /// while it's in HDR (`hdr`: `color()` then). Monitors that say nothing about their colours
    /// are taken as sRGB.
    pub fn target(&self, hdr: Option<&OutputColor>) -> crate::color::ColorTarget {
        let primaries = self.display.map_or(Primaries::SRGB, |d| d.primaries);
        crate::color::ColorTarget { primaries, headroom: hdr.map_or(1.0, OutputColor::headroom) }
    }

    /// When to draw again so that on-demand HDR goes off though nothing changes (`None`: no
    /// need, or a redraw is due already).
    pub fn wake_in(&mut self, now: Instant) -> Option<Duration> {
        let left = self.policy.held_for(now)?;
        if self.wake.is_some_and(|at| at > now) {
            return None;
        }
        // A little late, so that it's over by then.
        let left = left + Duration::from_millis(20);
        self.wake = Some(now + left);
        Some(left)
    }
}

// ---------------------------------------------------------------- the driver

/// The properties that switch a connector to HDR and back.
#[derive(Debug, Clone)]
pub struct HdrProps {
    connector: connector::Handle,
    crtc: crtc::Handle,
    metadata: property::Handle,
    colorspace: property::Handle,
    /// `Colorspace`'s values for the monitor's own and for BT.2020.
    default: u64,
    bt2020: u64,
    /// `max bpc`: the property, what it was, and what 10 bits need.
    bpc: Option<(property::Handle, u64, u64)>,
    /// The CRTC's gamma table, out of the way in HDR (the last pass applies it).
    gamma: Option<property::Handle>,
}

impl HdrProps {
    /// `None` when the driver doesn't have them.
    pub fn find(device: &impl ControlDevice, connector: connector::Handle, crtc: crtc::Handle) -> Option<HdrProps> {
        let (mut metadata, mut colorspace, mut bpc, mut gamma) = (None, None, None, None);
        for (handle, value) in device.get_properties(connector).ok()? {
            let Ok(info) = device.get_property(handle) else { continue };
            match (info.name().to_str(), info.value_type()) {
                (Ok("HDR_OUTPUT_METADATA"), _) => metadata = Some(handle),
                (Ok("Colorspace"), ValueType::Enum(values)) => {
                    let (raw, named) = values.values();
                    let find = |name: &str| raw.iter().zip(named).find(|(_, v)| v.name().to_str() == Ok(name)).map(|(raw, _)| *raw);
                    if let (Some(default), Some(bt2020)) = (find("Default"), find("BT2020_RGB")) {
                        colorspace = Some((handle, default, bt2020));
                    }
                }
                (Ok("max bpc"), ValueType::UnsignedRange(_, max)) => {
                    // A link held to 8 bits can't carry it.
                    if max < 10 {
                        return None;
                    }
                    bpc = Some((handle, value, value.max(10)));
                }
                _ => (),
            }
        }
        for (handle, _) in device.get_properties(crtc).ok()? {
            if device.get_property(handle).is_ok_and(|info| info.name().to_str() == Ok("GAMMA_LUT")) {
                gamma = Some(handle);
            }
        }
        let (colorspace, default, bt2020) = colorspace?;
        Some(HdrProps { connector, crtc, metadata: metadata?, colorspace, default, bt2020, bpc, gamma })
    }

    /// Whether the connector is as it should be without HDR (another compositor, or a crash,
    /// may have left it on).
    pub fn is_sdr(&self, device: &impl ControlDevice) -> bool {
        let Ok(values) = device.get_properties(self.connector) else { return true };
        values.into_iter().all(|(handle, value)| {
            (handle != self.metadata || value == 0) && (handle != self.colorspace || value == self.default)
        })
    }

    /// Whether the driver would take it, without doing it.
    pub fn test(&self, device: &impl ControlDevice, display: &HdrDisplay) -> io::Result<()> {
        self.commit(device, Some(display), AtomicCommitFlags::TEST_ONLY)
    }

    /// Tells the monitor it gets PQ in BT.2020, or (`None`) the usual again. Waits for the
    /// modeset that takes.
    pub fn set(&self, device: &impl ControlDevice, display: Option<&HdrDisplay>) -> io::Result<()> {
        self.commit(device, display, AtomicCommitFlags::empty())
    }

    fn commit(&self, device: &impl ControlDevice, display: Option<&HdrDisplay>, flags: AtomicCommitFlags) -> io::Result<()> {
        let blob: u64 = match display {
            Some(display) => device.create_property_blob(&display.metadata())?.into(),
            None => 0,
        };
        let mut req = AtomicModeReq::new();
        let connector = self.connector.into();
        req.add_raw_property(connector, self.metadata, blob);
        req.add_raw_property(connector, self.colorspace, if display.is_some() { self.bt2020 } else { self.default });
        if let Some((bpc, before, ten)) = self.bpc {
            req.add_raw_property(connector, bpc, if display.is_some() { ten } else { before });
        }
        if let Some(gamma) = self.gamma.filter(|_| display.is_some()) {
            req.add_raw_property(self.crtc.into(), gamma, 0);
        }
        let result = device.atomic_commit(AtomicCommitFlags::ALLOW_MODESET | flags, req);
        if blob != 0 {
            // The connector's state holds on to it.
            let _ = device.destroy_property_blob(blob);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANEL: HdrDisplay = HdrDisplay { primaries: Primaries::DISPLAY_P3, peak: 1107.0, average: 496.7, darkest: 0.0005 };

    #[test]
    fn on_demand_holds_on_a_while() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut p = HdrPolicy::new(HdrSetting::OnDemand, HdrSupport::Supported);
        assert!(p.available());
        assert_eq!(p.decide(false, true, t0), None, "off on the desktop");
        assert_eq!(p.decide(true, true, t0), Some(true), "on at once for an HDR video");
        p.enabled = true;
        assert_eq!(p.held_for(t0), None, "wanted, not held");
        assert_eq!(p.decide(false, true, at(100)), None);
        assert_eq!(p.held_for(at(1100)), Some(OFF_AFTER - Duration::from_secs(1)));
        assert_eq!(p.decide(true, true, at(2000)), None, "wanted again meanwhile");
        assert_eq!(p.held_for(at(2000)), None);
        assert_eq!(p.decide(false, true, at(3000)), None);
        assert_eq!(p.decide(false, true, at(6900)), None);
        assert_eq!(p.decide(false, true, at(7000)), Some(false));
        p.enabled = false;
        assert_eq!(p.held_for(at(7000)), None);
    }

    #[test]
    fn by_hand_over_the_setting() {
        let t0 = Instant::now();
        let mut p = HdrPolicy::new(HdrSetting::Off, HdrSupport::Supported);
        assert!(!p.available());
        assert_eq!(p.decide(true, true, t0), None, "off is off");
        p.by_hand(Some(None));
        assert_eq!((p.manual, p.decide(false, true, t0)), (Some(true), Some(true)), "toggled on");
        p.enabled = true;
        p.by_hand(Some(None));
        assert_eq!((p.manual, p.decide(true, true, t0)), (Some(false), Some(false)), "and off");
        p.by_hand(Some(Some(true)));
        assert_eq!(p.decide(false, true, t0), None, "on already");
        p.by_hand(None);
        assert_eq!((p.manual, p.decide(false, true, t0)), (None, Some(false)), "back to the setting");
    }

    #[test]
    fn not_where_it_cannot_be() {
        let t0 = Instant::now();
        for support in [HdrSupport::Monitor, HdrSupport::Driver] {
            let mut p = HdrPolicy::new(HdrSetting::On, support);
            assert_eq!(p.decide(true, true, t0), None, "{support:?}");
            assert!(!p.available());
        }
        let mut p = HdrPolicy::new(HdrSetting::On, HdrSupport::Supported);
        assert_eq!(p.decide(true, false, t0), None, "not on an inverted monitor");
        p.enabled = true;
        assert_eq!(p.decide(true, false, t0), Some(false), "off at once as it inverts");
        p.enabled = false;
        p.failed = true;
        assert_eq!(p.decide(true, true, t0), None, "a failure sticks");
        p.set(HdrSetting::OnDemand);
        assert_eq!(p.decide(true, true, t0), Some(true), "until something else is asked for");
    }

    #[test]
    fn white_follows_the_backlight() {
        // The laptop: 149 of 496, in cd/m² by its driver.
        let white = |configured, backlight| PANEL.color(configured, backlight).white;
        assert!((white(None, Some(149.0 / 496.0)) - 149.2).abs() < 0.1);
        assert_eq!(white(Some(250.0), Some(0.3)), 250.0);
        assert_eq!(white(None, None), HDR_REFERENCE);
        assert_eq!(white(None, Some(0.0)), DARKEST_WHITE);
        assert_eq!(white(Some(5000.0), None), 1107.0);
        // Nothing said about its brightness.
        let vague = HdrDisplay::new(Primaries::SRGB, 0.0, 0.0, 0.0);
        assert_eq!((vague.peak, vague.average), (PEAK, PEAK));
    }

    #[test]
    fn reads_a_backlight() {
        let root = std::env::temp_dir().join(format!("rini-backlight-{}", std::process::id()));
        let dir = root.join("intel_backlight");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("max_brightness"), "496\n").unwrap();
        std::fs::write(dir.join("brightness"), "124\n").unwrap();
        let backlight = Backlight::open(&root).unwrap();
        assert_eq!(backlight.read(), Some(0.25));
        // Read again, not remembered.
        std::fs::write(dir.join("brightness"), "496\n").unwrap();
        assert_eq!(backlight.read(), Some(1.0));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(Backlight::open(&root).is_none());
        assert!(is_internal("eDP-1") && !is_internal("DP-1") && !is_internal("HDMI-A-1"));
    }

    /// Reads what each connected monitor says and what its connector has; changes nothing.
    #[test]
    #[ignore = "needs a monitor"]
    fn monitors_here() {
        use std::os::fd::{AsFd, BorrowedFd};
        struct Card(File);
        impl AsFd for Card {
            fn as_fd(&self) -> BorrowedFd<'_> {
                self.0.as_fd()
            }
        }
        impl smithay::reexports::drm::Device for Card {}
        impl ControlDevice for Card {}
        for n in 0..4 {
            let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(format!("/dev/dri/card{n}")) else { continue };
            let card = Card(file);
            let Ok(resources) = card.resource_handles() else { continue };
            for handle in resources.connectors() {
                let Ok(info) = card.get_connector(*handle, false) else { continue };
                if info.state() != connector::State::Connected {
                    continue;
                }
                let display = HdrDisplay::for_connector(&card, *handle);
                let props = HdrProps::find(&card, *handle, resources.crtcs()[0]);
                println!("{}-{}: {display:?}\n  {props:?}", info.interface().as_str(), info.interface_id());
                println!("  as without HDR: {:?}", props.map(|p| p.is_sdr(&card)));
                let backlight = Backlight::open(Path::new("/sys/class/backlight")).and_then(|b| b.read());
                println!("  {:?}", display.map(|d| d.color(None, backlight)));
            }
        }
    }
}
