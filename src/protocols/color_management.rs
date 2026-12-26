//! Colour management (wp-color-management-v1): a client says what its pixels mean (an HDR video
//! in PQ and BT.2020, a game in scRGB) and rini shows them as they were made, converted into each
//! monitor's scene by the surface shaders (`render::recolored`) with the highlights squeezed into
//! what the monitor shows. Clients also learn what each monitor takes now, and what rini would
//! like a surface in: HDR for a fullscreen window on a monitor that comes up in it on demand (for
//! every window where it's simply on), else SDR.
//!
//! Parametric image descriptions only (no ICC), versions 1 and 2. The global is there only while
//! a monitor can come up in HDR (`[[output]] hdr` isn't off, and it can): without one, apps see
//! what they saw before.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use smithay::backend::renderer::element::Id;
use smithay::output::Output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{self, Feature, Primaries as Named, RenderIntent, TransferFunction, WpColorManagerV1},
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, Cause, WpImageDescriptionV1},
};
use smithay::reexports::wayland_server::backend::{ClientId, GlobalId};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, DisplayHandle, New, Resource, WEnum, Weak};
use smithay::wayland::compositor::{Cacheable, TraversalAction, get_parent, with_states, with_surface_tree_downward};
use smithay::wayland::{Dispatch2, GlobalDispatch2};

use crate::backend::hdr::{HdrDisplay, HdrSetting};
use crate::color::{ContentColor, HDR_REFERENCE, PQ_PEAK, Primaries, Transfer};
use crate::state::State;

/// The newest version spoken.
const VERSION: u32 = 2;
/// How long a global that went away stays for clients that were binding it just then.
const GLOBAL_GRACE: Duration = Duration::from_secs(10);

/// Image description ids: never 0, never used twice.
static NEXT_IDENTITY: AtomicU32 = AtomicU32::new(1);
/// wp_color_management_surface_v1 objects alive: while there are none, no surface needs looking at.
static SURFACES: AtomicUsize = AtomicUsize::new(0);

/// Whether any surface may have colours of its own (cheap: for skipping the look).
pub fn any_described() -> bool {
    SURFACES.load(Ordering::Relaxed) > 0
}

// ---------------------------------------------------------------- a surface's colours

/// A surface's image description, double-buffered: it takes effect on the surface's commit.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct SurfaceColor(Option<ContentColor>);

impl Cacheable for SurfaceColor {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

fn set_pending(surface: &WlSurface, color: Option<ContentColor>) {
    with_states(surface, |states| states.cached_state.get::<SurfaceColor>().pending().0 = color);
}

/// The surfaces in `root`'s tree whose colours need converting (by their render elements' ids),
/// added to `out`. Ones that say they're plain SDR are drawn as they are, as untagged ones.
pub fn tree_colors(root: &WlSurface, out: &mut Vec<(Id, ContentColor)>) {
    if !any_described() {
        return;
    }
    with_surface_tree_downward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, states, _| {
            if let Some(color) = states.cached_state.get::<SurfaceColor>().current().0.filter(|c| !c.is_native()) {
                out.push((Id::from_wayland_resource(surface), color));
            }
        },
        |_, _, _| true,
    );
}

/// Whether anything in `root`'s tree shows an HDR picture.
pub fn shows_hdr(root: &WlSurface) -> bool {
    let mut colors = Vec::new();
    tree_colors(root, &mut colors);
    colors.iter().any(|(_, c)| c.is_hdr())
}

/// Marks a surface as having its wp_color_management_surface_v1 (one each).
struct HasColorSurface(AtomicBool);

fn claim(surface: &WlSurface, taken: bool) -> bool {
    with_states(surface, |states| {
        states.data_map.insert_if_missing_threadsafe(|| HasColorSurface(AtomicBool::new(false)));
        states.data_map.get::<HasColorSurface>().is_some_and(|has| has.0.swap(taken, Ordering::Relaxed))
    })
}

/// The surface a subsurface belongs to, all the way up.
fn root_of(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

// ---------------------------------------------------------------- image descriptions

/// A transfer function as given.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Tf {
    Named(TransferFunction),
    /// The exponent × 10 000.
    Power(u32),
}

