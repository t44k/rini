//! The last pass for an output in HDR. The scene is drawn as it always is, in the monitor's own
//! primaries and gamma 2.2, but into a half-float texture where highlights can go past SDR
//! white; one element then shows that texture turned into PQ and BT.2020. Elements and shaders
//! don't have to know about HDR, and SDR colours look the same in and out of it.

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, RenderElementStates, UnderlyingStorage};
use smithay::backend::renderer::gles::{
    GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformValue, ffi,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageBag, DamageSet, DamageSnapshot, OpaqueRegions};
use smithay::backend::renderer::{Bind, Color32F, ImportMem, Offscreen, Texture};
use smithay::output::Output;
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform};

use super::OutputElements;
use super::shaders::Shaders;
use crate::color::{self, OutputColor, PQ_PEAK, Primaries};

/// How many frames back the scene's damage is kept: as many as the screen has buffers.
const DAMAGE_FRAMES: usize = 4;

/// An output's scene in HDR, kept from frame to frame (only what changed is drawn again).
#[derive(Debug)]
pub struct HdrScene {
    id: Id,
    damage: DamageBag<i32, Physical>,
    drawn: Option<Drawn>,
}

#[derive(Debug)]
struct Drawn {
    /// Half-float, 8 bytes a pixel.
    texture: GlesTexture,
    tracker: OutputDamageTracker,
    size: Size<i32, Physical>,
    scale: f64,
    /// Nothing is in the texture yet.
    empty: bool,
    color: OutputColor,
    /// The gamma table (night light's, a client's) as it was given, and as a texture.
    ramp: Option<(Vec<u16>, Ramp)>,
}

#[derive(Debug, Clone)]
struct Ramp {
    texture: GlesTexture,
    entries: f32,
    /// What it does to white: highlights above it go along.
    top: [f32; 3],
}

impl Default for HdrScene {
    fn default() -> Self {
        HdrScene { id: Id::new(), damage: DamageBag::new(DAMAGE_FRAMES), drawn: None }
    }
}

impl HdrScene {
    /// Lets go of the texture (HDR went off).
    pub fn clear(&mut self) {
        *self = HdrScene::default();
    }

    /// Draws what changed of `elements` into the scene; returns the element that shows it, for
    /// the screen, and what became of each of `elements`. `ramp` is the gamma table the CRTC
    /// would have had (red, then green, then blue).
    pub fn draw(
        &mut self,
        renderer: &mut GlesRenderer,
        output: &Output,
        elements: &[OutputElements],
        clear: impl Into<Color32F>,
        color: OutputColor,
        ramp: Option<&[u16]>,
    ) -> anyhow::Result<(HdrElement, RenderElementStates)> {
        let shaders = Shaders::get(renderer).ok_or_else(|| anyhow::anyhow!("no shaders"))?;
        // As the desktop is turned: the screen's own rotation is applied with the last pass.
        let mode = output.current_mode().ok_or_else(|| anyhow::anyhow!("no mode"))?;
        let size = output.current_transform().transform_size(mode.size);
        let scale = output.current_scale().fractional_scale();

        if self.drawn.as_ref().is_none_or(|d| d.size != size || d.scale != scale) {
            let texture = Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr16161616f, Size::from((size.w, size.h)))?;
            let tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
            self.damage.reset();
            self.drawn = Some(Drawn { texture, tracker, size, scale, empty: true, color, ramp: None });
        }
        let drawn = self.drawn.as_mut().expect("made above");

        let age = if drawn.empty { 0 } else { 1 };
        let states = {
            let mut target = renderer.bind(&mut drawn.texture)?;
            let result = drawn
                .tracker
                .render_output(renderer, &mut target, age, elements, clear)
                .map_err(|err| anyhow::anyhow!("{err:?}"))?;
            if let Some(damage) = result.damage {
                self.damage.add(damage.iter().copied());
            }
            result.states
        };
        drawn.empty = false;

        // The brightness or the gamma table changed: the same scene comes out different.
        let ramp_changed = drawn.ramp.as_ref().map(|(table, _)| table.as_slice()) != ramp;
        if ramp_changed {
            drawn.ramp = ramp.map(|table| Ok::<_, GlesError>((table.to_vec(), Ramp::upload(renderer, table)?))).transpose()?;
        }
        if ramp_changed || drawn.color != color {
            drawn.color = color;
            self.damage.add([Rectangle::from_size(size)]);
        }

        let element = HdrElement {
            id: self.id.clone(),
            texture: drawn.texture.clone(),
            size,
            damage: self.damage.snapshot(),
            program: shaders.hdr_output.clone(),
            color,
            ramp: drawn.ramp.as_ref().map(|(_, ramp)| ramp.clone()),
        };
        Ok((element, states))
    }
}

