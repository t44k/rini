//! Surfaces drawn other than as they are: converted into the monitor's scene because they said
//! what their colours mean (colour management: an HDR video, a picture in Display P3), and drawn
//! inverted because sunlight mode spares them on a monitor whose gamma table runs backwards (a
//! video keeps its colours, the table turning it back).
//!
//! Pictures of their own (screenshots, screencasts, previews) never go through a monitor's gamma
//! table and are 8 bits: they draw such surfaces as copies (`Look::copy`), not inverted and held
//! to SDR white in sRGB.
//!
//! The element keeps its surface's id (frame callbacks and dmabuf feedback go by it), so its
//! commit counter carries a tag for how it's drawn instead: a damage tracker that saw it drawn
//! another way redraws all of it.

use std::hash::{Hash, Hasher};

use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture};
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformValue};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform};

use crate::color::{ColorTarget, ContentColor, Transfer, to_scene};

// ---------------------------------------------------------------- how it's drawn

/// How a surface is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Look {
    /// Inverted, for an inverted monitor to turn back (sunlight mode spares it).
    pub invert: bool,
    /// Its colours converted from what they mean into the target.
    pub color: Option<(ContentColor, ColorTarget)>,
}

impl Look {
    /// As it is.
    pub fn is_plain(&self) -> bool {
        !self.invert && self.color.is_none()
    }

    /// For a picture of its own: in sRGB and held to SDR white, and not inverted unless
    /// `inverted` (a picture shown on an inverted monitor, as the share picker's).
    pub fn copy(self, inverted: bool) -> Look {
        Look { invert: self.invert && inverted, color: self.color.map(|(content, _)| (content, ColorTarget::SDR)) }
    }

    /// What its commit counter carries: none when plain, else a number that's the same while it
    /// looks the same (16 bits, the top one always set).
    pub fn tag(&self) -> usize {
        if self.is_plain() {
            return 0;
        }
        let mut hasher = std::hash::DefaultHasher::new();
        self.invert.hash(&mut hasher);
        if let Some((content, target)) = &self.color {
            let transfer = match content.transfer {
                Transfer::Power(g) => g.to_bits(),
                Transfer::Srgb => 1,
                Transfer::Pq => 2,
                Transfer::Hlg => 3,
                Transfer::Linear => 4,
            };
            let p = |p: &crate::color::Primaries| [p.r, p.g, p.b, p.w].map(|c| c.map(f64::to_bits));
            (transfer, p(&content.primaries), p(&target.primaries)).hash(&mut hasher);
            [content.max, content.reference, content.peak, target.headroom].map(f64::to_bits).hash(&mut hasher);
        }
        (hasher.finish() as usize & 0x7fff) | 0x8000
    }

    /// The shaders' uniforms for it (`invert`, and the conversion's `cm_*`).
    pub fn uniforms(&self) -> Vec<Uniform<'static>> {
        let f = |name: &'static str, v: f32| Uniform::new(name, UniformValue::_1f(v));
        let shader = self.color.map(|(content, target)| content.shader(target));
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        vec![
            f("invert", if self.invert { 1.0 } else { 0.0 }),
            // 0: nothing to convert.
            f("cm_tf", shader.map_or(0.0, |s| s.transfer)),
            f("cm_power", shader.map_or(1.0, |s| s.power)),
            f("cm_scale", shader.map_or(1.0, |s| s.scale)),
            f("cm_hlg_gamma", shader.map_or(1.2, |s| s.hlg_gamma)),
            Uniform::new(
                "cm_to_target",
                UniformValue::Matrix3x3 { matrices: vec![shader.map_or(identity, |s| s.to_target)], transpose: false },
            ),
            f("cm_content_headroom", shader.map_or(1.0, |s| s.content_headroom)),
            f("cm_target_headroom", shader.map_or(1.0, |s| s.target_headroom)),
            f("cm_floor", shader.map_or(1.0, |s| s.floor)),
        ]
    }

    /// A single-pixel buffer's colour (premultiplied) drawn this way, as the shaders would.
    pub fn solid(&self, color: Color32F) -> Color32F {
        let [r, g, b, a] = color.components();
        let [r, g, b] = match self.color {
            Some((content, target)) if a > 0.0 => {
                let rgb = [r, g, b].map(|v| f64::from(v / a));
                to_scene(&content, rgb, target.primaries, target.headroom).map(|v| v as f32 * a)
            }
            _ => [r, g, b],
        };
        let [r, g, b] = if self.invert { [a - r, a - g, a - b] } else { [r, g, b] };
        Color32F::new(r, g, b, a)
    }
}