/// What an image description is made of, as the protocol puts it (for get_information).
#[derive(Debug, Clone, PartialEq)]
struct Params {
    tf: Tf,
    /// Red, green, blue and white, x and y × 1 000 000.
    primaries: [i32; 8],
    primaries_named: Option<Named>,
    /// Least × 10 000, most and reference white, in cd/m².
    luminances: Option<[u32; 3]>,
    target_primaries: Option<[i32; 8]>,
    /// Least × 10 000 and most.
    target_luminance: Option<[u32; 2]>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

/// The named primaries rini knows (all but CIE 1931 XYZ's, whose blue has no y).
const NAMED: [(Named, Primaries); 9] = [
    (Named::Srgb, Primaries::SRGB),
    (Named::PalM, Primaries::PAL_M),
    (Named::Pal, Primaries::PAL),
    (Named::Ntsc, Primaries::NTSC),
    (Named::GenericFilm, Primaries::GENERIC_FILM),
    (Named::Bt2020, Primaries::BT2020),
    (Named::DciP3, Primaries::DCI_P3),
    (Named::DisplayP3, Primaries::DISPLAY_P3),
    (Named::AdobeRgb, Primaries::ADOBE_RGB),
];

fn named_primaries(named: Named) -> Option<Primaries> {
    NAMED.iter().find(|(n, _)| *n == named).map(|(_, p)| *p)
}

fn coords(p: &Primaries) -> [i32; 8] {
    let c = |v: f64| (v * 1_000_000.0).round() as i32;
    [c(p.r[0]), c(p.r[1]), c(p.g[0]), c(p.g[1]), c(p.b[0]), c(p.b[1]), c(p.w[0]), c(p.w[1])]
}

fn from_coords(c: [i32; 8]) -> Primaries {
    let v = |i: usize| [f64::from(c[i]) / 1_000_000.0, f64::from(c[i + 1]) / 1_000_000.0];
    Primaries { r: v(0), g: v(2), b: v(4), w: v(6) }
}

/// The named transfer functions taken at `version` (the deprecated sRGB ones only before 2).
fn transfer_functions(version: u32) -> Vec<TransferFunction> {
    use TransferFunction as T;
    let mut tfs = vec![T::Bt1886, T::Gamma22, T::Gamma28, T::ExtLinear, T::St2084Pq, T::Hlg];
    if version < 2 {
        tfs.extend([T::Srgb, T::ExtSrgb]);
    } else {
        tfs.push(T::CompoundPower24);
    }
    tfs
}

fn transfer(tf: Tf) -> Option<Transfer> {
    use TransferFunction as T;
    Some(match tf {
        Tf::Power(e) => Transfer::Power(f64::from(e) / 10_000.0),
        Tf::Named(T::Bt1886) => Transfer::Power(2.4),
        Tf::Named(T::Gamma22) => Transfer::Power(2.2),
        Tf::Named(T::Gamma28) => Transfer::Power(2.8),
        Tf::Named(T::ExtLinear) => Transfer::Linear,
        Tf::Named(T::Srgb | T::ExtSrgb | T::CompoundPower24) => Transfer::Srgb,
        Tf::Named(T::St2084Pq) => Transfer::Pq,
        Tf::Named(T::Hlg) => Transfer::Hlg,
        Tf::Named(_) => return None,
    })
}

/// The luminances a transfer function implies when they aren't given.
fn default_luminances(tf: Tf) -> [u32; 3] {
    match tf {
        Tf::Named(TransferFunction::St2084Pq) => [50, 10_000, 203],
        Tf::Named(TransferFunction::Hlg) => [50, 1000, 203],
        Tf::Named(TransferFunction::Bt1886) => [100, 100, 100],
        _ => [2000, 80, 80],
    }
}

/// HDR content that says nothing about how bright it gets is taken to go this far, in cd/m².
const UNSAID_PEAK: f64 = 1000.0;

impl Params {
    fn luminances(&self) -> [u32; 3] {
        self.luminances.unwrap_or_else(|| default_luminances(self.tf))
    }

    /// What drawing it needs, or why it can't be.
    fn color(&self) -> Result<ContentColor, &'static str> {
        let transfer = transfer(self.tf).ok_or("this transfer function isn't supported")?;
        let primaries = from_coords(self.primaries);
        if !primaries.valid() {
            return Err("these primaries can't be used");
        }
        let [min, max, reference] = self.luminances();
        let min = f64::from(min) / 10_000.0;
        let max = if transfer == Transfer::Pq { min + PQ_PEAK } else { f64::from(max) };
        let said = self.max_cll.or(self.target_luminance.map(|[_, max]| max)).map(f64::from);
        let peak = said.unwrap_or(if transfer == Transfer::Pq { UNSAID_PEAK } else { max });
        Ok(ContentColor { transfer, primaries, max, reference: f64::from(reference), peak })
    }