impl Ramp {
    fn upload(renderer: &mut GlesRenderer, table: &[u16]) -> Result<Ramp, GlesError> {
        let entries = table.len() / 3;
        let value = |channel: usize, i: usize| f32::from(table[channel * entries + i]) / 65535.0;
        let mut texels = Vec::with_capacity(entries * 8);
        for i in 0..entries {
            for v in [value(0, i), value(1, i), value(2, i), 1.0] {
                texels.extend_from_slice(&half(v).to_ne_bytes());
            }
        }
        let texture = renderer.import_memory(&texels, Fourcc::Abgr16161616f, Size::from((entries as i32, 1)), false)?;
        let id = texture.tex_id();
        renderer.with_context(|gl| unsafe {
            gl.BindTexture(ffi::TEXTURE_2D, id);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            gl.BindTexture(ffi::TEXTURE_2D, 0);
        })?;
        Ok(Ramp { texture, entries: entries as f32, top: std::array::from_fn(|c| value(c, entries.saturating_sub(1))) })
    }
}

/// A half-float's bits, for what a gamma table holds (0 to 1).
fn half(v: f32) -> u16 {
    if v < 2f32.powi(-14) {
        // Too small for an exponent of its own.
        return (v.max(0.0) * 2f32.powi(24)).round() as u16;
    }
    let bits = v.to_bits();
    let exponent = (bits >> 23) as i32 - 127 + 15;
    // Rounding up past the mantissa carries into the exponent, as it should.
    (((exponent as u32) << 10) + ((bits & 0x7f_ffff) + 0x1000 >> 13)) as u16
}

/// The scene as it goes to the screen: the only element of a frame in HDR.
#[derive(Debug)]
pub struct HdrElement {
    id: Id,
    texture: GlesTexture,
    size: Size<i32, Physical>,
    damage: DamageSnapshot<i32, Physical>,
    program: GlesTexProgram,
    color: OutputColor,
    ramp: Option<Ramp>,
}

