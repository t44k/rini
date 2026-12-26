pub mod demand;
pub mod hdr;
pub mod headless;
pub mod udev;
pub mod vrr;
pub mod winit;

use std::time::Duration;

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::input::keyboard::LedState;
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::state::Rini;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderResult {
    /// A frame went to KMS; a vblank event will follow.
    Submitted,
    /// Rendered (or nothing changed) but no vblank event will follow.
    NotSubmitted,
    /// Couldn't render (inactive session, error).
    Skipped,
}

pub enum Backend {
    Winit(winit::WinitBackend),
    Headless(headless::HeadlessBackend),
    Udev(udev::UdevBackend),
}

impl Backend {
    pub fn seat_name(&self) -> String {
        match self {
            Backend::Winit(_) => "winit".into(),
            Backend::Headless(_) => "headless".into(),
            Backend::Udev(udev) => udev.seat_name(),
        }
    }

    /// An output's variable refresh rate (only real monitors have one).
    pub fn vrr_info(&self, output: &smithay::output::Output) -> Option<serde_json::Value> {
        match self {
            Backend::Udev(udev) => udev.vrr_info(output),
            _ => None,
        }
    }

    /// An output's HDR: what it can do, what's asked for and what it is (`None`: it has none).
    pub fn hdr_info(&self, output: &Output) -> Option<hdr::HdrInfo> {
        match self {
            Backend::Udev(udev) => udev.hdr_info(output),
            Backend::Headless(headless) => headless.hdr_info(output),
            Backend::Winit(_) => None,
        }
    }

    /// An output's HDR without reading its brightness: for every pass of the event loop.
    pub fn hdr_summary(&self, output: &Output) -> Option<hdr::HdrSummary> {
        match self {
            Backend::Udev(udev) => udev.hdr_summary(output),
            Backend::Headless(headless) => headless.hdr_summary(output),
            Backend::Winit(_) => None,
        }
    }

    /// Whether an output is in HDR now.
    pub fn hdr_enabled(&self, output: &Output) -> bool {
        self.hdr_info(output).is_some_and(|i| i.enabled)
    }

    /// HDR by hand on an output: on, off, the other way from now, or (`None`) back to its
    /// setting. It switches with the next frame.
    pub fn hdr_by_hand(&mut self, output: &Output, cmd: Option<Option<bool>>) -> anyhow::Result<()> {
        let hdr = match self {
            Backend::Udev(udev) => udev.hdr_mut(output),
            Backend::Headless(headless) => headless.hdr_mut(output),
            Backend::Winit(_) => None,
        };
        let hdr = hdr.ok_or_else(|| anyhow::anyhow!("{} can't be switched to HDR", output.name()))?;
        if hdr.policy.support != hdr::HdrSupport::Supported {
            anyhow::bail!("{} can't show HDR ({})", output.name(), hdr.policy.support.name());
        }
        hdr.policy.by_hand(cmd);
        Ok(())
    }

    /// Leaves the monitors as they're expected to be without rini (it quits).
    pub fn shutdown(&mut self) {
        if let Backend::Udev(udev) = self {
            udev.leave_hdr();
        }
    }

    pub fn has_relative_motion(&self) -> bool {
        matches!(self, Backend::Udev(_))
    }

    pub fn is_active(&self) -> bool {
        match self {
            Backend::Winit(_) | Backend::Headless(_) => true,
            Backend::Udev(udev) => udev.is_active(),
        }
    }

    pub fn render(&mut self, lb: &mut Rini, output: &Output, target: Duration) -> RenderResult {
        match self {
            Backend::Winit(winit) => winit.render(lb, output, target),
            Backend::Headless(headless) => headless.render(lb, output, target),
            Backend::Udev(udev) => udev.render(lb, output, target),
        }
    }

    pub fn renderer(&mut self) -> Option<&mut GlesRenderer> {
        match self {
            Backend::Winit(winit) => Some(winit.renderer()),
            Backend::Headless(headless) => Some(headless.renderer()),
            Backend::Udev(udev) => udev.renderer(),
        }
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        use smithay::backend::renderer::ImportDma;
        match self.renderer() {
            Some(renderer) => renderer.import_dmabuf(dmabuf, None).is_ok(),
            None => false,
        }
    }

    pub fn early_import(&mut self, surface: &WlSurface) {
        if let Backend::Udev(udev) = self {
            udev.early_import(surface);
        }
    }

    pub fn update_led_state(&mut self, led_state: LedState) {
        if let Backend::Udev(udev) = self {
            udev.update_led_state(led_state);
        }
    }

    /// Returns whether an output left HDR for it (see `UdevBackend::change_vt`).
    pub fn change_vt(&mut self, vt: i32) -> bool {
        match self {
            Backend::Udev(udev) => udev.change_vt(vt),
            _ => false,
        }
    }

    pub fn set_monitors_active(&mut self, active: bool) {
        if let Backend::Udev(udev) = self {
            udev.set_monitors_active(active);
        }
    }

    /// Turns one output off (the next render turns it back on).
    pub fn set_output_power(&mut self, output: &Output, on: bool) {
        if let Backend::Udev(udev) = self {
            udev.set_output_power(output, on);
        }
    }

    pub fn config_changed(&mut self, lb: &mut Rini) {
        match self {
            Backend::Udev(udev) => udev.config_changed(lb),
            Backend::Headless(headless) => headless.configure(&lb.config),
            Backend::Winit(_) => (),
        }
    }

    /// The input settings changed: libinput's devices get them (nested sessions have none).
    pub fn input_changed(&mut self, config: &crate::config::Config) {
        if let Backend::Udev(udev) = self {
            udev.input_changed(config);
        }
    }

    pub fn gamma_size(&self, output: &Output) -> Option<u32> {
        match self {
            Backend::Udev(udev) => udev.gamma_size(output),
            _ => None,
        }
    }

    pub fn set_gamma(&mut self, output: &Output, ramp: Option<&[u16]>) -> anyhow::Result<()> {
        match self {
            Backend::Udev(udev) => udev.set_gamma(output, ramp),
            _ => anyhow::bail!("gamma needs the DRM backend"),
        }
    }

    /// Sunlight mode: the output's gamma table on backwards, or forwards again.
    pub fn set_gamma_inverted(&mut self, output: &Output, inverted: bool) -> anyhow::Result<()> {
        match self {
            Backend::Udev(udev) => udev.set_gamma_inverted(output, inverted),
            _ => anyhow::bail!("gamma needs the DRM backend"),
        }
    }

    /// Whether the output's gamma table is on backwards (`None`: it has none).
    pub fn gamma_inverted(&self, output: &Output) -> Option<bool> {
        match self {
            Backend::Udev(udev) => udev.gamma_inverted(output),
            _ => None,
        }
    }

    /// Modes an output supports, and the preferred one.
    pub fn output_modes(&self, output: &Output) -> (Vec<smithay::output::Mode>, Option<smithay::output::Mode>) {
        match self {
            Backend::Udev(udev) => udev.output_modes(output),
            _ => {
                let current = output.current_mode();
                (current.into_iter().collect(), output.preferred_mode())
            }
        }
    }

    pub fn set_output_mode(&mut self, output: &Output, mode: smithay::output::Mode) -> anyhow::Result<()> {
        match self {
            Backend::Udev(udev) => udev.set_output_mode(output, mode),
            _ => anyhow::bail!("mode changes need the DRM backend"),
        }
    }

    pub fn is_nested(&self) -> bool {
        matches!(self, Backend::Winit(_) | Backend::Headless(_))
    }
}