    /// Plain SDR: what SDR apps take a monitor to be.
    fn sdr() -> Params {
        Params {
            tf: Tf::Named(TransferFunction::Gamma22),
            primaries: coords(&Primaries::SRGB),
            primaries_named: Some(Named::Srgb),
            luminances: None,
            target_primaries: None,
            target_luminance: None,
            max_cll: None,
            max_fall: None,
        }
    }

    /// PQ in BT.2020 for a monitor in HDR: white at 203, its own colours and brightness as the
    /// target.
    fn hdr(display: &HdrDisplay) -> Params {
        let nits = |v: f64| v.round().clamp(1.0, PQ_PEAK) as u32;
        Params {
            tf: Tf::Named(TransferFunction::St2084Pq),
            primaries: coords(&Primaries::BT2020),
            primaries_named: Some(Named::Bt2020),
            luminances: Some([50, PQ_PEAK as u32, HDR_REFERENCE as u32]),
            target_primaries: Some(coords(&display.primaries)),
            target_luminance: Some([(display.darkest * 10_000.0).round() as u32, nits(display.peak)]),
            max_cll: Some(nits(display.peak)),
            max_fall: Some(nits(display.average)),
        }
    }

    fn send_information(&self, info: &WpImageDescriptionInfoV1) {
        let [rx, ry, gx, gy, bx, by, wx, wy] = self.primaries;
        info.primaries(rx, ry, gx, gy, bx, by, wx, wy);
        if let Some(named) = self.primaries_named {
            info.primaries_named(named);
        }
        match self.tf {
            Tf::Named(tf) => info.tf_named(tf),
            Tf::Power(e) => info.tf_power(e),
        }
        let [min, max, reference] = self.luminances();
        info.luminances(min, max, reference);
        let [rx, ry, gx, gy, bx, by, wx, wy] = self.target_primaries.unwrap_or(self.primaries);
        info.target_primaries(rx, ry, gx, gy, bx, by, wx, wy);
        let [least, most] = self.target_luminance.unwrap_or([min, max]);
        info.target_luminance(least, most);
        if let Some(cll) = self.max_cll {
            info.target_max_cll(cll);
        }
        if let Some(fall) = self.max_fall {
            info.target_max_fall(fall);
        }
        info.done();
    }
}

/// An image description: fixed once made.
#[derive(Debug)]
pub struct Description {
    identity: u32,
    /// What it's made of (none for Windows-scRGB, which doesn't allow get_information).
    params: Option<Params>,
    color: ContentColor,
}

impl Description {
    fn new(params: Option<Params>, color: ContentColor) -> Arc<Description> {
        Arc::new(Description { identity: NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed), params, color })
    }

    fn from_params(params: Params) -> Result<Arc<Description>, &'static str> {
        let color = params.color()?;
        Ok(Description::new(Some(params), color))
    }

    /// Windows-scRGB: linear in sRGB's primaries, 1.0 at 80 cd/m² and white taken at 203.
    fn scrgb() -> Arc<Description> {
        let color = ContentColor { transfer: Transfer::Linear, primaries: Primaries::SRGB, max: 80.0, reference: HDR_REFERENCE, peak: UNSAID_PEAK };
        Description::new(None, color)
    }
}

pub struct ImageDescriptionData {
    /// `None` when it failed (it never becomes ready).
    description: Option<Arc<Description>>,
    /// get_information is allowed.
    information: bool,
}

/// Makes the image description, ready or failed as `result` says.
fn init_description(
    data_init: &mut DataInit<'_, State>,
    new: New<WpImageDescriptionV1>,
    result: Result<Arc<Description>, (Cause, &str)>,
    information: bool,
) {
    match result {
        Ok(description) => {
            let identity = description.identity;
            let object = data_init.init(new, ImageDescriptionData { description: Some(description), information });
            if object.version() >= 2 {
                object.ready2(0, identity);
            } else {
                object.ready(identity);
            }
        }
        Err((cause, msg)) => {
            let object = data_init.init(new, ImageDescriptionData { description: None, information: false });
            object.failed(cause, msg.into());
        }
    }
}

// ---------------------------------------------------------------- the state

struct Feedback {
    resource: Weak<WpColorManagementSurfaceFeedbackV1>,
    surface: Weak<WlSurface>,
    /// The preferred description last told.
    preferred: u32,
}