impl Element for HdrElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.damage.current_commit()
    }

    fn location(&self, _scale: Scale<f64>) -> Point<i32, Physical> {
        Point::default()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(self.texture.size().to_f64())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        Rectangle::from_size(self.size)
    }

    fn damage_since(&self, _scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        self.damage.damage_since(commit).unwrap_or_else(|| DamageSet::from_slice(&[Rectangle::from_size(self.size)]))
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::from_slice(&[Rectangle::from_size(self.size)])
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for HdrElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let to_bt2020 = color::to_gl(color::convert(self.color.primaries, Primaries::BT2020));
        let (entries, top) = self.ramp.as_ref().map_or((0.0, [1.0; 3]), |r| (r.entries, r.top));
        let uniforms = [
            Uniform::new("to_bt2020", UniformValue::Matrix3x3 { matrices: vec![to_bt2020], transpose: false }),
            Uniform::new("white", (self.color.white / PQ_PEAK) as f32),
            Uniform::new("peak", (self.color.peak / PQ_PEAK) as f32),
            Uniform::new("ramp", 1i32),
            Uniform::new("ramp_entries", entries),
            Uniform::new("ramp_top", top),
        ];
        let bind = |frame: &mut GlesFrame<'_, '_>, id: u32| {
            frame.with_context(|gl| unsafe {
                gl.ActiveTexture(ffi::TEXTURE1);
                gl.BindTexture(ffi::TEXTURE_2D, id);
                gl.ActiveTexture(ffi::TEXTURE0);
            })
        };
        if let Some(ramp) = &self.ramp {
            bind(frame, ramp.texture.tex_id())?;
        }
        let result = frame.render_texture_from_to(
            &self.texture,
            src,
            dst,
            damage,
            opaque_regions,
            Transform::Normal,
            1.0,
            Some(&self.program),
            &uniforms,
        );
        if self.ramp.is_some() {
            bind(frame, 0)?;
        }
        result
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves() {
        assert_eq!(half(0.0), 0);
        assert_eq!(half(1.0), 0x3c00);
        assert_eq!(half(0.5), 0x3800);
        assert_eq!(half(0.333_251_95), 0x3555);
        // Rounds up into the next exponent.
        assert_eq!(half(0.999_99), 0x3c00);
        // Below the smallest with an exponent.
        assert_eq!(half(2f32.powi(-24)), 1);
        assert_eq!(half(2f32.powi(-14)), 0x0400);
    }

    /// The whole way on a real GPU, for every way a screen can be turned, with and without a
    /// gamma table: what would go to the monitor is what `color` says for the plain picture.
    #[test]
    #[ignore = "needs a GPU"]
    fn the_last_pass_is_the_reference() {
        use crate::color::Primaries;
        use smithay::backend::allocator::gbm::GbmDevice;
        use smithay::backend::egl::{EGLContext, EGLDisplay};
        use smithay::backend::renderer::ExportMem;
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::output::{Mode, PhysicalProperties, Scale as OutputScale, Subpixel};

        let file = std::fs::OpenOptions::new().read(true).write(true).open("/dev/dri/renderD128").unwrap();
        let display = unsafe { EGLDisplay::new(GbmDevice::new(file).unwrap()).unwrap() };
        let mut renderer = unsafe { GlesRenderer::new(EGLContext::new(&display).unwrap()).unwrap() };
        let (w, h) = (64, 32);
        let panel = Primaries { r: [0.6807, 0.3184], g: [0.2197, 0.7246], b: [0.1426, 0.0391], w: [0.3135, 0.3291] };
        let warm: Vec<u16> = crate::night::ramp(1024, [1.0, 0.8, 0.55]);
        // Pictures past white and past the panel's primaries too.
        let colors = [[1.0, 1.0, 1.0], [0.2, 0.5, 0.8], [1.9, 1.7, 1.2], [1.0, -0.2, 0.1], [0.02, 0.01, 0.0]];

        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            let output = Output::new(
                format!("{transform:?}"),
                PhysicalProperties { size: (0, 0).into(), subpixel: Subpixel::Unknown, make: "".into(), model: "".into(), serial_number: "".into() },
            );
            let mode = Mode { size: (w, h).into(), refresh: 60_000 };
            output.change_current_state(Some(mode), Some(transform), Some(OutputScale::Integer(1)), None);
            let mut scene = HdrScene::default();
            let mut shown = OutputDamageTracker::from_output(&output);
            let mut screen: GlesTexture = renderer.create_buffer(Fourcc::Abgr2101010, (w, h).into()).unwrap();
            let squares: Vec<(Id, Rectangle<i32, Physical>, [f32; 3])> = colors
                .iter()
                .enumerate()
                .map(|(i, c)| (Id::new(), Rectangle::new((2 + i as i32 * 5, 3 + i as i32 * 4).into(), (4, 7).into()), *c))
                .collect();
            // Night light on, then off, then a square gone and the brightness turned down.
            for (frame, ramp, white, count) in [(0, Some(&warm), 149.0, 5), (1, None, 149.0, 5), (2, None, 60.0, 4)] {
                let color = OutputColor { primaries: panel, peak: 1107.0, white };
                let elements: Vec<OutputElements> = squares[..count]
                    .iter()
                    .map(|(id, rect, c)| {
                        let fill = Color32F::new(c[0], c[1], c[2], 1.0);
                        SolidColorRenderElement::new(id.clone(), *rect, CommitCounter::default(), fill, Kind::Unspecified).into()
                    })
                    .collect();
                let clear = [0.3, 0.3, 0.3, 1.0];
                let ramp = ramp.map(|r| r.as_slice());
                let (element, _) = scene.draw(&mut renderer, &output, &elements, clear, color, ramp).unwrap();
                let mut target = renderer.bind(&mut screen).unwrap();
                shown.render_output(&mut renderer, &mut target, frame.min(1), &[element], Color32F::BLACK).unwrap();
                let mapping = renderer.copy_framebuffer(&target, Rectangle::from_size((w, h).into()), Fourcc::Abgr2101010).unwrap();
                let pixels = renderer.map_texture(&mapping).unwrap().to_vec();

                // The squares where the screen's turning puts them.
                let area = transform.transform_size(Size::<i32, Physical>::from((w, h)));
                for y in 0..h {
                    for x in 0..w {
                        let at = squares[..count].iter().find(|(_, rect, _)| {
                            transform.invert().transform_rect_in(*rect, &area).contains(Point::from((x, y)))
                        });
                        let plain = at.map_or([0.3; 3], |(_, _, c)| *c).map(f64::from);
                        let tabled: [f64; 3] = std::array::from_fn(|c| match ramp {
                            Some(_) => plain[c] * [1.0, 0.8, 0.55][c],
                            None => plain[c],
                        });
                        let expected = color.encode(tabled);
                        let i = ((y * w + x) * 4) as usize;
                        let v = u32::from_le_bytes(pixels[i..i + 4].try_into().unwrap());
                        for c in 0..3 {
                            let got = f64::from((v >> (10 * c)) & 1023);
                            assert!(
                                (got - expected[c] * 1023.0).abs() <= 1.5,
                                "{transform:?}, frame {frame}, ({x}, {y}), channel {c}: {got}, not {:.1}",
                                expected[c] * 1023.0
                            );
                        }
                    }
                }
            }
        }
    }
}
