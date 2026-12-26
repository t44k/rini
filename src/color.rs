//! Colour maths for HDR: transfer functions, primaries, the highlights' roll-off and what a
//! monitor is told about the picture (`HDR_OUTPUT_METADATA`).
//!
//! In HDR the scene is composed as it always is, in the monitor's own primaries and gamma 2.2
//! with 1.0 for SDR white, only that highlights may go past 1.0. The last pass (`render::hdr`)
//! turns that into PQ and BT.2020. The shaders do the same sums on the GPU; these are what the
//! tests hold them to.

/// What PQ's 1.0 stands for, in cd/m².
pub const PQ_PEAK: f64 = 10_000.0;
/// The gamma SDR is composed in and panels show it with.
pub const SDR_GAMMA: f64 = 2.2;
/// White in HDR content unless it says otherwise (BT.2408), in cd/m².
pub const HDR_REFERENCE: f64 = 203.0;
/// Highlights are left alone up to this much of what the target can show, and squeezed above.
pub const KNEE: f64 = 0.85;

pub type Mat3 = [[f64; 3]; 3];

pub fn mul(a: Mat3, b: Mat3) -> Mat3 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

pub fn apply(m: Mat3, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| (0..3).map(|k| m[i][k] * v[k]).sum())
}

fn invert(m: Mat3) -> Mat3 {
    let cofactor = |r: usize, c: usize| {
        let (r1, r2, c1, c2) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        m[r1][c1] * m[r2][c2] - m[r1][c2] * m[r2][c1]
    };
    let det: f64 = (0..3).map(|c| m[0][c] * cofactor(0, c)).sum();
    std::array::from_fn(|i| std::array::from_fn(|j| cofactor(j, i) / det))
}

/// Column-major, as GLSL takes it.
pub fn to_gl(m: Mat3) -> [f32; 9] {
    std::array::from_fn(|i| m[i % 3][i / 3] as f32)
}

// ---------------------------------------------------------------- primaries

/// The colours red, green, blue and white stand for: CIE 1931 x and y.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Primaries {
    pub r: [f64; 2],
    pub g: [f64; 2],
    pub b: [f64; 2],
    pub w: [f64; 2],
}

const D65: [f64; 2] = [0.3127, 0.3290];
const ILLUMINANT_C: [f64; 2] = [0.310, 0.316];

impl Primaries {
    pub const SRGB: Primaries = Primaries { r: [0.64, 0.33], g: [0.30, 0.60], b: [0.15, 0.06], w: D65 };
    pub const BT2020: Primaries = Primaries { r: [0.708, 0.292], g: [0.170, 0.797], b: [0.131, 0.046], w: D65 };
    pub const DISPLAY_P3: Primaries = Primaries { r: [0.680, 0.320], g: [0.265, 0.690], b: [0.150, 0.060], w: D65 };
    /// The rest of H.273's, as wp_color_management names them.
    pub const DCI_P3: Primaries = Primaries { w: [0.314, 0.351], ..Primaries::DISPLAY_P3 };
    pub const PAL_M: Primaries = Primaries { r: [0.67, 0.33], g: [0.21, 0.71], b: [0.14, 0.08], w: ILLUMINANT_C };
    pub const PAL: Primaries = Primaries { r: [0.64, 0.33], g: [0.29, 0.60], b: [0.15, 0.06], w: D65 };
    pub const NTSC: Primaries = Primaries { r: [0.630, 0.340], g: [0.310, 0.595], b: [0.155, 0.070], w: D65 };
    pub const GENERIC_FILM: Primaries = Primaries { r: [0.681, 0.319], g: [0.243, 0.692], b: [0.145, 0.049], w: ILLUMINANT_C };
    pub const ADOBE_RGB: Primaries = Primaries { r: [0.64, 0.33], g: [0.21, 0.71], b: [0.15, 0.06], w: D65 };

    /// The same as `other` but for rounding (a client's coordinates come in millionths).
    pub fn near(&self, other: &Primaries) -> bool {
        let (a, b) = ([self.r, self.g, self.b, self.w], [other.r, other.g, other.b, other.w]);
        a.iter().flatten().zip(b.iter().flatten()).all(|(a, b)| (a - b).abs() < 1e-3)
    }