pub struct ColorManagementState {
    global: Option<GlobalId>,
    outputs: Vec<(Weak<WpColorManagementOutputV1>, Output)>,
    feedbacks: Vec<Feedback>,
    sdr: Arc<Description>,
    /// Each monitor's HDR description, by name: made once, kept while it says the same.
    hdr: HashMap<String, (HdrDisplay, Arc<Description>)>,
    /// What each monitor takes now, as last told.
    shown: HashMap<String, u32>,
}

impl ColorManagementState {
    pub fn new() -> ColorManagementState {
        ColorManagementState {
            global: None,
            outputs: Vec::new(),
            feedbacks: Vec::new(),
            sdr: Description::from_params(Params::sdr()).expect("sRGB is valid"),
            hdr: HashMap::new(),
            shown: HashMap::new(),
        }
    }

    fn hdr_description(&mut self, output: &str, display: HdrDisplay) -> Arc<Description> {
        if let Some((d, description)) = self.hdr.get(output)
            && *d == display
        {
            return description.clone();
        }
        let description = Description::from_params(Params::hdr(&display)).unwrap_or_else(|_| self.sdr.clone());
        self.hdr.insert(output.to_string(), (display, description.clone()));
        description
    }
}

impl Default for ColorManagementState {
    fn default() -> Self {
        ColorManagementState::new()
    }
}

impl State {
    /// What `output` takes now: PQ in BT.2020 while it's in HDR, else plain SDR.
    fn output_description(&mut self, output: &Output) -> Arc<Description> {
        let hdr = self.backend.hdr_summary(output).filter(|s| s.enabled).and_then(|s| s.display);
        match hdr {
            Some(display) => self.rini.color_management.hdr_description(&output.name(), display),
            None => self.rini.color_management.sdr.clone(),
        }
    }

    /// What rini would like `surface` in: HDR for a window on a monitor that can come up in it,
    /// where it's on, or on demand while the window is fullscreen; else plain SDR.
    fn preferred_description(&mut self, surface: &WlSurface) -> Arc<Description> {
        let root = root_of(surface);
        let hdr = (|| {
            let mapped = self.rini.window(self.rini.window_for_surface(&root)?)?;
            let fullscreen = mapped.fullscreen;
            let output = self.rini.workspace_output(mapped.workspace)?;
            let summary = self.backend.hdr_summary(&output)?;
            let wanted = match summary.effective {
                HdrSetting::On => true,
                HdrSetting::OnDemand => fullscreen,
                HdrSetting::Off => false,
            };
            (summary.available && wanted).then_some((output.name(), summary.display?))
        })();
        match hdr {
            Some((name, display)) => self.rini.color_management.hdr_description(&name, display),
            None => self.rini.color_management.sdr.clone(),
        }
    }

    /// Keeps the global there while a monitor can come up in HDR, and tells clients when a
    /// monitor's description or a surface's preferred one changed. Cheap: nothing is read from
    /// files, and it's a few objects at most.
    pub fn color_management_poll(&mut self) {
        let mut changed = false;
        for os in &mut self.rini.outputs {
            let hdr = self.backend.hdr_summary(&os.output);
            changed |= os.hdr != hdr;
            os.hdr = hdr;
        }
        if changed && self.rini.refresh_monitors_cx() {
            self.rini.refresh_menu();
        }
        let available = self.rini.outputs.iter().any(|os| os.hdr.is_some_and(|s| s.available));
        self.set_color_global(available);
        let cm = &mut self.rini.color_management;
        if cm.outputs.is_empty() && cm.feedbacks.is_empty() {
            // Whoever asks next gets what's current: nothing to tell about until it changes.
            cm.shown.clear();
            return;
        }

        let outputs: Vec<Output> = self.rini.outputs.iter().map(|os| os.output.clone()).collect();
        for output in outputs {
            let identity = self.output_description(&output).identity;
            let name = output.name();
            match self.rini.color_management.shown.insert(name, identity) {
                Some(shown) if shown != identity => {}
                _ => continue,
            }
            let cm = &mut self.rini.color_management;
            cm.outputs.retain(|(o, _)| o.upgrade().is_ok());
            let mut told = Vec::new();
            for (object, _) in cm.outputs.iter().filter(|(_, o)| *o == output) {
                let Ok(object) = object.upgrade() else { continue };
                object.image_description_changed();
                if let Some(client) = object.client() {
                    told.push(client);
                }
            }
            // The change counts once the client's wl_outputs say they're done.
            for client in told {
                for wl_output in output.client_outputs(&client) {
                    if wl_output.version() >= 2 {
                        wl_output.done();
                    }
                }
            }
        }

        self.rini.color_management.feedbacks.retain(|f| f.resource.upgrade().is_ok() && f.surface.upgrade().is_ok());
        for i in 0..self.rini.color_management.feedbacks.len() {
            let Ok(surface) = self.rini.color_management.feedbacks[i].surface.upgrade() else { continue };
            let identity = self.preferred_description(&surface).identity;
            let feedback = &mut self.rini.color_management.feedbacks[i];
            if feedback.preferred == identity {
                continue;
            }
            feedback.preferred = identity;
            if let Ok(resource) = feedback.resource.upgrade() {
                if resource.version() >= 2 {
                    resource.preferred_changed2(0, identity);
                } else {
                    resource.preferred_changed(identity);
                }
            }
        }
    }

