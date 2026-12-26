//! Headless backend: renders offscreen on the GPU's render node. For automated testing; look
//! at it with `grim` (ext-image-copy-capture) and drive it with `rini msg`.
//!
//! `RINI_HEADLESS_SIZE=WxH` (physical, default 2880x1800) and `RINI_HEADLESS_SCALE`
//! (default 1.666667) shape the virtual output. `RINI_HEADLESS_HDR=<cd/m²>` makes it a monitor
//! that can do HDR that bright (BT.2020, white by `[[output]] sdr_white` or at 203); its picture
//! then goes to a 10-bit texture as it would to the screen. `RINI_HEADLESS_DUMP=<file>` writes
//! that out after each frame that changed: width, height (u32), then RGB10A2 pixels.

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::RenderElementStates;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::{Bind, Color32F, ExportMem, ImportDma, ImportMemWl, Offscreen};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::utils::{DeviceFd, Rectangle, Size, Transform};
use smithay::wayland::dmabuf::DmabufFeedbackBuilder;
use smithay::wayland::presentation::Refresh;
use tracing::{info, warn};

use super::RenderResult;
use super::hdr::{HdrDisplay, HdrInfo, HdrSupport, OutputHdr};
use crate::color::Primaries;
use crate::config::Config;
use crate::render::OutputElements;
use crate::state::{Rini, State};

const REFRESH_MHZ: i32 = 60_000;

pub struct HeadlessBackend {
    renderer: GlesRenderer,
    node: DrmNode,
    output: Output,
    damage_tracker: OutputDamageTracker,
    texture: GlesTexture,
    first_frame: bool,
    /// The render node, for explicit sync.
    device: DrmDeviceFd,
    hdr: OutputHdr,
    /// What a screen in HDR would get, and what keeps track of it.
    hdr_screen: Option<(GlesTexture, OutputDamageTracker)>,
    dump: Option<PathBuf>,
}