    /// Whether these can be used: every y above 0 and the three not on one line (a monitor's
    /// EDID, or a client, may say anything).
    pub fn valid(&self) -> bool {
        let points = [self.r, self.g, self.b, self.w];
        let area = (self.g[0] - self.r[0]) * (self.b[1] - self.r[1]) - (self.b[0] - self.r[0]) * (self.g[1] - self.r[1]);
        points.iter().flatten().all(|v| v.is_finite()) && points.iter().all(|p| p[1] > 1e-3) && area.abs() > 1e-3
    }

    fn to_xyz(self) -> Mat3 {
        let xyz = |[x, y]: [f64; 2]| [x / y, 1.0, (1.0 - x - y) / y];
        let (r, g, b) = (xyz(self.r), xyz(self.g), xyz(self.b));
        let columns: Mat3 = std::array::from_fn(|i| [r[i], g[i], b[i]]);
        let s = apply(invert(columns), xyz(self.w));
        std::array::from_fn(|i| std::array::from_fn(|j| columns[i][j] * s[j]))
    }
}

/// Takes linear light in `from`'s primaries to `to`'s. White stays white (Bradford), so greys
/// are the same everywhere whatever white point a panel claims.
pub fn convert(from: Primaries, to: Primaries) -> Mat3 {
    const BRADFORD: Mat3 = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
    let white = |p: Primaries| apply(BRADFORD, [p.w[0] / p.w[1], 1.0, (1.0 - p.w[0] - p.w[1]) / p.w[1]]);
    let (a, b) = (white(from), white(to));
    let scale: Mat3 = std::array::from_fn(|i| std::array::from_fn(|j| if i == j { b[i] / a[i] } else { 0.0 }));
    let adapt = mul(invert(BRADFORD), mul(scale, BRADFORD));
    mul(invert(to.to_xyz()), mul(adapt, from.to_xyz()))
}

// ---------------------------------------------------------------- transfer functions

/// PQ's signal (0 to 1) for a luminance in cd/m² (SMPTE ST 2084).
pub fn pq_encode(nits: f64) -> f64 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 4096.0 * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 4096.0 * 32.0;
    const C3: f64 = 2392.0 / 4096.0 * 32.0;
    let y = (nits / PQ_PEAK).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

/// The luminance in cd/m² of a PQ signal.
pub fn pq_decode(signal: f64) -> f64 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 4096.0 * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 4096.0 * 32.0;
    const C3: f64 = 2392.0 / 4096.0 * 32.0;
    let e = signal.clamp(0.0, 1.0).powf(1.0 / M2);
    ((e - C1).max(0.0) / (C2 - C3 * e)).powf(1.0 / M1) * PQ_PEAK
}

/// The light in the scene (0 to 1) behind an HLG signal (BT.2100's inverse OETF).
pub fn hlg_scene(signal: f64) -> f64 {
    const A: f64 = 0.178_832_77;
    const B: f64 = 0.284_668_92;
    const C: f64 = 0.559_910_73;
    let v = signal.clamp(0.0, 1.0);
    if v <= 0.5 { v * v / 3.0 } else { (((v - C) / A).exp() + B) / 12.0 }
}

/// The exponent HLG is shown with on a display this bright (BT.2100).
pub fn hlg_gamma(peak: f64) -> f64 {
    1.2 + 0.42 * (peak.max(1.0) / 1000.0).log10()
}

/// How a picture's numbers turn into light.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transfer {
    /// A pure power (gamma 2.2, or what a client says).
    Power(f64),
    /// sRGB's own curve, with its straight part near black.
    Srgb,
    Pq,
    Hlg,
    /// Light itself, past 1.0 too.
    Linear,
}

// ---------------------------------------------------------------- a picture's colours

/// What a picture's numbers mean: an image description (wp_color_management), reduced to what
/// drawing it needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContentColor {
    pub transfer: Transfer,
    pub primaries: Primaries,
    /// The luminance of 1.0 (PQ's is always 10 000), and of its white, in cd/m².
    pub max: f64,
    pub reference: f64,
    /// The brightest the picture gets, in cd/m².
    pub peak: f64,
}