    fn set_color_global(&mut self, wanted: bool) {
        let cm = &mut self.rini.color_management;
        let dh = &self.rini.display_handle;
        match (wanted, cm.global.take()) {
            (true, None) => {
                cm.global = Some(dh.create_global::<State, WpColorManagerV1, _>(VERSION, ManagerGlobal));
                tracing::info!("colour management on: a monitor can come up in HDR");
            }
            (false, Some(global)) => {
                // Gone for new clients now; the object a moment later, past binds on their way.
                dh.disable_global::<State>(global.clone());
                let _ = self.rini.loop_handle.insert_source(Timer::from_duration(GLOBAL_GRACE), move |_, _, state| {
                    state.rini.display_handle.remove_global::<State>(global.clone());
                    TimeoutAction::Drop
                });
                tracing::info!("colour management off: no monitor can come up in HDR");
            }
            (_, global) => cm.global = global,
        }
    }
}

// ---------------------------------------------------------------- the manager

pub struct ManagerGlobal;
pub struct ManagerData;

impl GlobalDispatch2<WpColorManagerV1, State> for ManagerGlobal {
    fn bind(&self, _state: &mut State, _handle: &DisplayHandle, _client: &Client, resource: New<WpColorManagerV1>, data_init: &mut DataInit<'_, State>) {
        let manager = data_init.init(resource, ManagerData);
        manager.supported_intent(RenderIntent::Perceptual);
        for feature in [
            Feature::Parametric,
            Feature::SetPrimaries,
            Feature::SetTfPower,
            Feature::SetLuminances,
            Feature::SetMasteringDisplayPrimaries,
            Feature::ExtendedTargetVolume,
            Feature::WindowsScrgb,
        ] {
            manager.supported_feature(feature);
        }
        for tf in transfer_functions(manager.version()) {
            manager.supported_tf_named(tf);
        }
        for (named, _) in NAMED {
            manager.supported_primaries_named(named);
        }
        manager.done();
    }
}

impl Dispatch2<WpColorManagerV1, State> for ManagerData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_color_manager_v1::Request;
        match request {
            Request::Destroy => {}
            Request::GetOutput { id, output } => {
                let output = Output::from_resource(&output);
                let object = data_init.init(id, OutputData { output: output.clone() });
                if let Some(output) = output {
                    state.rini.color_management.outputs.push((object.downgrade(), output));
                }
            }
            Request::GetSurface { id, surface } => {
                if claim(&surface, true) {
                    resource.post_error(wp_color_manager_v1::Error::SurfaceExists, "the surface already has a color management surface");
                    return;
                }
                SURFACES.fetch_add(1, Ordering::Relaxed);
                data_init.init(id, SurfaceData { surface: surface.downgrade() });
            }
            Request::GetSurfaceFeedback { id, surface } => {
                let preferred = state.preferred_description(&surface).identity;
                let object = data_init.init(id, FeedbackData { surface: surface.downgrade() });
                state.rini.color_management.feedbacks.push(Feedback { resource: object.downgrade(), surface: surface.downgrade(), preferred });
            }
            Request::CreateIccCreator { .. } => {
                resource.post_error(wp_color_manager_v1::Error::UnsupportedFeature, "ICC profiles aren't supported");
            }
            Request::CreateParametricCreator { obj } => {
                data_init.init(obj, CreatorData::default());
            }
            Request::CreateWindowsScrgb { image_description } => {
                init_description(data_init, image_description, Ok(Description::scrgb()), false);
            }
            Request::GetImageDescription { image_description, .. } => {
                // References come from other extensions, none of which are here.
                init_description(data_init, image_description, Err((Cause::Unsupported, "no such reference")), false);
            }
            _ => resource.post_error(wp_color_manager_v1::Error::UnsupportedFeature, "not supported"),
        }
    }
}

