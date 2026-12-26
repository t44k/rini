//! Surfaces sunlight mode leaves alone: on a monitor whose gamma table runs backwards (colours
//! inverted), a video (or a window a rule names) is drawn inverted already, and the table turns
//! it back (`render::recolored` draws it). Screenshots and screencasts draw it plain: they never
//! see the table.

use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{Element, Id};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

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