impl ContentColor {
    /// HDR10: PQ in BT.2020, white at 203 and highlights up to `peak`.
    pub fn pq(peak: f64) -> ContentColor {
        ContentColor { transfer: Transfer::Pq, primaries: Primaries::BT2020, max: PQ_PEAK, reference: HDR_REFERENCE, peak }
    }

    /// Goes past white: needs a monitor in HDR to show all of it.
    pub fn is_hdr(&self) -> bool {
        self.peak > self.reference * 1.01
    }

    /// What SDR apps send anyway (sRGB's primaries, a display's gamma, nothing past white): drawn
    /// as it is, as a surface that says nothing is, so the desktop looks the same with colour
    /// management as without.
    pub fn is_native(&self) -> bool {
        let gamma = match self.transfer {
            Transfer::Srgb => true,
            Transfer::Power(g) => (2.1..=2.5).contains(&g),
            _ => false,
        };
        gamma && self.primaries.near(&Primaries::SRGB) && !self.is_hdr()
    }

    /// `to_scene` as the surface shaders take it.
    pub fn shader(&self, target: ColorTarget) -> ShaderColor {
        let (transfer, power) = match self.transfer {
            Transfer::Power(g) => (1.0, g),
            Transfer::Srgb => (2.0, 1.0),
            Transfer::Pq => (3.0, 1.0),
            Transfer::Hlg => (4.0, 1.0),
            Transfer::Linear => (5.0, 1.0),
        };
        ShaderColor {
            transfer,
            power: power as f32,
            scale: self.scale() as f32,
            hlg_gamma: hlg_gamma(self.max) as f32,
            to_target: to_gl(convert(self.primaries, target.primaries)),
            content_headroom: self.headroom() as f32,
            target_headroom: target.headroom as f32,
            floor: if target.headroom > 1.0 { 0.0 } else { 1.0 },
        }
    }

    /// What 1.0 in light is worth, against its white.
    pub fn scale(&self) -> f64 {
        let max = if self.transfer == Transfer::Pq { PQ_PEAK } else { self.max };
        max / self.reference.max(1.0)
    }

    /// The brightest it gets, against its white.
    pub fn headroom(&self) -> f64 {
        (self.peak / self.reference.max(1.0)).max(1.0)
    }

    /// Its numbers as light in its own primaries, 1.0 being its white.
    pub fn decode(&self, rgb: [f64; 3]) -> [f64; 3] {
        let signed = |v: f64, f: &dyn Fn(f64) -> f64| v.signum() * f(v.abs());
        let scale = self.scale();
        match self.transfer {
            Transfer::Power(g) => rgb.map(|v| signed(v, &|v| v.powf(g)) * scale),
            Transfer::Srgb => rgb.map(|v| signed(v, &|v| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }) * scale),
            Transfer::Pq => rgb.map(|v| pq_decode(v) / self.reference.max(1.0)),
            Transfer::Hlg => {
                let scene = rgb.map(hlg_scene);
                let y = 0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2];
                let gain = y.max(1e-6).powf(hlg_gamma(self.max) - 1.0) * scale;
                scene.map(|v| v * gain)
            }
            Transfer::Linear => rgb.map(|v| v * scale),
        }
    }
}

/// What a surface's colours are converted to: an output's scene, in its primaries and gamma 2.2,
/// with 1.0 for SDR white and room for `headroom` (in light) above it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorTarget {
    pub primaries: Primaries,
    pub headroom: f64,
}

impl Default for ColorTarget {
    fn default() -> Self {
        ColorTarget::SDR
    }
}

impl ColorTarget {
    /// A monitor that says nothing about its colours: sRGB, as SDR apps take them to be.
    pub const SDR: ColorTarget = ColorTarget { primaries: Primaries::SRGB, headroom: 1.0 };

}