// ---------------------------------------------------------------- outputs

pub struct OutputData {
    /// `None` when its global was gone already: the object is inert.
    output: Option<Output>,
}

impl Dispatch2<WpColorManagementOutputV1, State> for OutputData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        _resource: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_color_management_output_v1::Request;
        if let Request::GetImageDescription { image_description } = request {
            let output = self.output.clone().filter(|o| state.rini.outputs.iter().any(|os| os.output == *o));
            let result = match output {
                Some(output) => Ok(state.output_description(&output)),
                None => Err((Cause::NoOutput, "the output is gone")),
            };
            init_description(data_init, image_description, result, true);
        }
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &WpColorManagementOutputV1) {
        state.rini.color_management.outputs.retain(|(o, _)| o.id() != resource.id());
    }
}

// ---------------------------------------------------------------- surfaces

pub struct SurfaceData {
    surface: Weak<WlSurface>,
}

impl Dispatch2<WpColorManagementSurfaceV1, State> for SurfaceData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        resource: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        use wp_color_management_surface_v1::{Error, Request};
        let surface = self.surface.upgrade();
        match request {
            Request::Destroy => {}
            Request::SetImageDescription { image_description, render_intent } => {
                let Ok(surface) = surface else {
                    resource.post_error(Error::Inert, "the surface is gone");
                    return;
                };
                if render_intent != WEnum::Value(RenderIntent::Perceptual) {
                    resource.post_error(Error::RenderIntent, "only the perceptual rendering intent is supported");
                    return;
                }
                let description = image_description.data::<ImageDescriptionData>().and_then(|d| d.description.clone());
                let Some(description) = description else {
                    resource.post_error(Error::ImageDescription, "the image description isn't ready");
                    return;
                };
                set_pending(&surface, Some(description.color));
            }
            Request::UnsetImageDescription => match surface {
                Ok(surface) => set_pending(&surface, None),
                Err(_) => resource.post_error(Error::Inert, "the surface is gone"),
            },
            _ => {}
        }
    }

    fn destroyed(&self, _state: &mut State, _client: ClientId, _resource: &WpColorManagementSurfaceV1) {
        SURFACES.fetch_sub(1, Ordering::Relaxed);
        // As unset_image_description: with the surface's next commit.
        if let Ok(surface) = self.surface.upgrade() {
            claim(&surface, false);
            set_pending(&surface, None);
        }
    }
}

pub struct FeedbackData {
    surface: Weak<WlSurface>,
}

impl Dispatch2<WpColorManagementSurfaceFeedbackV1, State> for FeedbackData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_color_management_surface_feedback_v1::{Error, Request};
        let image_description = match request {
            Request::GetPreferred { image_description } | Request::GetPreferredParametric { image_description } => image_description,
            _ => return,
        };
        let Ok(surface) = self.surface.upgrade() else {
            resource.post_error(Error::Inert, "the surface is gone");
            return;
        };
        let preferred = state.preferred_description(&surface);
        // What was handed out is what it's told about from now on.
        if let Some(feedback) = state.rini.color_management.feedbacks.iter_mut().find(|f| f.resource.id() == resource.id()) {
            feedback.preferred = preferred.identity;
        }
        init_description(data_init, image_description, Ok(preferred), true);
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &WpColorManagementSurfaceFeedbackV1) {
        state.rini.color_management.feedbacks.retain(|f| f.resource.id() != resource.id());
    }
}

// ---------------------------------------------------------------- parametric creators

