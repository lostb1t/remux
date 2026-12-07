//! Background for [`CollectionPosterLayout::Duotone`] covers.
//!
//! A soft colour mesh in the cover's palette, a few member posters as
//! full-height vertical slices recoloured into that palette (blended part of
//! the way back to their own colours so they stay recognisable), darkened,
//! a left-to-right scrim and a soft dark pool behind the title. With fewer
//! than two posters the cover is the mesh alone.
//!
//! Everything is drawn analytically (no blur passes), so a cover costs a few
//! passes over the canvas plus the poster resizes.
//!
//! [`CollectionPosterLayout::Duotone`]: crate::sdks::remux::CollectionPosterLayout::Duotone

use image::{Rgba, RgbaImage, imageops::FilterType};

/// Cover shape. Members of a group container ("collection of collections")
/// are shown as portrait 2:3 posters inside it; every other collection is
/// shown as a landscape 16:9 tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Aspect {
    Landscape,
    Portrait,
}

/// Where the overlay sits and the dark pool laid behind it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TitleBox {
    pub left: i32,
    pub top: i32,
    pub text_max_w: f32,
    pub logo_max_w: u32,
    pub logo_max_h: u32,
    /// Rounded rectangle (x0, y0, x1, y1) darkened behind the overlay.
    shade: (f32, f32, f32, f32),
    shade_radius: f32,
    /// Standard deviation of the shade's soft edge.
    shade_softness: f32,
}

impl Aspect {
    pub(crate) fn size(self) -> (u32, u32) {
        match self {
            Aspect::Landscape => (960, 540),
            Aspect::Portrait => (600, 900),
        }
    }

    /// Posters sliced across the cover; portrait gets fewer, wider slices so
    /// the title stays legible.
    pub(crate) fn slices(self) -> usize {
        match self {
            Aspect::Landscape => 5,
            Aspect::Portrait => 3,
        }
    }

    fn gap(self) -> u32 {
        match self {
            Aspect::Landscape => 6,
            Aspect::Portrait => 10,
        }
    }

    pub(crate) fn title_box(self) -> TitleBox {
        match self {
            Aspect::Landscape => TitleBox {
                left: 64,
                top: 56,
                text_max_w: 480.0,
                logo_max_w: 330,
                logo_max_h: 160,
                shade: (-100.0, -100.0, 640.0, 300.0),
                shade_radius: 130.0,
                shade_softness: 55.0,
            },
            Aspect::Portrait => TitleBox {
                left: 48,
                top: 56,
                text_max_w: 504.0,
                logo_max_w: 504,
                logo_max_h: 180,
                shade: (-50.0, -70.0, 560.0, 380.0),
                shade_radius: 150.0,
                shade_softness: 70.0,
            },
        }
    }
}

/// The palette seed when the config sets no colour: the posters' average
/// colour, lifted to a usable saturation and brightness, or a hue picked from
/// the name when there are no posters to sample.
pub(crate) fn seed_color(posters: &[RgbaImage], name: &str) -> [u8; 3] {
    let mut sum = [0u64; 3];
    let mut count = 0u64;
    for poster in posters {
        for pixel in poster
            .pixels()
            .step_by(37)
        {
            for (total, value) in sum
                .iter_mut()
                .zip(pixel.0)
            {
                *total += value as u64;
            }
            count += 1;
        }
    }
    if count == 0 {
        let hue = (fnv1a(name) % 360) as f32 / 360.0;
        return hsv_to_rgb(hue, 0.6, 0.75);
    }
    let avg = sum.map(|total| (total / count) as u8);
    let (h, s, v) = rgb_to_hsv(avg);
    let s = if s > 0.05 { s.max(0.45) } else { s };
    hsv_to_rgb(h, s, v.clamp(0.55, 0.85))
}

/// Render the cover background at `aspect`'s size.
pub(crate) fn render(
    posters: &[RgbaImage],
    seed: [u8; 3],
    name: &str,
    aspect: Aspect,
) -> RgbaImage {
    let rgb1 = seed;
    let rgb2 = scale(rotate_hue(seed, -35.0), 0.75);
    let palette = [
        rgb1,
        rgb2,
        rotate_hue(rgb1, 24.0),
        rotate_hue(rgb2, -18.0),
        blend(rgb1, rgb2, 0.5),
    ];
    let (w, h) = aspect.size();
    let mut canvas = mesh(&palette, name, w, h);
    if posters.len() >= 2 {
        let n = aspect.slices() as u32;
        let gap = aspect.gap();
        let slice_w = (w - gap * (n - 1)) / n;
        let ramp = duotone_ramp(rgb1, rgb2);
        for i in 0..n {
            let source = &posters[i as usize % posters.len()];
            let mut slice = fill(source, slice_w, h);
            recolor(&mut slice, &ramp, 0.40);
            image::imageops::replace(
                &mut canvas,
                &slice,
                (i * (slice_w + gap)) as i64,
                0,
            );
        }
        brighten(&mut canvas, 0.78);
        scrim(&mut canvas);
    }
    shade(&mut canvas, &aspect.title_box());
    canvas
}