impl HeadlessBackend {
    pub fn new() -> anyhow::Result<HeadlessBackend> {
        let path = std::env::var("RINI_RENDER_NODE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        let node = DrmNode::from_file(&file)?;
        let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
        let device = fd.clone();
        let gbm = GbmDevice::new(fd)?;
        let display = unsafe { EGLDisplay::new(gbm)? };
        let context = EGLContext::new(&display)?;
        let mut renderer = unsafe { GlesRenderer::new(context)? };

        let size = std::env::var("RINI_HEADLESS_SIZE")
            .ok()
            .and_then(|s| {
                let (w, h) = s.split_once('x')?;
                Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?))
            })
            .unwrap_or((2880, 1800));
        let scale = std::env::var("RINI_HEADLESS_SCALE")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(1.666667);
        let output = Output::new(
            "HEADLESS-1".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "rini".into(),
                model: "headless".into(),
                serial_number: "0".into(),
            },
        );
        let mode = Mode { size: size.into(), refresh: REFRESH_MHZ };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Fractional(scale)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let texture = Offscreen::<GlesTexture>::create_buffer(&mut renderer, Fourcc::Abgr8888, Size::from(size))?;
        let damage_tracker = OutputDamageTracker::from_output(&output);
        info!(?size, scale, %path, "headless backend");
        let peak = std::env::var("RINI_HEADLESS_HDR").ok().and_then(|s| s.parse::<f64>().ok());
        let display = peak.map(|peak| HdrDisplay::new(Primaries::BT2020, peak, 0.0, 0.0));
        let support = if display.is_some() { HdrSupport::Supported } else { HdrSupport::Monitor };
        let hdr = OutputHdr::new(None, support, display, None);
        let dump = std::env::var_os("RINI_HEADLESS_DUMP").map(PathBuf::from);
        Ok(HeadlessBackend { renderer, node, output, damage_tracker, texture, first_frame: true, device, hdr, hdr_screen: None, dump })
    }

    pub fn hdr_info(&self, output: &Output) -> Option<HdrInfo> {
        (output == &self.output).then(|| self.hdr.info())
    }

    pub fn hdr_summary(&self, output: &Output) -> Option<super::hdr::HdrSummary> {
        (output == &self.output).then(|| self.hdr.summary())
    }

    pub fn hdr_mut(&mut self, output: &Output) -> Option<&mut OutputHdr> {
        (output == &self.output).then_some(&mut self.hdr)
    }

    pub fn configure(&mut self, config: &Config) {
        let description = super::udev::output_description(&self.output);
        if let Some(config) = config.output_config(&self.output.name(), &description) {
            self.hdr.configure(config);
        }
    }

    /// The last pass, to a texture a 10-bit screen would show. Returns whether anything changed
    /// and what became of `elements`.
    fn render_hdr(&mut self, elements: &[OutputElements], clear: [f32; 4]) -> anyhow::Result<(bool, RenderElementStates)> {
        let color = self.hdr.color().context("no HDR")?;
        let (element, states) = self.hdr.scene.draw(&mut self.renderer, &self.output, elements, clear, color, None)?;
        let size = self.output.current_mode().context("no mode")?.size;
        let buffer = Size::from((size.w, size.h));
        let (texture, tracker, age) = match &mut self.hdr_screen {
            Some((texture, tracker)) => (texture, tracker, 1),
            None => {
                let texture = Offscreen::<GlesTexture>::create_buffer(&mut self.renderer, Fourcc::Abgr2101010, buffer)?;
                let (texture, tracker) = self.hdr_screen.insert((texture, OutputDamageTracker::from_output(&self.output)));
                (texture, tracker, 0)
            }
        };
        let mut target = self.renderer.bind(texture)?;
        let result = tracker
            .render_output(&mut self.renderer, &mut target, age, &[element], Color32F::BLACK)
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        let changed = result.damage.is_some();
        if let Some(path) = self.dump.as_ref().filter(|_| changed) {
            let mapping = self.renderer.copy_framebuffer(&target, Rectangle::from_size(buffer), Fourcc::Abgr2101010)?;
            let pixels = self.renderer.map_texture(&mapping)?;
            let mut out = Vec::with_capacity(pixels.len() + 8);
            out.extend_from_slice(&(size.w as u32).to_le_bytes());
            out.extend_from_slice(&(size.h as u32).to_le_bytes());
            out.extend_from_slice(pixels);
            std::fs::write(path, out).with_context(|| format!("writing {}", path.display()))?;
        }
        Ok((changed, states))
    }

    pub fn renderer(&mut self) -> &mut GlesRenderer {
        &mut self.renderer
    }

    pub fn render(&mut self, lb: &mut Rini, output: &Output, target_time: Duration) -> RenderResult {
        if output != &self.output {
            return RenderResult::Skipped;
        }
        let now = Instant::now();
        if let Some(on) = self.hdr.policy.decide(lb.hdr_wanted(output), true, now) {
            info!("{}: HDR {}", output.name(), if on { "on" } else { "off" });
            self.hdr.policy.enabled = on;
            self.hdr.scene.clear();
            self.hdr_screen = None;
            self.first_frame = true;
        }
        if let Some(after) = self.hdr.wake_in(now) {
            lb.redraw_after(output, after);
        }
        let hdr_color = if self.hdr.policy.enabled { self.hdr.color() } else { None };
        if let Some(os) = lb.output_state_mut(output) {
            os.color = self.hdr.target(hdr_color.as_ref());
        }
        let elements = lb.output_elements(&mut self.renderer, output);
        let clear = lb.config.decoration.background.premultiplied();
        if self.hdr.policy.enabled {
            let result = self.render_hdr(&elements, clear);
            lb.capture_after_render(&mut self.renderer, output, &elements, target_time);
            return match result {
                Ok((changed, states)) => {
                    presented(lb, output, &states, changed, target_time);
                    RenderResult::NotSubmitted
                }
                Err(err) => {
                    warn!("headless HDR render failed: {err:#}");
                    RenderResult::Skipped
                }
            };
        }
        let age = if self.first_frame { 0 } else { 1 };
        let result = match self.renderer.bind(&mut self.texture) {
            Ok(mut target) => self.damage_tracker.render_output(&mut self.renderer, &mut target, age, &elements, clear),
            Err(err) => {
                warn!("headless bind failed: {err:?}");
                return RenderResult::Skipped;
            }
        };
        lb.capture_after_render(&mut self.renderer, output, &elements, target_time);
        match result {
            Ok(result) => {
                self.first_frame = false;
                presented(lb, output, &result.states, result.damage.is_some(), target_time);
                RenderResult::NotSubmitted
            }
            Err(err) => {
                warn!("headless render failed: {err:?}");
                RenderResult::Skipped
            }
        }
    }
}

/// A frame rendered is a frame shown.
fn presented(lb: &mut Rini, output: &Output, states: &RenderElementStates, changed: bool, target_time: Duration) {
    lb.update_primary_scanout_output(output, states);
    if changed {
        let mut feedback = lb.take_presentation_feedback(output, states);
        feedback.presented::<_, smithay::utils::Monotonic>(
            target_time,
            Refresh::fixed(Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64)),
            0,
            wp_presentation_feedback::Kind::empty(),
        );
    }
}

pub fn finish_init(state: &mut State) -> anyhow::Result<()> {
    let crate::backend::Backend::Headless(backend) = &mut state.backend else {
        unreachable!();
    };
    let output = backend.output.clone();
    let node = backend.node;
    let lb = &mut state.rini;
    backend.configure(&lb.config);
    let _global = output.create_global::<State>(&lb.display_handle);
    let renderer = &mut backend.renderer;
    lb.shm_state.update_formats(renderer.shm_formats());
    let formats = renderer.dmabuf_formats();
    let feedback = DmabufFeedbackBuilder::new(node.dev_id(), formats).build()?;
    lb.dmabuf_state.create_global_with_default_feedback::<State>(&lb.display_handle, &feedback);
    lb.capture.dmabuf = Some(crate::capture::dmabuf_constraints(renderer, node));
    lb.enable_explicit_sync(backend.device.clone());
    lb.add_output(output, Some(Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64)));
    Ok(())
}