#[derive(Debug, Default)]
struct Builder {
    tf: Option<Tf>,
    primaries: Option<([i32; 8], Option<Named>)>,
    luminances: Option<[u32; 3]>,
    target_primaries: Option<[i32; 8]>,
    target_luminance: Option<[u32; 2]>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

#[derive(Default)]
pub struct CreatorData {
    builder: std::sync::Mutex<Builder>,
}

impl Dispatch2<WpImageDescriptionCreatorParamsV1, State> for CreatorData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        resource: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_image_description_creator_params_v1::{Error, Request};
        let mut b = self.builder.lock().unwrap();
        let already = |set: bool| {
            if set {
                resource.post_error(Error::AlreadySet, "already set");
            }
            set
        };
        match request {
            Request::Create { image_description } => {
                let (Some(tf), Some((primaries, primaries_named))) = (b.tf, b.primaries) else {
                    resource.post_error(Error::IncompleteSet, "a transfer function and primaries are needed");
                    return;
                };
                // Version 1 also held max_cll and max_fall to the mastering range; version 2
                // dropped that, and clients get it wrong, so neither version asks for it here.
                if let (Some(cll), Some(fall)) = (b.max_cll, b.max_fall)
                    && fall > cll
                {
                    resource.post_error(Error::InvalidLuminance, "max_fall is above max_cll");
                    return;
                }
                let params = Params {
                    tf,
                    primaries,
                    primaries_named,
                    luminances: b.luminances,
                    target_primaries: b.target_primaries,
                    target_luminance: b.target_luminance,
                    max_cll: b.max_cll,
                    max_fall: b.max_fall,
                };
                let result = Description::from_params(params).map_err(|msg| (Cause::Unsupported, msg));
                init_description(data_init, image_description, result, false);
            }
            Request::SetTfNamed { tf } => {
                if already(b.tf.is_some()) {
                    return;
                }
                match tf {
                    WEnum::Value(tf) if transfer_functions(resource.version()).contains(&tf) => b.tf = Some(Tf::Named(tf)),
                    _ => resource.post_error(Error::InvalidTf, "this transfer function isn't supported"),
                }
            }
            Request::SetTfPower { eexp } => {
                if already(b.tf.is_some()) {
                    return;
                }
                if (10_000..=100_000).contains(&eexp) {
                    b.tf = Some(Tf::Power(eexp));
                } else {
                    resource.post_error(Error::InvalidTf, "the exponent is from 1 to 10");
                }
            }
            Request::SetPrimariesNamed { primaries } => {
                if already(b.primaries.is_some()) {
                    return;
                }
                match primaries {
                    WEnum::Value(named) if let Some(p) = named_primaries(named) => b.primaries = Some((coords(&p), Some(named))),
                    _ => resource.post_error(Error::InvalidPrimariesNamed, "these primaries aren't supported"),
                }
            }
            Request::SetPrimaries { r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y } => {
                if !already(b.primaries.is_some()) {
                    b.primaries = Some(([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y], None));
                }
            }
            Request::SetLuminances { min_lum, max_lum, reference_lum } => {
                if already(b.luminances.is_some()) {
                    return;
                }
                let min = f64::from(min_lum) / 10_000.0;
                if f64::from(max_lum) <= min || f64::from(reference_lum) <= min {
                    resource.post_error(Error::InvalidLuminance, "the most and reference white must be above the least");
                    return;
                }
                b.luminances = Some([min_lum, max_lum, reference_lum]);
            }
            Request::SetMasteringDisplayPrimaries { r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y } => {
                if !already(b.target_primaries.is_some()) {
                    b.target_primaries = Some([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]);
                }
            }
            Request::SetMasteringLuminance { min_lum, max_lum } => {
                if already(b.target_luminance.is_some()) {
                    return;
                }
                if f64::from(max_lum) <= f64::from(min_lum) / 10_000.0 {
                    resource.post_error(Error::InvalidLuminance, "the most must be above the least");
                    return;
                }
                b.target_luminance = Some([min_lum, max_lum]);
            }
            Request::SetMaxCll { max_cll } => b.max_cll = Some(max_cll),
            Request::SetMaxFall { max_fall } => b.max_fall = Some(max_fall),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- image description objects

impl Dispatch2<WpImageDescriptionV1, State> for ImageDescriptionData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_image_description_v1::{Error, Request};
        if let Request::GetInformation { information } = request {
            let Some(description) = &self.description else {
                resource.post_error(Error::NotReady, "the image description isn't ready");
                return;
            };
            let Some(params) = description.params.as_ref().filter(|_| self.information) else {
                resource.post_error(Error::NoInformation, "this image description doesn't allow get_information");
                return;
            };
            let info = data_init.init(information, InfoData);
            // Its `done` destroys it, which can't happen while it's still being made: once this
            // request is through.
            let params = params.clone();
            state.rini.loop_handle.insert_idle(move |_| params.send_information(&info));
        }
    }
}

pub struct InfoData;