/// `to_scene` for the GPU: what the surface shaders' uniforms are made of.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaderColor {
    /// 1 a power, 2 sRGB's curve, 3 PQ, 4 HLG, 5 linear.
    pub transfer: f32,
    pub power: f32,
    /// What 1.0 of its light is worth against its white (`ContentColor::scale`).
    pub scale: f32,
    pub hlg_gamma: f32,
    /// Its primaries to the target's, column-major.
    pub to_target: [f32; 9],
    pub content_headroom: f32,
    pub target_headroom: f32,
    /// 1: nothing below 0 (an SDR target can't hold colours outside its primaries).
    pub floor: f32,
}

/// Squeezes highlights into what the target can show: `v` as it is up to the knee, then bent so
/// that `content` (the brightest there is) lands on `target`. All against white.
pub fn roll_off(v: f64, content: f64, target: f64) -> f64 {
    let knee = KNEE * target;
    if content <= target || v <= knee {
        return v.min(target);
    }
    let room = target - knee;
    let range = (content - knee) / room;
    let t = (v - knee) / room;
    (knee + room * t * (1.0 + t / (range * range)) / (1.0 + t)).min(target)
}

/// A surface's colour as the scene holds it: `target`'s primaries, gamma 2.2, 1.0 for SDR white
/// and up to `headroom` (in light) above it. Colours outside the primaries come out negative on
/// a channel when `headroom` leaves room for them, and are cut to 0 on an SDR target.
pub fn to_scene(content: &ContentColor, rgb: [f64; 3], target: Primaries, headroom: f64) -> [f64; 3] {
    let light = apply(convert(content.primaries, target), content.decode(rgb));
    let top = light.iter().copied().fold(0.0, f64::max);
    let gain = if top > 0.0 { roll_off(top, content.headroom(), headroom) / top } else { 1.0 };
    let floor = if headroom > 1.0 { f64::MIN } else { 0.0 };
    light.map(|v| (v * gain).max(floor)).map(|v| v.signum() * v.abs().powf(1.0 / SDR_GAMMA))
}

// ---------------------------------------------------------------- the last pass

/// What the last pass needs to know about the monitor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputColor {
    /// The monitor's own (from its EDID): SDR colours look as they do without HDR.
    pub primaries: Primaries,
    /// The brightest it gets, in cd/m².
    pub peak: f64,
    /// Where SDR white goes, in cd/m².
    pub white: f64,
}

impl OutputColor {
    /// How far above SDR white highlights can go.
    pub fn headroom(&self) -> f64 {
        (self.peak / self.white.max(1.0)).max(1.0)
    }

    /// The scene's colour as it goes to the monitor: PQ in BT.2020.
    pub fn encode(&self, scene: [f64; 3]) -> [f64; 3] {
        let light = scene.map(|v| v.signum() * v.abs().powf(SDR_GAMMA));
        apply(convert(self.primaries, Primaries::BT2020), light).map(|v| pq_encode((v * self.white).clamp(0.0, self.peak)))
    }
}

/// The kernel's `struct hdr_output_metadata`: static metadata type 1 (CTA-861-G).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HdrOutputMetadata {
    metadata_type: u32,
    eotf: u8,
    infoframe_type: u8,
    /// Red, green, blue and white, x and y in steps of 0.00002.
    primaries: [[u16; 2]; 4],
    /// cd/m², and steps of 0.0001 cd/m² for the darkest.
    max_mastering: u16,
    min_mastering: u16,
    max_cll: u16,
    max_fall: u16,
}

