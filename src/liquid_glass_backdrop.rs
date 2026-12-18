//! An authored UI-only underlay and two actual blurred views of that underlay.
//! Opaque atlas pixels stay separate from the tint painted by the caller.
//! No callbacks, external images, filesystem, clocks, or window state.

pub(crate) const MAX_BACKDROP_SIDE: usize = 384;
pub(crate) const MAX_BACKDROP_TEXELS: usize = 82_944;
const MAX_VIEWPORT_PX: u32 = 16_384;
const MAX_BLUR_RADIUS: usize = 12;
const BLUR_SIGMA_PT: [u32; 2] = [26, 35];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackdropRecipe {
    Pearl,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackdropLayer {
    Base,
    Frost,
    Float,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GlassTier {
    Frost,
    Float,
}

/// Tint is ordinary, unpremultiplied RGBA. A layer is usable only after
/// the caller has confirmed the corresponding current display texture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BackdropPaint {
    pub(crate) layer: Option<BackdropLayer>,
    pub(crate) tint_rgba: [u8; 4],
}

impl BackdropPaint {
    pub(crate) fn for_glass(
        tier: GlassTier,
        texture_ready: bool,
        reduce_transparency: bool,
    ) -> Self {
        if !texture_ready || reduce_transparency {
            return Self {
                layer: None,
                tint_rgba: [248, 250, 253, 255],
            };
        }
        let (layer, alpha) = match tier {
            GlassTier::Frost => (BackdropLayer::Frost, 181),
            GlassTier::Float => (BackdropLayer::Float, 148),
        };
        Self {
            layer: Some(layer),
            tint_rgba: [248, 250, 253, alpha],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackdropError {
    Viewport,
    Scale,
    TextureLimit,
    BlurResolution,
    Capacity,
}

impl std::fmt::Display for BackdropError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Viewport => "UI backdrop viewport is outside the bounded atlas profile",
            Self::Scale => {
                "UI backdrop needs a scale between 0.5 and 4.0 physical pixels per point"
            }
            Self::TextureLimit => "UI backdrop exceeds this renderer's texture size limit",
            Self::BlurResolution => "UI backdrop cannot resolve two different blur levels",
            Self::Capacity => "Could not reserve bounded UI backdrop buffers",
        })
    }
}

impl std::error::Error for BackdropError {}

/// Caller-supplied generation is only for a backing-geometry/DPI context
/// change, never for pointer interactions or repaint count. Physical
/// dimensions and effective pixels per point are quantized by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BackdropKey {
    recipe: BackdropRecipe,
    geometry_rev: u64,
    viewport_px: [u32; 2],
    pixels_per_point_milli: u32,
    size: [usize; 2],
    radii: [[usize; 2]; 2],
}

impl BackdropKey {
    pub(crate) fn new(
        recipe: BackdropRecipe,
        geometry_rev: u64,
        viewport_px: [u32; 2],
        pixels_per_point_milli: u32,
        native_texture_limit: u32,
    ) -> Result<Self, BackdropError> {
        if viewport_px.iter().any(|&v| v == 0 || v > MAX_VIEWPORT_PX) {
            return Err(BackdropError::Viewport);
        }
        if !(500..=4000).contains(&pixels_per_point_milli) {
            return Err(BackdropError::Scale);
        }
        let long_axis = usize::from(viewport_px[1] > viewport_px[0]);
        let short_axis = 1 - long_axis;
        let major = u64::from(viewport_px[long_axis]);
        let minor = u64::from(viewport_px[short_axis]);
        // At most a texel per four logical points; keep the exact aspect
        // ratio to within a single atlas texel on the shorter axis.
        let mut long =
            (major * 1000 / (4 * u64::from(pixels_per_point_milli))).min(MAX_BACKDROP_SIDE as u64);
        let short = loop {
            let short = (minor * long + major / 2) / major;
            if long < 32 || short < 16 {
                return Err(BackdropError::Viewport);
            }
            if short * long <= MAX_BACKDROP_TEXELS as u64 {
                break short;
            }
            long -= 1;
        };
        if long > u64::from(native_texture_limit) {
            return Err(BackdropError::TextureLimit);
        }
        let mut size = [0; 2];
        size[long_axis] = long as usize;
        size[short_axis] = short as usize;

        let radii = BLUR_SIGMA_PT.map(|target| {
            std::array::from_fn(|axis| {
                discrete_radius(
                    u64::from(target) * u64::from(pixels_per_point_milli) * size[axis] as u64,
                    u64::from(viewport_px[axis]) * 1000,
                )
            })
        });
        if radii[0] == radii[1] {
            return Err(BackdropError::BlurResolution);
        }
        Ok(Self {
            recipe,
            geometry_rev,
            viewport_px,
            pixels_per_point_milli,
            size,
            radii,
        })
    }
}

