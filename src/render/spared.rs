//! Surfaces sunlight mode leaves alone: on a monitor whose gamma table runs backwards (colours
//! inverted), a video (or a window a rule names) is drawn inverted already, and the table turns
//! it back. Screenshots and screencasts draw it plain (`draw_plain`): they never see the table.
//!
//! The element keeps its surface's id (frame callbacks and dmabuf feedback go by it), so its
//! commit counter carries a tag instead: a damage tracker that saw it plain redraws all of it.

use smithay::backend::renderer::element::surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture};
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::Color32F;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer, Physical, Point, Rectangle, Scale, Transform};

/// The top bit of a commit counter: drawn inverted.
const TAG: usize = 1 << (usize::BITS - 1);

fn raw(commit: CommitCounter) -> usize {
    commit.distance(Some(CommitCounter::default())).unwrap_or(0)
}

/// `commit`, marked as drawn inverted.
pub fn tagged(commit: CommitCounter) -> CommitCounter {
    CommitCounter::from(raw(commit) | TAG)
}

/// The counter under the tag, when `commit` has it.
pub fn untagged(commit: CommitCounter) -> Option<CommitCounter> {
    let raw = raw(commit);
    (raw & TAG != 0).then(|| CommitCounter::from(raw & !TAG))
}

/// Damage since `commit` of an element drawn inverted (its counter tagged): all of it unless it
/// was drawn inverted then too.
pub fn tagged_damage(
    commit: Option<CommitCounter>,
    size: smithay::utils::Size<i32, Physical>,
    inner: impl FnOnce(Option<CommitCounter>) -> DamageSet<i32, Physical>,
) -> DamageSet<i32, Physical> {
    match commit.and_then(untagged) {
        Some(previous) => inner(Some(previous)),
        None => DamageSet::from_slice(&[Rectangle::from_size(size)]),
    }
}

/// Which of a window's surfaces sunlight mode spares on an inverted monitor.
#[derive(Debug, Default)]
pub enum Sparing {
    /// None (the monitor isn't inverted, or there's nothing to spare).
    #[default]
    None,
    /// All of them, popups too: a rule says so, a video player, a fullscreen video.
    All,
    /// Its video surfaces: these (that say they show video) and any showing YUV frames.
    Video(Vec<Id>),
}

impl Sparing {
    pub fn spares(&self, element: &WaylandSurfaceRenderElement<GlesRenderer>) -> bool {
        match self {
            Sparing::None => false,
            Sparing::All => true,
            Sparing::Video(ids) => ids.contains(element.id()) || shows_video_frames(element),
        }
    }
}

/// Whether the surface shows a YUV dmabuf: a video frame (browsers hand a video over as a
/// surface of its own when they can).
pub fn shows_video_frames(element: &WaylandSurfaceRenderElement<GlesRenderer>) -> bool {
    use smithay::backend::allocator::Buffer as _;
    smithay::wayland::dmabuf::get_dmabuf(element.buffer()).is_ok_and(|d| crate::sunlight::is_yuv(d.format().code))
}

/// The surfaces in `root`'s tree that say they show video (wp_content_type), and whether `root`
/// itself does.
pub fn video_surfaces(root: &WlSurface) -> (bool, Vec<Id>) {
    use smithay::reexports::wayland_protocols::wp::content_type::v1::server::wp_content_type_v1::Type;
    use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
    use smithay::wayland::content_type::ContentTypeSurfaceCachedState;
    let mut ids = Vec::new();
    let mut root_video = false;
    with_surface_tree_downward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, states, _| {
            if states.cached_state.get::<ContentTypeSurfaceCachedState>().current().content_type() == &Type::Video {
                root_video |= surface == root;
                ids.push(Id::from_wayland_resource(surface));
            }
        },
        |_, _, _| true,
    );
    (root_video, ids)
}

#[derive(Debug)]
pub enum SparedInner {
    Plain(WaylandSurfaceRenderElement<GlesRenderer>),
    /// Shrunk or grown (a window opening).
    Rescaled(RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>),
}

macro_rules! inner {
    ($self:expr, $e:ident => $body:expr) => {
        match &$self.inner {
            SparedInner::Plain($e) => $body,
            SparedInner::Rescaled($e) => $body,
        }
    };
}

#[derive(Debug)]
pub struct SparedSurfaceElement {
    inner: SparedInner,
    program: GlesTexProgram,
    /// A single-pixel buffer's colour: drawn as a solid, past any texture program.
    solid: Option<Color32F>,
}

impl SparedSurfaceElement {
    pub fn new(inner: WaylandSurfaceRenderElement<GlesRenderer>, program: GlesTexProgram) -> Self {
        let solid = solid_color(&inner);
        SparedSurfaceElement { inner: SparedInner::Plain(inner), program, solid }
    }

    pub fn rescaled(inner: RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>, surface_solid: Option<Color32F>, program: GlesTexProgram) -> Self {
        SparedSurfaceElement { inner: SparedInner::Rescaled(inner), program, solid: surface_solid }
    }

    /// As it is, for a picture that never goes through an inverted gamma table (screenshots,
    /// screencasts).
    pub fn draw_plain(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        inner!(self, e => RenderElement::<GlesRenderer>::draw(e, frame, src, dst, damage, opaque_regions, cache))
    }
}

/// A single-pixel buffer's colour (premultiplied), if that's what the surface shows.
pub fn solid_color(element: &WaylandSurfaceRenderElement<GlesRenderer>) -> Option<Color32F> {
    match element.texture() {
        WaylandSurfaceTexture::SolidColor(color) => Some(*color),
        WaylandSurfaceTexture::Texture(_) => None,
    }
}

impl Element for SparedSurfaceElement {
    fn id(&self) -> &Id {
        inner!(self, e => e.id())
    }

    fn current_commit(&self) -> CommitCounter {
        tagged(inner!(self, e => e.current_commit()))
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
        tagged_damage(commit, size, |previous| inner!(self, e => e.damage_since(scale, previous)))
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

impl RenderElement<GlesRenderer> for SparedSurfaceElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        if let Some(color) = self.solid {
            let [r, g, b, a] = color.components();
            return frame.draw_solid(dst, damage, Color32F::new(a - r, a - g, a - b, a) * self.alpha());
        }
        frame.override_default_tex_program(self.program.clone(), Vec::new());
        let res = inner!(self, e => RenderElement::<GlesRenderer>::draw(e, frame, src, dst, damage, opaque_regions, cache));
        frame.clear_tex_program_override();
        res
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        // Scanned out, it would skip the shader and come out inverted.
        let _ = renderer;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_survive_the_round_trip() {
        let c = CommitCounter::from(41);
        let t = tagged(c);
        assert_ne!(t, c);
        assert_eq!(untagged(t), Some(c));
        assert_eq!(untagged(c), None);
        // Tagged twice is still the same tag.
        assert_eq!(tagged(t), t);
        // Seen plain before: all of it is damaged.
        let size = (10, 20).into();
        let full = tagged_damage(Some(c), size, |_| DamageSet::default());
        assert_eq!(full.iter().copied().collect::<Vec<_>>(), vec![Rectangle::from_size(size)]);
        let full = tagged_damage(None, size, |_| DamageSet::default());
        assert_eq!(full.len(), 1);
        // Seen inverted before: the surface's own damage, against its own counter.
        let none = tagged_damage(Some(t), size, |previous| {
            assert_eq!(previous, Some(c));
            DamageSet::default()
        });
        assert!(none.is_empty());
        // Back to plain: a tagged counter is ahead of the plain one, so it's no help.
        assert_eq!(c.distance(Some(t)), None);
    }
}