/// Centre-crop `source` to `w`x`h`'s shape and resize it, without copying
/// the full-size poster first.
fn fill(source: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    let (sw, sh) = source.dimensions();
    let scale = (w as f32 / sw as f32).max(h as f32 / sh as f32);
    let cw = ((w as f32 / scale).round() as u32).clamp(1, sw);
    let ch = ((h as f32 / scale).round() as u32).clamp(1, sh);
    let view = image::imageops::crop_imm(source, (sw - cw) / 2, (sh - ch) / 2, cw, ch);
    image::imageops::resize(&*view, w, h, FilterType::Triangle)
}

/// Bloom `color` around (`cx`, `cy`), so a logo reads as lit in its own
/// brand colour.
pub(crate) fn glow(
    canvas: &mut RgbaImage,
    cx: f32,
    cy: f32,
    radius: f32,
    color: [u8; 3],
) {
    let color = color.map(|c| c as f32 / 255.0 * 0.85);
    stamp_blob(canvas, cx, cy, radius, color);
}

/// Blobs of the palette screened over a dark base, knocked back and scrimmed.
fn mesh(palette: &[[u8; 3]], name: &str, w: u32, h: u32) -> RgbaImage {
    const ANCHORS: [(f32, f32); 6] = [
        (0.12, 0.10),
        (0.88, 0.08),
        (0.85, 0.55),
        (0.15, 0.62),
        (0.5, 0.9),
        (0.5, 0.35),
    ];
    let mut rng = SplitMix(fnv1a(name));
    let mut anchors = ANCHORS;
    for i in (1..anchors.len()).rev() {
        let j = (rng.next() % (i as u64 + 1)) as usize;
        anchors.swap(i, j);
    }
    let base = scale(blend(palette[0], palette[palette.len() - 1], 0.5), 0.09);
    let mut canvas =
        RgbaImage::from_pixel(w, h, Rgba([base[0], base[1], base[2], 255]));
    let short = w.min(h) as f32;
    for i in 0..5 {
        let color = palette[i % palette.len()].map(|c| c as f32 / 255.0);
        let (ax, ay) = anchors[i % anchors.len()];
        let cx = (ax + rng.range(-0.07, 0.07)) * w as f32;
        let cy = (ay + rng.range(-0.06, 0.06)) * h as f32;
        let r = rng.range(0.38, 0.58) * short;
        stamp_blob(&mut canvas, cx, cy, r * 1.15, color);
    }
    brighten(&mut canvas, 0.74);
    scrim(&mut canvas);
    canvas
}

/// Screen-blend a soft round blob of `color` (0..1 per channel).
fn stamp_blob(canvas: &mut RgbaImage, cx: f32, cy: f32, r: f32, color: [f32; 3]) {
    // exp(-3t²) is under 1% past 1.25 radii; nothing is drawn beyond that.
    let reach = r * 1.25;
    let (w, h) = canvas.dimensions();
    let x0 = (cx - reach).max(0.0) as u32;
    let y0 = (cy - reach).max(0.0) as u32;
    let x1 = ((cx + reach)
        .ceil()
        .max(0.0) as u32)
        .min(w);
    let y1 = ((cy + reach)
        .ceil()
        .max(0.0) as u32)
        .min(h);
    for y in y0..y1 {
        let dy = (y as f32 + 0.5 - cy) / r;
        for x in x0..x1 {
            let dx = (x as f32 + 0.5 - cx) / r;
            let t2 = dx * dx + dy * dy;
            if t2 > 1.5625 {
                continue;
            }
            let falloff = (-3.0 * t2).exp();
            let pixel = canvas.get_pixel_mut(x, y);
            for c in 0..3 {
                let a = pixel[c] as f32 / 255.0;
                let b = color[c] * falloff;
                pixel[c] = ((1.0 - (1.0 - a) * (1.0 - b)) * 255.0).round() as u8;
            }
        }
    }
}

fn brighten(canvas: &mut RgbaImage, factor: f32) {
    for pixel in canvas.pixels_mut() {
        for c in 0..3 {
            pixel[c] = (pixel[c] as f32 * factor).round() as u8;
        }
    }
}