impl HdrOutputMetadata {
    /// PQ, for a picture as bright as the monitor gets: it has nothing left to squeeze itself.
    pub fn pq(primaries: Primaries, peak: f64, average: f64, darkest: f64) -> HdrOutputMetadata {
        let coded = |p: [f64; 2]| p.map(|v| (v * 50_000.0).round().clamp(0.0, 50_000.0) as u16);
        let nits = |v: f64| v.round().clamp(1.0, 65_535.0) as u16;
        HdrOutputMetadata {
            metadata_type: 0,
            eotf: 2,
            infoframe_type: 0,
            primaries: [primaries.r, primaries.g, primaries.b, primaries.w].map(coded),
            max_mastering: nits(peak),
            min_mastering: (darkest * 10_000.0).round().clamp(0.0, 65_535.0) as u16,
            max_cll: nits(peak),
            max_fall: nits(average.min(peak)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f64, b: f64, tolerance: f64) {
        assert!((a - b).abs() <= tolerance, "{a} isn't {b} (within {tolerance})");
    }

    fn all_near(a: [f64; 3], b: [f64; 3], tolerance: f64) {
        for (a, b) in a.into_iter().zip(b) {
            near(a, b, tolerance);
        }
    }

    /// The laptop's panel, from its EDID.
    const PANEL: Primaries = Primaries { r: [0.6807, 0.3184], g: [0.2197, 0.7246], b: [0.1426, 0.0391], w: [0.3135, 0.3291] };

    #[test]
    fn pq_as_published() {
        // BT.2408's table: 58% is HDR's reference white, 75% is 1000 cd/m².
        near(pq_encode(0.0), 0.0, 1e-6);
        near(pq_encode(100.0), 0.5081, 1e-4);
        near(pq_encode(203.0), 0.5807, 1e-4);
        near(pq_encode(1000.0), 0.7518, 1e-4);
        near(pq_encode(10_000.0), 1.0, 1e-9);
        for nits in [0.01, 1.0, 149.0, 496.0, 1107.0] {
            near(pq_decode(pq_encode(nits)), nits, nits * 1e-6);
        }
    }

    #[test]
    fn hlg_as_published() {
        near(hlg_scene(0.5), 1.0 / 12.0, 1e-6);
        near(hlg_scene(1.0), 1.0, 1e-6);
        near(hlg_gamma(1000.0), 1.2, 1e-9);
        // BT.2408: HLG's reference white is 75% signal, 203 cd/m² on a 1000 cd/m² display.
        let hlg = ContentColor { transfer: Transfer::Hlg, primaries: Primaries::BT2020, max: 1000.0, reference: 203.0, peak: 1000.0 };
        all_near(hlg.decode([0.75; 3]), [1.0; 3], 0.005);
        all_near(hlg.decode([1.0; 3]), [1000.0 / 203.0; 3], 1e-6);
    }

    #[test]
    fn primaries_convert() {
        // BT.2087's matrix from BT.709 to BT.2020.
        let m = convert(Primaries::SRGB, Primaries::BT2020);
        all_near(m[0], [0.6274, 0.3293, 0.0433], 2e-4);
        all_near(m[1], [0.0691, 0.9195, 0.0114], 2e-4);
        all_near(m[2], [0.0164, 0.0880, 0.8956], 2e-4);
        // White stays white whatever the white points, and there and back is where it was.
        let panel = convert(PANEL, Primaries::BT2020);
        all_near(apply(panel, [1.0; 3]), [1.0; 3], 1e-9);
        let back = mul(convert(Primaries::BT2020, PANEL), panel);
        all_near(apply(back, [0.2, 0.5, 0.9]), [0.2, 0.5, 0.9], 1e-9);
        assert_eq!(to_gl([[1.0, 2.0, 3.0], [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]]), [1.0, 4.0, 7.0, 2.0, 5.0, 8.0, 3.0, 6.0, 9.0]);
    }

    #[test]
    fn nonsense_primaries_are_turned_down() {
        assert!(PANEL.valid() && Primaries::SRGB.valid());
        assert!(!Primaries { r: [0.0; 2], g: [0.0; 2], b: [0.0; 2], w: [0.0; 2] }.valid());
        assert!(!Primaries { b: [0.47, 0.465], ..Primaries::SRGB }.valid(), "on one line");
        assert!(!Primaries { w: [f64::NAN, 0.3], ..Primaries::SRGB }.valid());
    }

    #[test]
    fn highlights_roll_off() {
        // Fits: untouched.
        assert_eq!(roll_off(3.0, 4.9, 7.4), 3.0);
        // Doesn't: the same below the knee, the brightest on the limit, in order between.
        let (content, target) = (4.9, 2.0);
        assert_eq!(roll_off(1.0, content, target), 1.0);
        near(roll_off(content, content, target), target, 1e-9);
        assert_eq!(roll_off(50.0, content, target), target);
        let steps: Vec<f64> = (0..=49).map(|i| roll_off(f64::from(i) / 10.0, content, target)).collect();
        assert!(steps.windows(2).all(|w| w[1] > w[0]), "{steps:?}");
        // On an SDR target white stays nearly white.
        let white = roll_off(1.0, content, 1.0).powf(1.0 / SDR_GAMMA);
        assert!(white > 0.95 && white < 1.0, "{white}");
    }

    #[test]
    fn sdr_goes_out_at_its_white() {
        let out = OutputColor { primaries: PANEL, peak: 1107.0, white: 149.0 };
        near(out.headroom(), 7.43, 0.01);
        all_near(out.encode([1.0; 3]), [pq_encode(149.0); 3], 1e-6);
        all_near(out.encode([0.0; 3]), [pq_encode(0.0); 3], 1e-9);
        // Mid grey by the panel's gamma.
        all_near(out.encode([0.5; 3]), [pq_encode(149.0 * 0.5f64.powf(2.2)); 3], 1e-6);
        // Never past what the monitor does.
        all_near(out.encode([9.0; 3]), [pq_encode(1107.0); 3], 1e-9);
    }

    #[test]
    fn hdr_comes_through_the_scene() {
        // At the content's own white level a PQ picture arrives as it was sent, colours outside
        // the panel's primaries too.
        let content = ContentColor::pq(1000.0);
        let out = OutputColor { primaries: PANEL, peak: 1107.0, white: HDR_REFERENCE };
        for rgb in [[0.58, 0.58, 0.58], [0.7, 0.4, 0.2], [0.1, 0.7, 0.3], [0.3, 0.2, 0.65]] {
            let scene = to_scene(&content, rgb, PANEL, out.headroom());
            all_near(out.encode(scene), rgb, 1e-3);
        }
        // A red brighter than the panel's own can get stops there, its hue kept.
        let scene = to_scene(&content, [0.75, 0.2, 0.2], PANEL, out.headroom());
        near(scene[0].powf(SDR_GAMMA), out.headroom(), 1e-9);
        assert!(content.is_hdr() && !ContentColor::pq(203.0).is_hdr());
        // On an SDR monitor it stays inside 0 to 1.
        let sdr = to_scene(&content, [0.75, 0.2, 0.1], PANEL, 1.0);
        assert!(sdr.iter().all(|v| (0.0..=1.0).contains(v)), "{sdr:?}");
    }

    #[test]
    fn sdr_content_stays_what_it_was() {
        let plain = ContentColor { transfer: Transfer::Power(2.2), primaries: PANEL, max: 80.0, reference: 80.0, peak: 80.0 };
        all_near(to_scene(&plain, [0.2, 0.5, 0.8], PANEL, 1.0), [0.2, 0.5, 0.8], 1e-6);
        // scRGB: 1.0 is 80 cd/m², white at 203.
        let scrgb = ContentColor { transfer: Transfer::Linear, primaries: Primaries::SRGB, max: 80.0, reference: 203.0, peak: 1000.0 };
        all_near(scrgb.decode([203.0 / 80.0; 3]), [1.0; 3], 1e-9);
    }

    #[test]
    fn metadata_as_the_kernel_wants_it() {
        assert_eq!(std::mem::size_of::<HdrOutputMetadata>(), 32);
        assert_eq!(std::mem::offset_of!(HdrOutputMetadata, eotf), 4);
        assert_eq!(std::mem::offset_of!(HdrOutputMetadata, primaries), 6);
        assert_eq!(std::mem::offset_of!(HdrOutputMetadata, max_mastering), 22);
        assert_eq!(std::mem::offset_of!(HdrOutputMetadata, max_fall), 28);
        let m = HdrOutputMetadata::pq(Primaries::BT2020, 1107.1, 496.7, 0.0005);
        assert_eq!((m.eotf, m.max_mastering, m.max_cll, m.max_fall, m.min_mastering), (2, 1107, 1107, 497, 5));
        assert_eq!(m.primaries[0], [35_400, 14_600]);
        assert_eq!(m.primaries[3], [15_635, 16_450]);
    }
}