impl Dispatch2<WpImageDescriptionInfoV1, State> for InfoData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        _resource: &WpImageDescriptionInfoV1,
        _request: wp_image_description_info_v1::Request,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(tf: Tf, primaries: Primaries) -> Params {
        Params {
            tf,
            primaries: coords(&primaries),
            primaries_named: None,
            luminances: None,
            target_primaries: None,
            target_luminance: None,
            max_cll: None,
            max_fall: None,
        }
    }

    #[test]
    fn hdr10_as_clients_send_it() {
        // PQ in BT.2020 with its mastering metadata (Chromium, mpv, Vulkan's HDR10 swapchains).
        let mut hdr10 = params(Tf::Named(TransferFunction::St2084Pq), Primaries::BT2020);
        hdr10.target_luminance = Some([50, 1000]);
        hdr10.max_cll = Some(800);
        let color = hdr10.color().unwrap();
        assert_eq!((color.transfer, color.reference, color.peak), (Transfer::Pq, 203.0, 800.0));
        assert!(color.primaries.near(&Primaries::BT2020) && color.is_hdr() && !color.is_native());
        // Without any: white at 203 and highlights to 1000.
        let plain = params(Tf::Named(TransferFunction::St2084Pq), Primaries::BT2020).color().unwrap();
        assert_eq!((plain.reference, plain.peak), (203.0, UNSAID_PEAK));
        // HLG's white is 75% of its signal on a 1000 cd/m² display.
        let hlg = params(Tf::Named(TransferFunction::Hlg), Primaries::BT2020).color().unwrap();
        assert_eq!((hlg.max, hlg.reference, hlg.peak), (1000.0, 203.0, 1000.0));
        assert!((hlg.decode([0.75; 3])[1] - 1.0).abs() < 0.005);
    }

    #[test]
    fn plain_sdr_stays_plain() {
        for tf in [TransferFunction::Srgb, TransferFunction::Gamma22, TransferFunction::Bt1886, TransferFunction::CompoundPower24] {
            let color = params(Tf::Named(tf), Primaries::SRGB).color().unwrap();
            assert!(color.is_native() && !color.is_hdr(), "{tf:?}");
        }
        assert!(Params::sdr().color().unwrap().is_native());
        // Wider primaries, another gamma or linear light get converted.
        assert!(!params(Tf::Named(TransferFunction::Gamma22), Primaries::DISPLAY_P3).color().unwrap().is_native());
        assert!(!params(Tf::Named(TransferFunction::Gamma28), Primaries::SRGB).color().unwrap().is_native());
        assert!(!params(Tf::Named(TransferFunction::ExtLinear), Primaries::SRGB).color().unwrap().is_native());
        assert!(!params(Tf::Power(18_000), Primaries::SRGB).color().unwrap().is_native());
    }

    #[test]
    fn scrgb_white_is_203() {
        let color = Description::scrgb().color;
        let white = color.decode([HDR_REFERENCE / 80.0; 3]);
        assert!(white.iter().all(|v| (v - 1.0).abs() < 1e-9), "{white:?}");
        assert!(color.is_hdr() && !color.is_native());
    }

    #[test]
    fn nonsense_is_turned_down() {
        assert!(params(Tf::Named(TransferFunction::St240), Primaries::SRGB).color().is_err());
        let flat = Primaries { b: [0.47, 0.465], ..Primaries::SRGB };
        assert!(params(Tf::Named(TransferFunction::Gamma22), flat).color().is_err());
        assert!(transfer_functions(1).contains(&TransferFunction::Srgb) && !transfer_functions(2).contains(&TransferFunction::Srgb));
        assert!(named_primaries(Named::Cie1931Xyz).is_none());
    }

    #[test]
    fn coordinates_round_trip() {
        for (named, p) in NAMED {
            assert!(from_coords(coords(&p)).near(&p), "{named:?}");
            assert!(p.valid(), "{named:?}");
        }
        assert_eq!(coords(&Primaries::BT2020)[..2], [708_000, 292_000]);
    }

    #[test]
    fn a_monitor_in_hdr_says_what_it_does() {
        let panel = HdrDisplay::new(Primaries::DISPLAY_P3, 1107.1, 496.7, 0.0005);
        let params = Params::hdr(&panel);
        assert_eq!(params.luminances(), [50, 10_000, 203]);
        assert_eq!((params.target_luminance, params.max_cll, params.max_fall), (Some([5, 1107]), Some(1107), Some(497)));
        let color = params.color().unwrap();
        assert_eq!((color.peak, color.reference), (1107.0, 203.0));
        // Defaults by transfer function.
        assert_eq!(default_luminances(Tf::Named(TransferFunction::Gamma22)), [2000, 80, 80]);
        assert_eq!(default_luminances(Tf::Named(TransferFunction::Bt1886)), [100, 100, 100]);
    }
}