/// Left-to-right dark scrim, strongest behind the title.
fn scrim(canvas: &mut RgbaImage) {
    let w = canvas.width();
    let keep: Vec<f32> = (0..w)
        .map(|x| 1.0 - 150.0 / 255.0 * (1.0 - x as f32 / w as f32).powf(1.6))
        .collect();
    for (x, _, pixel) in canvas.enumerate_pixels_mut() {
        for c in 0..3 {
            pixel[c] = (pixel[c] as f32 * keep[x as usize]).round() as u8;
        }
    }
}

/// A rounded rectangle of near-black with a soft (blurred-looking) edge.
fn shade(canvas: &mut RgbaImage, title: &TitleBox) {
    const ALPHA: f32 = 190.0 / 255.0;
    const COLOR: [f32; 3] = [6.0, 6.0, 8.0];
    let (x0, y0, x1, y1) = title.shade;
    let radius = title.shade_radius;
    let sigma = title.shade_softness;
    let reach = 3.0 * sigma;
    let (w, h) = canvas.dimensions();
    let ymax = ((y1 + reach).max(0.0) as u32).min(h);
    let xmax = ((x1 + reach).max(0.0) as u32).min(w);
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (hx, hy) = ((x1 - x0) / 2.0 - radius, (y1 - y0) / 2.0 - radius);
    for y in 0..ymax {
        for x in 0..xmax {
            // Signed distance to the rounded rectangle's edge.
            let qx = (x as f32 + 0.5 - cx).abs() - hx;
            let qy = (y as f32 + 0.5 - cy).abs() - hy;
            let outside = (qx
                .max(0.0)
                .powi(2)
                + qy.max(0.0)
                    .powi(2))
            .sqrt();
            let d = outside
                + qx.max(qy)
                    .min(0.0)
                - radius;
            // A Gaussian-blurred edge is an error function; tanh(1.2x) is a
            // close, cheap stand-in for erf(x).
            let coverage =
                0.5 * (1.0 - (1.2 * d / (sigma * std::f32::consts::SQRT_2)).tanh());
            let a = ALPHA * coverage;
            if a < 0.002 {
                continue;
            }
            let pixel = canvas.get_pixel_mut(x, y);
            for c in 0..3 {
                pixel[c] = (pixel[c] as f32 * (1.0 - a) + COLOR[c] * a).round() as u8;
            }
        }
    }
}

/// 256-entry three-point ramp: deep shade, accent at 110, near-white.
fn duotone_ramp(rgb1: [u8; 3], rgb2: [u8; 3]) -> [[u8; 3]; 256] {
    let black = scale(rgb2, 0.14);
    let mid = tint(rgb1, 0.62, 0.70);
    let white = tint(rgb1, 0.98, 0.22);
    std::array::from_fn(|i| {
        if i <= 110 {
            blend(black, mid, i as f32 / 110.0)
        } else {
            blend(mid, white, (i - 110) as f32 / 145.0)
        }
    })
}

/// Map luminance through `ramp` after a 1% autocontrast, then blend `keep`
/// of the original colour back in.
fn recolor(img: &mut RgbaImage, ramp: &[[u8; 3]; 256], keep: f32) {
    let luma = |p: &Rgba<u8>| {
        ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000) as u8
    };
    let mut histogram = [0u32; 256];
    for pixel in img.pixels() {
        histogram[luma(pixel) as usize] += 1;
    }
    let cut = img
        .pixels()
        .len() as u32
        / 100;
    let mut lo = 0usize;
    let mut acc = 0;
    while lo < 255 && acc + histogram[lo] <= cut {
        acc += histogram[lo];
        lo += 1;
    }
    let mut hi = 255usize;
    acc = 0;
    while hi > lo && acc + histogram[hi] <= cut {
        acc += histogram[hi];
        hi -= 1;
    }
    let span = (hi - lo).max(1) as f32;
    let stretch: [u8; 256] = std::array::from_fn(|v| {
        ((v as f32 - lo as f32) / span * 255.0).clamp(0.0, 255.0) as u8
    });
    for pixel in img.pixels_mut() {
        let tone = ramp[stretch[luma(pixel) as usize] as usize];
        for c in 0..3 {
            pixel[c] =
                (tone[c] as f32 * (1.0 - keep) + pixel[c] as f32 * keep).round() as u8;
        }
        pixel[3] = 255;
    }
}