// ---------------------------------------------------------------- commit tags

/// Where a tag goes in a commit counter: its top 16 bits.
const TAG_SHIFT: u32 = usize::BITS - 16;
const COUNT: usize = (1 << TAG_SHIFT) - 1;

fn raw(commit: CommitCounter) -> usize {
    commit.distance(Some(CommitCounter::default())).unwrap_or(0)
}

/// `commit` marked with `tag` (a `Look`'s).
pub fn tagged(commit: CommitCounter, tag: usize) -> CommitCounter {
    CommitCounter::from((raw(commit) & COUNT) | (tag << TAG_SHIFT))
}

/// The counter under the tag, and the tag (0: none).
fn untagged(commit: CommitCounter) -> (CommitCounter, usize) {
    let raw = raw(commit);
    (CommitCounter::from(raw & COUNT), raw >> TAG_SHIFT)
}

/// Damage since `commit` of an element drawn as `tag` says: all of it unless it was drawn the
/// same way then too.
pub fn tagged_damage(
    commit: Option<CommitCounter>,
    tag: usize,
    size: Size<i32, Physical>,
    inner: impl FnOnce(Option<CommitCounter>) -> DamageSet<i32, Physical>,
) -> DamageSet<i32, Physical> {
    match commit.map(untagged) {
        Some((previous, was)) if was == tag && tag != 0 => inner(Some(previous)),
        _ => DamageSet::from_slice(&[Rectangle::from_size(size)]),
    }
}

/// A single-pixel buffer's colour (premultiplied), if that's what the surface shows: drawn as a
/// solid, past any texture program.
pub fn solid_color(element: &WaylandSurfaceRenderElement<GlesRenderer>) -> Option<Color32F> {
    match element.texture() {
        WaylandSurfaceTexture::SolidColor(color) => Some(*color),
        WaylandSurfaceTexture::Texture(_) => None,
    }
}

/// Draws `inner` through `program` the way `look` says (a solid colour on the CPU).
#[allow(clippy::too_many_arguments)]
pub fn draw_looking<E: RenderElement<GlesRenderer>>(
    inner: &E,
    solid: Option<Color32F>,
    program: &GlesTexProgram,
    mut uniforms: Vec<Uniform<'static>>,
    look: Look,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, Buffer>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
    cache: Option<&UserDataMap>,
) -> Result<(), GlesError> {
    if let Some(color) = solid.filter(|_| !look.is_plain()) {
        return frame.draw_solid(dst, damage, look.solid(color) * inner.alpha());
    }
    uniforms.extend(look.uniforms());
    frame.override_default_tex_program(program.clone(), uniforms);
    let res = inner.draw(frame, src, dst, damage, opaque_regions, cache);
    frame.clear_tex_program_override();
    res
}

// ---------------------------------------------------------------- the element

#[derive(Debug)]
pub enum RecoloredInner {
    Plain(WaylandSurfaceRenderElement<GlesRenderer>),
    /// Shrunk or grown (a window opening).
    Rescaled(RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>),
}

macro_rules! inner {
    ($self:expr, $e:ident => $body:expr) => {
        match &$self.inner {
            RecoloredInner::Plain($e) => $body,
            RecoloredInner::Rescaled($e) => $body,
        }
    };
}

#[derive(Debug)]
pub struct RecoloredSurfaceElement {
    inner: RecoloredInner,
    program: GlesTexProgram,
    solid: Option<Color32F>,
    look: Look,
}

impl RecoloredSurfaceElement {
    pub fn new(inner: WaylandSurfaceRenderElement<GlesRenderer>, look: Look, program: GlesTexProgram) -> Self {
        let solid = solid_color(&inner);
        RecoloredSurfaceElement { inner: RecoloredInner::Plain(inner), program, solid, look }
    }