/// Three identical discrete box passes have variance r(r+1). Choose the
/// nearest variance in exact rational atlas coordinates; larger levels
/// cannot rank below smaller levels. All products fit in u64 by key bounds.
fn discrete_radius(target_num: u64, target_den: u64) -> usize {
    let want = target_num * target_num;
    let unit = target_den * target_den;
    let mut best = 1;
    let mut error = (2 * unit).abs_diff(want);
    for r in 2..=MAX_BLUR_RADIUS {
        let q = (r * (r + 1)) as u64 * unit;
        let e = q.abs_diff(want);
        if e < error {
            (best, error) = (r, e);
        }
    }
    best
}

pub(crate) struct BackdropAtlas {
    size: [usize; 2],
    rgba: [Vec<u8>; 3],
}

impl BackdropAtlas {
    pub(crate) fn size(&self) -> [usize; 2] {
        self.size
    }

    pub(crate) fn rgba(&self, layer: BackdropLayer) -> &[u8] {
        &self.rgba[match layer {
            BackdropLayer::Base => 0,
            BackdropLayer::Frost => 1,
            BackdropLayer::Float => 2,
        }]
    }

    fn build(key: BackdropKey) -> Result<Self, BackdropError> {
        let [w, h] = key.size;
        let n = w
            .checked_mul(h)
            .filter(|&n| n <= MAX_BACKDROP_TEXELS)
            .ok_or(BackdropError::Capacity)?;
        let bytes = n.checked_mul(4).ok_or(BackdropError::Capacity)?;
        let mut base = reserve(bytes)?;
        for row in 0..h {
            for col in 0..w {
                let rgb = match key.recipe {
                    BackdropRecipe::Pearl => pearl(w, h, col, row),
                };
                base.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        let mut a = reserve(n)?;
        a.resize(n, [0; 3]);
        let mut b = reserve(n)?;
        b.resize(n, [0; 3]);
        let frost = blurred(&base, &mut a, &mut b, key.size, key.radii[0])?;
        let float = blurred(&base, &mut a, &mut b, key.size, key.radii[1])?;
        Ok(Self {
            size: key.size,
            rgba: [base, frost, float],
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CacheUpdate {
    Reused,
    Rebuilt,
}

/// One retained atlas. A failed rebuild never exposes an old result under
/// a different key. Schedule resizing/debounce externally; no callbacks or
/// repaints are started in this leaf. Draw-only frames can use atlas(key).
#[derive(Default)]
pub(crate) struct BackdropCache {
    entry: Option<(BackdropKey, BackdropAtlas)>,
}

impl BackdropCache {
    pub(crate) fn prepare(&mut self, key: BackdropKey) -> Result<CacheUpdate, BackdropError> {
        if self.atlas(key).is_some() {
            return Ok(CacheUpdate::Reused);
        }
        let atlas = BackdropAtlas::build(key)?;
        self.entry = Some((key, atlas));
        Ok(CacheUpdate::Rebuilt)
    }

    pub(crate) fn atlas(&self, key: BackdropKey) -> Option<&BackdropAtlas> {
        self.entry
            .as_ref()
            .filter(|(candidate, _)| *candidate == key)
            .map(|(_, atlas)| atlas)
    }

    pub(crate) fn clear(&mut self) {
        self.entry = None;
    }
}

fn reserve<T>(count: usize) -> Result<Vec<T>, BackdropError> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(count)
        .map_err(|_| BackdropError::Capacity)?;
    Ok(result)
}

/// Coordinates of the ordinary pearl chassis, common to Base and all
/// glass. Two quiet side bays, a central lit field and a lower shelf;
/// no tiles, borrowed artwork, or foreground-content-dependent colors.
fn pearl(w: usize, h: usize, x: usize, y: usize) -> [u8; 3] {
    let u = (2 * x + 1) * 1000 / (2 * w);
    let v = (2 * y + 1) * 1000 / (2 * h);
    let mut color = match v {
        0..=56 => [245, 249, 253],
        57..=594 => [239, 245, 252],
        595..=625 => [230, 240, 251],
        _ => [245, 249, 254],
    };
    if (57..=594).contains(&v) {
        if u < 183 {
            color = [220, 232, 247];
        } else if u >= 735 {
            color = [223, 233, 247];
        }
    }
    // Broad quiet lighting accent, no repeating grooves or grain. Widen
    // the field at the centre, with a single tonal lift on the side bays.
    let center = 480usize.saturating_sub(u.abs_diff(508));
    let elevation = 300usize.saturating_sub(v.abs_diff(258));
    let lift = ((center + elevation) / 113) as u8;
    color.map(|x: u8| x.saturating_add(lift))
}

fn blurred(
    base: &[u8],
    a: &mut [[u16; 3]],
    b: &mut [[u16; 3]],
    size: [usize; 2],
    [horizontal, vertical]: [usize; 2],
) -> Result<Vec<u8>, BackdropError> {
    // Blur the exact emitted Base codes, not a second unrelated gradient.
    for (linear, rgba) in a.iter_mut().zip(base.chunks_exact(4)) {
        *linear = [
            SRGB_TO_LINEAR[rgba[0] as usize],
            SRGB_TO_LINEAR[rgba[1] as usize],
            SRGB_TO_LINEAR[rgba[2] as usize],
        ];
    }
    for _ in 0..3 {
        blur_axis(a, b, size, horizontal, false);
        blur_axis(b, a, size, vertical, true);
    }
    let mut rgba = reserve(base.len())?;
    for &[r, g, b] in a.iter() {
        rgba.extend_from_slice(&[encode_linear(r), encode_linear(g), encode_linear(b), 255]);
    }
    Ok(rgba)
}

fn blur_axis(
    src: &[[u16; 3]],
    dst: &mut [[u16; 3]],
    [w, h]: [usize; 2],
    radius: usize,
    vertical: bool,
) {
    let (length, lines, stride, line_advance) = if vertical { (h, w, w, 1) } else { (w, h, 1, w) };
    let width = 2 * radius + 1;
    for line in 0..lines {
        let start = line * line_advance;
        let at = |i| src[start + i * stride];
        let mut sum = [0_u32; 3];
        for i in 0..width {
            for (s, x) in sum
                .iter_mut()
                .zip(at(i.saturating_sub(radius).min(length - 1)))
            {
                *s += u32::from(x);
            }
        }
        for i in 0..length {
            dst[start + i * stride] = sum.map(|s| ((s + radius as u32) / width as u32) as u16);
            let add = at((i + radius + 1).min(length - 1));
            let sub = at(i.saturating_sub(radius));
            for c in 0..3 {
                sum[c] = sum[c] + u32::from(add[c]) - u32::from(sub[c]);
            }
        }
    }
}

/// Nearest representable sRGB8 code in the rounded linear16 table. With
/// exact integers, construction is reproducible without a platform pow().
fn encode_linear(linear: u16) -> u8 {
    match SRGB_TO_LINEAR.binary_search(&linear) {
        Ok(i) => i as u8,
        Err(i) if i == 0 => 0,
        Err(i) if i == SRGB_TO_LINEAR.len() => 255,
        Err(i) => {
            if linear - SRGB_TO_LINEAR[i - 1] < SRGB_TO_LINEAR[i] - linear {
                (i - 1) as u8
            } else {
                i as u8
            }
        }
    }
}

// Rounded u16 samples of the usual sRGB transfer into linear intensity.
// x=c/255: x/12.92 if x<=0.04045, otherwise ((x+0.055)/1.055)^2.4.
const SRGB_TO_LINEAR: [u16; 256] = [
    0, 20, 40, 60, 80, 99, 119, 139, 159, 179, 199, 219, 241, 264, 288, 313, 340, 367, 396, 427,
    458, 491, 526, 562, 599, 637, 677, 718, 761, 805, 851, 898, 947, 997, 1048, 1101, 1156, 1212,
    1270, 1330, 1391, 1453, 1517, 1583, 1651, 1720, 1790, 1863, 1937, 2013, 2090, 2170, 2250, 2333,
    2418, 2504, 2592, 2681, 2773, 2866, 2961, 3058, 3157, 3258, 3360, 3464, 3570, 3678, 3788, 3900,
    4014, 4129, 4247, 4366, 4488, 4611, 4736, 4864, 4993, 5124, 5257, 5392, 5530, 5669, 5810, 5953,
    6099, 6246, 6395, 6547, 6700, 6856, 7014, 7174, 7335, 7500, 7666, 7834, 8004, 8177, 8352, 8528,
    8708, 8889, 9072, 9258, 9445, 9635, 9828, 10022, 10219, 10417, 10619, 10822, 11028, 11235,
    11446, 11658, 11873, 12090, 12309, 12530, 12754, 12980, 13209, 13440, 13673, 13909, 14146,
    14387, 14629, 14874, 15122, 15371, 15623, 15878, 16135, 16394, 16656, 16920, 17187, 17456,
    17727, 18001, 18277, 18556, 18837, 19121, 19407, 19696, 19987, 20281, 20577, 20876, 21177,
    21481, 21787, 22096, 22407, 22721, 23038, 23357, 23678, 24002, 24329, 24658, 24990, 25325,
    25662, 26001, 26344, 26688, 27036, 27386, 27739, 28094, 28452, 28813, 29176, 29542, 29911,
    30282, 30656, 31033, 31412, 31794, 32179, 32567, 32957, 33350, 33745, 34143, 34544, 34948,
    35355, 35764, 36176, 36591, 37008, 37429, 37852, 38278, 38706, 39138, 39572, 40009, 40449,
    40891, 41337, 41785, 42236, 42690, 43147, 43606, 44069, 44534, 45002, 45473, 45947, 46423,
    46903, 47385, 47871, 48359, 48850, 49344, 49841, 50341, 50844, 51349, 51858, 52369, 52884,
    53401, 53921, 54445, 54971, 55500, 56032, 56567, 57105, 57646, 58190, 58737, 59287, 59840,
    60396, 60955, 61517, 62082, 62650, 63221, 63795, 64372, 64952, 65535,
];