fn blend(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    std::array::from_fn(|i| {
        (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8
    })
}

fn scale(rgb: [u8; 3], factor: f32) -> [u8; 3] {
    rgb.map(|c| (c as f32 * factor).clamp(0.0, 255.0) as u8)
}

fn rotate_hue(rgb: [u8; 3], degrees: f32) -> [u8; 3] {
    let (h, s, v) = rgb_to_hsv(rgb);
    hsv_to_rgb((h + degrees / 360.0).rem_euclid(1.0), s, v)
}

/// A light pastel of `rgb` at brightness `v`, saturation capped at `max_s`.
fn tint(rgb: [u8; 3], v: f32, max_s: f32) -> [u8; 3] {
    let (h, s, _) = rgb_to_hsv(rgb);
    let s = if s > 0.05 { s.min(max_s) } else { 0.35 };
    hsv_to_rgb(h, s, v)
}

fn rgb_to_hsv(rgb: [u8; 3]) -> (f32, f32, f32) {
    let [r, g, b] = rgb.map(|c| c as f32 / 255.0);
    let max = r
        .max(g)
        .max(b);
    let min = r
        .min(g)
        .min(b);
    let delta = max - min;
    let s = if max > 0.0 { delta / max } else { 0.0 };
    let h = if delta == 0.0 {
        0.0
    } else if max == r {
        ((g - b) / delta).rem_euclid(6.0) / 6.0
    } else if max == g {
        ((b - r) / delta + 2.0) / 6.0
    } else {
        ((r - g) / delta + 4.0) / 6.0
    };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let sector = h * 6.0;
    let i = sector.floor();
    let f = sector - i;
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - s * f), v * (1.0 - s * (1.0 - f)));
    let (r, g, b) = match i as i32 % 6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [r, g, b].map(|c| (c * 255.0).round() as u8)
}

fn fnv1a(text: &str) -> u64 {
    text.bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Small deterministic generator, so a collection's mesh never changes
/// between renders.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (self.next() >> 40) as f32 / (1u64 << 24) as f32 * (hi - lo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poster(color: [u8; 3]) -> RgbaImage {
        RgbaImage::from_fn(200, 300, |x, y| {
            let shade = ((x + y) % 64) as u8;
            Rgba([
                color[0].saturating_add(shade),
                color[1].saturating_add(shade),
                color[2].saturating_add(shade),
                255,
            ])
        })
    }

    #[test]
    fn renders_both_aspects_at_their_size_and_deterministically() {
        let posters = vec![
            poster([200, 40, 40]),
            poster([40, 40, 200]),
            poster([40, 200, 40]),
        ];
        for (aspect, size) in [
            (Aspect::Landscape, (960, 540)),
            (Aspect::Portrait, (600, 900)),
        ] {
            let first = render(&posters, [220, 60, 90], "Action", aspect);
            assert_eq!(first.dimensions(), size);
            assert_eq!(first, render(&posters, [220, 60, 90], "Action", aspect));
        }
    }

    #[test]
    fn slices_show_the_posters_with_the_mesh_in_the_gaps() {
        let posters = vec![poster([250, 250, 250]), poster([250, 250, 250])];
        let mesh_only = render(&[], [30, 90, 200], "Drama", Aspect::Landscape);
        let sliced = render(&posters, [30, 90, 200], "Drama", Aspect::Landscape);
        assert_ne!(mesh_only, sliced);
        // Right of the title pool, a slice is brighter than the mesh, and the
        // gap after the first slices still shows the mesh.
        let slice_w = (960 - 6 * 4) / 5;
        let gap_x = 3 * slice_w + 2 * 6 + 2;
        let luma = |img: &RgbaImage, x, y| {
            img.get_pixel(x, y)
                .0[..3]
                .iter()
                .map(|&c| c as u32)
                .sum::<u32>()
        };
        assert!(luma(&sliced, gap_x - 40, 450) > luma(&mesh_only, gap_x - 40, 450));
        assert!(luma(&sliced, gap_x, 450) <= luma(&mesh_only, gap_x, 450));
    }

    #[test]
    fn fewer_than_two_posters_falls_back_to_the_palette_mesh() {
        let one = vec![poster([250, 250, 250])];
        assert_eq!(
            render(&one, [30, 90, 200], "Drama", Aspect::Portrait),
            render(&[], [30, 90, 200], "Drama", Aspect::Portrait)
        );
        // The mesh is not a flat fill.
        let mesh = render(&[], [30, 90, 200], "Drama", Aspect::Landscape);
        assert_ne!(mesh.get_pixel(100, 100), mesh.get_pixel(800, 450));
    }

    #[test]
    fn seed_comes_from_the_posters_or_the_name() {
        let red = seed_color(&[poster([200, 30, 30])], "x");
        assert!(red[0] > red[1] && red[0] > red[2]);
        assert_eq!(seed_color(&[], "Comedy"), seed_color(&[], "Comedy"));
        assert_ne!(seed_color(&[], "Comedy"), seed_color(&[], "Horror"));
    }
}