    pub fn rescaled(
        inner: RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
        surface_solid: Option<Color32F>,
        look: Look,
        program: GlesTexProgram,
    ) -> Self {
        RecoloredSurfaceElement { inner: RecoloredInner::Rescaled(inner), program, solid: surface_solid, look }
    }

    /// For a picture of its own (`Look::copy`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_copy(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
        inverted: bool,
    ) -> Result<(), GlesError> {
        self.draw_as(self.look.copy(inverted), frame, src, dst, damage, opaque_regions, cache)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_as(
        &self,
        look: Look,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        if look.is_plain() {
            return inner!(self, e => RenderElement::<GlesRenderer>::draw(e, frame, src, dst, damage, opaque_regions, cache));
        }
        inner!(self, e => draw_looking(e, self.solid, &self.program, Vec::new(), look, frame, src, dst, damage, opaque_regions, cache))
    }

    /// A copy of it differs from what's on screen.
    pub fn differs_in_copies(&self) -> bool {
        self.look != self.look.copy(false)
    }
}

impl Element for RecoloredSurfaceElement {
    fn id(&self) -> &Id {
        inner!(self, e => e.id())
    }

    fn current_commit(&self) -> CommitCounter {
        tagged(inner!(self, e => e.current_commit()), self.look.tag())
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        inner!(self, e => e.location(scale))
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        inner!(self, e => e.src())
    }

    fn transform(&self) -> Transform {
        inner!(self, e => e.transform())
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        inner!(self, e => e.geometry(scale))
    }

    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        let size = self.geometry(scale).size;
        tagged_damage(commit, self.look.tag(), size, |previous| inner!(self, e => e.damage_since(scale, previous)))
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        inner!(self, e => e.opaque_regions(scale))
    }

    fn alpha(&self) -> f32 {
        inner!(self, e => e.alpha())
    }

    fn kind(&self) -> Kind {
        inner!(self, e => e.kind())
    }
}

impl RenderElement<GlesRenderer> for RecoloredSurfaceElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        self.draw_as(self.look, frame, src, dst, damage, opaque_regions, cache)
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        // Scanned out, it would skip the shader.
        let _ = renderer;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Primaries;

    fn hdr_video() -> Look {
        let target = ColorTarget { primaries: Primaries::DISPLAY_P3, headroom: 4.0 };
        Look { invert: false, color: Some((ContentColor::pq(1000.0), target)) }
    }

    #[test]
    fn tags_tell_looks_apart() {
        let inverted = Look { invert: true, color: None };
        assert_eq!(Look::default().tag(), 0);
        for look in [inverted, hdr_video()] {
            assert_ne!(look.tag(), 0);
            assert_eq!(look.tag(), look.tag());
            assert!(look.tag() < 1 << 16);
        }
        assert_ne!(inverted.tag(), hdr_video().tag());
        // The monitor's brightness moved: HDR content is squeezed differently.
        let mut dimmer = hdr_video();
        dimmer.color.as_mut().unwrap().1.headroom = 3.0;
        assert_ne!(dimmer.tag(), hdr_video().tag());
        // Copies are plain sRGB and not inverted.
        assert!(inverted.copy(false).is_plain());
        assert_eq!(inverted.copy(true), inverted);
        assert_eq!(hdr_video().copy(false).color.unwrap().1, ColorTarget::SDR);
    }

    #[test]
    fn tags_survive_the_round_trip() {
        let c = CommitCounter::from(41);
        let tag = hdr_video().tag();
        let t = tagged(c, tag);
        assert_ne!(t, c);
        assert_eq!(untagged(t), (c, tag));
        assert_eq!(untagged(c), (c, 0));
        // Tagged twice is still the same tag.
        assert_eq!(tagged(t, tag), t);
        let size = (10, 20).into();
        let full = |d: DamageSet<i32, Physical>| d.iter().copied().collect::<Vec<_>>() == vec![Rectangle::from_size(size)];
        // Seen plain, or another way, or never: all of it is damaged.
        assert!(full(tagged_damage(Some(c), tag, size, |_| DamageSet::default())));
        assert!(full(tagged_damage(Some(tagged(c, tag ^ 1)), tag, size, |_| DamageSet::default())));
        assert!(full(tagged_damage(None, tag, size, |_| DamageSet::default())));
        // Seen the same way before: the surface's own damage, against its own counter.
        let none = tagged_damage(Some(t), tag, size, |previous| {
            assert_eq!(previous, Some(c));
            DamageSet::default()
        });
        assert!(none.is_empty());
        // Back to plain: a tagged counter is ahead of the plain one, so it's no help.
        assert_eq!(c.distance(Some(t)), None);
    }

    /// A half-float's bits, signed and past 1 too.
    fn half(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        if v == 0.0 || exp <= 0 {
            return sign;
        }
        let rounded = ((exp as u32) << 10) + (((bits & 0x7f_ffff) + 0x1000) >> 13);
        sign | rounded.min(0x7bff) as u16
    }

    fn from_half(h: u16) -> f32 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let exp = i32::from((h >> 10) & 0x1f);
        let mant = f32::from(h & 0x3ff);
        sign * match exp {
            0 => mant * 2f32.powi(-24),
            _ => (1.0 + mant / 1024.0) * 2f32.powi(exp - 15),
        }
    }

    #[test]
    fn halves_round_trip() {
        for v in [0.0, 1.0, -1.0, 0.5, 2.5, -0.1, 0.018, 7.9] {
            assert!((from_half(half(v)) - v).abs() <= v.abs() * 1e-3, "{v}");
        }
        assert_eq!(half(1.0), 0x3c00);
    }

    /// Both surface shaders on a real GPU against `color::to_scene`: every transfer function,
    /// into an HDR scene and SDR ones, inverted, see-through, past white and below black.
    #[test]
    #[ignore = "needs a GPU"]
    fn the_shaders_are_the_reference() {
        use crate::color::{to_scene, HDR_REFERENCE};
        use crate::render::shaders::Shaders;
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::allocator::gbm::GbmDevice;
        use smithay::backend::egl::{EGLContext, EGLDisplay};
        use smithay::backend::renderer::gles::GlesTexture;
        use smithay::backend::renderer::{Bind, ExportMem, Frame as _, ImportMem, Offscreen, Renderer};

        let file = std::fs::OpenOptions::new().read(true).write(true).open("/dev/dri/renderD128").unwrap();
        let display = unsafe { EGLDisplay::new(GbmDevice::new(file).unwrap()).unwrap() };
        let mut renderer = unsafe { GlesRenderer::new(EGLContext::new(&display).unwrap()).unwrap() };
        let shaders = Shaders::get(&mut renderer).unwrap();
        let panel = Primaries { r: [0.6807, 0.3184], g: [0.2197, 0.7246], b: [0.1426, 0.0391], w: [0.3135, 0.3291] };

        let contents = [
            ContentColor::pq(1000.0),
            ContentColor::pq(4000.0),
            ContentColor { transfer: Transfer::Hlg, primaries: Primaries::BT2020, max: 1000.0, reference: HDR_REFERENCE, peak: 1000.0 },
            ContentColor { transfer: Transfer::Srgb, primaries: Primaries::DISPLAY_P3, max: 80.0, reference: 80.0, peak: 80.0 },
            ContentColor { transfer: Transfer::Power(2.4), primaries: Primaries::BT2020, max: 100.0, reference: 100.0, peak: 100.0 },
            ContentColor { transfer: Transfer::Linear, primaries: Primaries::SRGB, max: 80.0, reference: HDR_REFERENCE, peak: 1000.0 },
        ];
        let targets = [ColorTarget { primaries: panel, headroom: 4.0 }, ColorTarget { primaries: panel, headroom: 1.0 }, ColorTarget::SDR];
        // Each a colour (not premultiplied) and its alpha.
        let pixels: [([f32; 3], f32); 9] = [
            ([0.58, 0.58, 0.58], 1.0),
            ([0.75, 0.75, 0.75], 1.0),
            ([0.9, 0.2, 0.1], 1.0),
            ([0.3, 0.6, 0.4], 0.5),
            ([0.0, 0.0, 0.0], 1.0),
            ([1.0, 1.0, 1.0], 1.0),
            ([0.05, 0.02, 0.01], 1.0),
            ([2.5, -0.1, 0.4], 1.0),
            ([0.1, 0.9, 0.95], 0.25),
        ];
        let n = pixels.len() as i32;
        let mut texels = Vec::new();
        for (rgb, a) in pixels {
            for v in [rgb[0] * a, rgb[1] * a, rgb[2] * a, a] {
                texels.extend_from_slice(&half(v).to_ne_bytes());
            }
        }
        let input = renderer.import_memory(&texels, Fourcc::Abgr16161616f, (n, 1).into(), false).unwrap();
        let size: Size<i32, Physical> = (n, 1).into();
        let whole = Rectangle::from_size(size);
        let identity = [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let clipping = vec![
            Uniform::new("input_to_geo", UniformValue::Matrix3x3 { matrices: vec![identity], transpose: false }),
            Uniform::new("geo_size", UniformValue::_2f(n as f32, 1.0)),
            Uniform::new("radii", UniformValue::_4f(0.0, 0.0, 0.0, 0.0)),
            Uniform::new("scale", UniformValue::_1f(1.0)),
        ];

        let mut worst = 0.0f64;
        for content in contents {
            for target in targets {
                for invert in [false, true] {
                    let look = Look { invert, color: Some((content, target)) };
                    for (program, mut uniforms) in [(&shaders.recolored_surface, Vec::new()), (&shaders.clipped_surface, clipping.clone())] {
                        uniforms.extend(look.uniforms());
                        // Twice as wide: smithay maps 4 bytes a pixel of what it reads back, so
                        // reading 2n half-float pixels maps the first n whole.
                        let mut out: GlesTexture = renderer.create_buffer(Fourcc::Abgr16161616f, (2 * n, 1).into()).unwrap();
                        let mut fb = renderer.bind(&mut out).unwrap();
                        let mut frame = renderer.render(&mut fb, (2 * n, 1).into(), Transform::Normal).unwrap();
                        frame.clear(Color32F::TRANSPARENT, &[whole]).unwrap();
                        let src = Rectangle::from_size((f64::from(n), 1.0).into());
                        frame.render_texture_from_to(&input, src, whole, &[whole], &[], Transform::Normal, 1.0, Some(program), &uniforms).unwrap();
                        let _ = frame.finish().unwrap();
                        let mapping = renderer.copy_framebuffer(&fb, Rectangle::from_size((2 * n, 1).into()), Fourcc::Abgr16161616f).unwrap();
                        let got = renderer.map_texture(&mapping).unwrap().to_vec();
                        for (i, (rgb, a)) in pixels.iter().enumerate() {
                            let scene = to_scene(&content, rgb.map(f64::from), target.primaries, target.headroom);
                            let a = f64::from(*a);
                            let expected = scene.map(|v| if invert { a - v * a } else { v * a });
                            for (c, want) in expected.iter().enumerate() {
                                let at = (i * 4 + c) * 2;
                                let v = f64::from(from_half(u16::from_ne_bytes([got[at], got[at + 1]])));
                                let off = (v - want).abs() / want.abs().max(1.0);
                                worst = worst.max(off);
                                assert!(off < 5e-3, "{content:?} into {target:?} (invert {invert}), pixel {i} channel {c}: {v}, not {want}");
                            }
                            let at = (i * 4 + 3) * 2;
                            let alpha = f64::from(from_half(u16::from_ne_bytes([got[at], got[at + 1]])));
                            assert!((alpha - a).abs() < 1e-3);
                        }
                    }
                }
            }
        }
        eprintln!("worst difference: {worst:.5}");
    }

    #[test]
    fn solids_as_the_shader_draws_them() {
        let white = Color32F::new(0.5, 0.5, 0.5, 0.5);
        // Plain sRGB white stays white; inverted it's black, at the same alpha.
        assert_eq!(Look::default().solid(white), white);
        assert_eq!(Look { invert: true, color: None }.solid(white).components(), [0.0, 0.0, 0.0, 0.5]);
        // PQ's reference white (58%) is SDR white in the scene, whatever the target's headroom.
        let pq_white = crate::color::pq_encode(203.0) as f32;
        let [r, g, b, a] = hdr_video().solid(Color32F::new(pq_white, pq_white, pq_white, 1.0)).components();
        for v in [r, g, b] {
            assert!((v - 1.0).abs() < 1e-3, "{v}");
        }
        assert_eq!(a, 1.0);
    }
}
