//! Pictures at the size a client asks for.
//!
//! Posters and backdrops come as large as 4K, megabytes each, for a card a few
//! hundred pixels wide. As with Jellyfin's fill and max sizes, a picture keeps its
//! shape and is never cropped: a client that wants another shape crops it itself,
//! as it does with the original. Unlike there, an exact width and height neither
//! stretch nor enlarge it.

use std::{
    io::Cursor,
    path::PathBuf,
    sync::{Arc, LazyLock},
};

use image::{
    DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, RgbaImage,
    codecs::{
        jpeg::{JpegDecoder, JpegEncoder},
        png::{PngDecoder, PngEncoder},
        webp::WebPDecoder,
    },
    imageops::FilterType,
    metadata::Orientation,
};
use tokio::sync::Semaphore;
use tracing::warn;
use uuid::Uuid;

use super::image::ImageService;
use crate::sdks::remux::ImageQuery;

/// Not worth the work below this many bytes.
const LEAST_BYTES: usize = 16 * 1024;
/// The most one picture may take while it is decoded.
const MOST_MEMORY: u64 = 256 * 1024 * 1024;
const QUALITY: u8 = 90;

/// A client opening its home screen asks for dozens at once. Decoded ones are
/// large, so only a few are worked on at a time.
static AT_ONCE: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(
        std::thread::available_parallelism()
            .map_or(2, |n| n.get() / 2)
            .clamp(1, 4),
    )
});

/// The size a client asked for. A zero counts as not given, as in Jellyfin.
#[derive(Debug, Clone, Copy, Default)]
pub struct SizeAsked {
    width: Option<u32>,
    height: Option<u32>,
    max_width: Option<u32>,
    max_height: Option<u32>,
    fill_width: Option<u32>,
    fill_height: Option<u32>,
    quality: u8,
}

impl From<&ImageQuery> for SizeAsked {
    fn from(q: &ImageQuery) -> Self {
        let given = |size: Option<u32>| size.filter(|size| *size > 0);
        Self {
            width: given(q.width),
            height: given(q.height),
            max_width: given(q.max_width),
            max_height: given(q.max_height),
            fill_width: given(q.fill_width),
            fill_height: given(q.fill_height),
            quality: q
                .quality
                .unwrap_or(QUALITY)
                .clamp(1, 100),
        }
    }
}

impl SizeAsked {
    fn any(&self) -> bool {
        [
            self.width,
            self.height,
            self.max_width,
            self.max_height,
            self.fill_width,
            self.fill_height,
        ]
        .iter()
        .any(Option::is_some)
    }

    /// The size to send a picture of `width` by `height` at, `None` for its own.
    fn of(&self, width: u32, height: u32) -> Option<(u32, u32)> {
        let share = |asked: Option<u32>, of: u32| {
            asked.map(|asked| f64::from(asked) / f64::from(of.max(1)))
        };
        // Large enough to cover the box: what sticks out is the client's to crop.
        let cover = |w: Option<u32>, h: Option<u32>| {
            share(w, width)
                .into_iter()
                .chain(share(h, height))
                .reduce(f64::max)
        };
        let scale = [
            cover(self.width, self.height),
            cover(self.fill_width, self.fill_height),
            share(self.max_width, width),
            share(self.max_height, height),
        ]
        .into_iter()
        .flatten()
        .fold(1.0, f64::min);
        let scaled = |of: u32| ((f64::from(of) * scale).round() as u32).max(1);
        (scale < 1.0).then(|| (scaled(width), scaled(height)))
    }
}

impl ImageService {
    /// Where the picture `source` names is kept at the size `asked`. The daily
    /// Clean Cache Directory task removes it with the rest of the image cache.
    fn sized_path(
        data_dir: &std::path::Path,
        source: &str,
        asked: &SizeAsked,
    ) -> PathBuf {
        Self::cache_dir(data_dir).join(format!(
            "{}.sized",
            Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("{source}|{asked:?}").as_bytes()
            )
        ))
    }

    /// The picture `source` names at the size `asked`, when it was made before.
    pub async fn cached_sized(
        data_dir: &std::path::Path,
        source: &str,
        asked: &SizeAsked,
    ) -> Option<(Vec<u8>, String)> {
        if !asked.any() {
            return None;
        }
        match made_before(&Self::sized_path(data_dir, source, asked)).await? {
            Made::Smaller(bytes, kind) => Some((bytes, kind)),
            Made::Whole => None,
        }
    }

    /// `picture` at the size `asked`. It comes back as it is when that is no
    /// smaller, or when it can't be made smaller: any picture beats none.
    pub async fn sized(
        data_dir: &std::path::Path,
        source: &str,
        asked: &SizeAsked,
        picture: (Vec<u8>, String),
    ) -> (Vec<u8>, String) {
        if !asked.any()
            || picture
                .0
                .len()
                < LEAST_BYTES
        {
            return picture;
        }
        let path = Self::sized_path(data_dir, source, asked);
        let mut made = made_before(&path).await;
        let picture = Arc::new(picture);
        if made.is_none()
            && let Ok(turn) = AT_ONCE
                .acquire()
                .await
        {
            made = make_in_turn(turn, path, picture.clone(), *asked)
                .await
                .ok();
        }
        match made {
            Some(Made::Smaller(bytes, kind)) => (bytes, kind),
            Some(Made::Whole) | None => Arc::unwrap_or_clone(picture),
        }
    }
}

/// What became of a picture and a size.
enum Made {
    Smaller(Vec<u8>, String),
    /// Nothing smaller comes out of it. Kept as an empty file.
    Whole,
}

async fn made_before(path: &std::path::Path) -> Option<Made> {
    let bytes = tokio::fs::read(path)
        .await
        .ok()?;
    if bytes.is_empty() {
        return Some(Made::Whole);
    }
    let kind = image::guess_format(&bytes)
        .ok()?
        .to_mime_type()
        .to_string();
    Some(Made::Smaller(bytes, kind))
}

/// [`make`], on its own: a client that scrolls past hangs up, and the work, which
/// can't be stopped, has to keep its `turn` until it is done.
fn make_in_turn(
    turn: impl Send + 'static,
    path: PathBuf,
    picture: Arc<(Vec<u8>, String)>,
    asked: SizeAsked,
) -> tokio::task::JoinHandle<Made> {
    tokio::spawn(async move {
        let made = make(path, picture, asked).await;
        drop(turn);
        made
    })
}

async fn make(
    path: PathBuf,
    picture: Arc<(Vec<u8>, String)>,
    asked: SizeAsked,
) -> Made {
    // Another request may have made it while this one waited.
    if let Some(made) = made_before(&path).await {
        return made;
    }
    let whole = picture
        .0
        .len();
    let made = tokio::task::spawn_blocking(move || shrink(&picture.0, &asked))
        .await
        .unwrap_or_else(|e| Err(e.into()));
    let made = match made {
        Ok(Some((bytes, kind))) if bytes.len() < whole => {
            Made::Smaller(bytes, kind.to_string())
        }
        Ok(_) => Made::Whole,
        Err(e) => {
            warn!(error = %e, "sizing a picture failed, sending it whole");
            Made::Whole
        }
    };
    let kept: &[u8] = match &made {
        Made::Smaller(bytes, _) => bytes,
        Made::Whole => &[],
    };
    if let Err(e) = ImageService::write_whole(&path, kept).await {
        warn!(error = %e, "caching a sized picture failed");
    }
    made
}

/// `bytes` made smaller, `None` for a picture to leave as it is: small enough,
/// moving, or of a kind that isn't handled.
fn shrink(
    bytes: &[u8],
    asked: &SizeAsked,
) -> anyhow::Result<Option<(Vec<u8>, &'static str)>> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MOST_MEMORY);
    let read = Cursor::new(bytes);
    let mut decoder: Box<dyn ImageDecoder + '_> = match image::guess_format(bytes)? {
        ImageFormat::Jpeg => Box::new(JpegDecoder::new(read)?),
        ImageFormat::Png => {
            let png = PngDecoder::with_limits(read, limits.clone())?;
            if png.is_apng()? {
                return Ok(None);
            }
            Box::new(png)
        }
        ImageFormat::WebP => {
            let webp = WebPDecoder::new(read)?;
            if webp.has_animation() {
                return Ok(None);
            }
            Box::new(webp)
        }
        _ => return Ok(None),
    };
    // Decoding into a picture doesn't count what the picture takes.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;

    // A photo can be stored on its side, with a note to turn it.
    let turn = decoder
        .orientation()
        .unwrap_or(Orientation::NoTransforms);
    let (mut width, mut height) = decoder.dimensions();
    if matches!(
        turn,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    ) {
        std::mem::swap(&mut width, &mut height);
    }
    let Some((width, height)) = asked.of(width, height) else {
        return Ok(None);
    };
    // What is written is RGB, so another kind of profile would be wrong for it.
    let profile = decoder
        .icc_profile()
        .ok()
        .flatten()
        .filter(|profile| profile.get(16..20) == Some(b"RGB "));

    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(turn);
    let see_through = picture
        .color()
        .has_alpha()
        .then(|| picture.to_rgba8())
        .filter(|picture| {
            picture
                .pixels()
                .any(|p| p[3] < u8::MAX)
        });

    let mut out = Cursor::new(Vec::new());
    if let Some(picture) = see_through {
        let picture = resize_see_through(picture, width, height);
        let mut encoder = PngEncoder::new(&mut out);
        if let Some(profile) = profile {
            let _ = encoder.set_icc_profile(profile);
        }
        picture.write_with_encoder(encoder)?;
        return Ok(Some((out.into_inner(), "image/png")));
    }
    let picture = resize(DynamicImage::from(picture.into_rgb8()), width, height);
    let mut encoder = JpegEncoder::new_with_quality(&mut out, asked.quality);
    if let Some(profile) = profile {
        let _ = encoder.set_icc_profile(profile);
    }
    picture.write_with_encoder(encoder)?;
    Ok(Some((out.into_inner(), "image/jpeg")))
}

/// Halfway there with a cheap filter when it is far, the rest with a good one.
fn resize(picture: DynamicImage, width: u32, height: u32) -> DynamicImage {
    let picture = if picture.width() / 4 > width && picture.height() / 4 > height {
        picture.thumbnail_exact(width * 2, height * 2)
    } else {
        picture
    };
    picture.resize_exact(width, height, FilterType::Lanczos3)
}

/// Like [`resize`], with each pixel weighed by how solid it is. The colour of
/// clear pixels, which nobody sees, would otherwise bleed into the edges.
fn resize_see_through(mut picture: RgbaImage, width: u32, height: u32) -> RgbaImage {
    for p in picture.pixels_mut() {
        let solid = u16::from(p[3]);
        for c in &mut p.0[..3] {
            *c = ((u16::from(*c) * solid + 127) / 255) as u8;
        }
    }
    let mut picture = resize(DynamicImage::from(picture), width, height).into_rgba8();
    for p in picture.pixels_mut() {
        let solid = u16::from(p[3]).max(1);
        for c in &mut p.0[..3] {
            *c = ((u16::from(*c) * 255 + solid / 2) / solid).min(255) as u8;
        }
    }
    picture
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage, Rgba};

    use super::*;

    fn asked(q: ImageQuery) -> SizeAsked {
        SizeAsked::from(&q)
    }

    fn fill(width: u32, height: u32) -> SizeAsked {
        asked(ImageQuery {
            fill_width: Some(width),
            fill_height: Some(height),
            ..Default::default()
        })
    }

    #[test]
    fn a_picture_shrinks_to_cover_the_box_and_is_never_cropped_or_enlarged() {
        assert_eq!(fill(448, 252).of(3840, 2160), Some((448, 252)));
        // Another shape than asked: it covers the box, whole (#435).
        assert_eq!(fill(300, 300).of(1920, 1080), Some((533, 300)));
        assert_eq!(fill(300, 300).of(1000, 1500), Some((300, 450)));
        assert_eq!(fill(1170, 657).of(960, 540), None);
        assert_eq!(fill(300, 2000).of(1000, 1500), None);
        assert_eq!(fill(0, 0).of(1000, 1500), None);
        assert_eq!(fill(0, 750).of(1000, 1500), Some((500, 750)));
    }

    #[test]
    fn the_other_ways_to_ask_for_a_size() {
        let max = asked(ImageQuery {
            max_width: Some(500),
            max_height: Some(500),
            ..Default::default()
        });
        assert_eq!(max.of(1000, 1500), Some((333, 500)));
        assert_eq!(max.of(400, 300), None);
        let width = asked(ImageQuery {
            width: Some(500),
            ..Default::default()
        });
        assert_eq!(width.of(1000, 1500), Some((500, 750)));
        assert_eq!(width.of(200, 300), None);
        let quality = asked(ImageQuery {
            quality: Some(96),
            ..Default::default()
        });
        assert!(!quality.any());
    }

    #[test]
    fn a_size_that_was_made_is_not_made_smaller_again() {
        for (w, h) in [(3840, 2160), (2936, 1996), (1000, 1500), (3058, 1720)] {
            for ask in [fill(448, 252), fill(333, 0), fill(0, 219)] {
                let (sw, sh) = ask
                    .of(w, h)
                    .unwrap();
                assert_eq!(ask.of(sw, sh), None, "{w}x{h} {ask:?}");
            }
        }
    }

    fn noise(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, y| {
            Rgb([(x * 7) as u8, (y * 5) as u8, (x * y) as u8])
        })
    }

    fn written(picture: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        picture
            .into()
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn what_can_be_seen_through_stays_so_without_dark_edges() {
        let logo = RgbaImage::from_fn(800, 400, |x, _| {
            if x < 401 {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        for format in [ImageFormat::Png, ImageFormat::WebP] {
            let (bytes, kind) = shrink(&written(logo.clone(), format), &fill(80, 40))
                .unwrap()
                .unwrap();
            assert_eq!(kind, "image/png");
            let small = image::load_from_memory(&bytes)
                .unwrap()
                .into_rgba8();
            assert_eq!(small.dimensions(), (80, 40));
            assert_eq!(small.get_pixel(5, 5), &Rgba([255, 255, 255, 255]));
            assert_eq!(small.get_pixel(75, 5)[3], 0);
            for p in small
                .pixels()
                .filter(|p| p[3] > 8)
            {
                assert!(p[0] > 240, "{p:?}");
            }
        }
    }

    #[test]
    fn a_solid_picture_becomes_a_jpeg() {
        for format in [ImageFormat::Png, ImageFormat::WebP, ImageFormat::Jpeg] {
            let (bytes, kind) =
                shrink(&written(noise(900, 600), format), &fill(90, 60))
                    .unwrap()
                    .unwrap();
            assert_eq!(kind, "image/jpeg");
            assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Jpeg);
        }
    }

    #[test]
    fn a_photo_on_its_side_is_turned() {
        let mut jpeg = written(noise(600, 400), ImageFormat::Jpeg);
        // Exif with one note: turn it a quarter.
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        jpeg.splice(
            2..2,
            exif.iter()
                .copied(),
        );
        let (bytes, _) = shrink(&jpeg, &fill(100, 150))
            .unwrap()
            .unwrap();
        let small = image::load_from_memory(&bytes).unwrap();
        assert_eq!((small.width(), small.height()), (100, 150));
    }

    #[test]
    fn a_moving_picture_or_another_kind_is_left_alone() {
        let gif = b"GIF89a\x01\0\x01\0\0\0\0;";
        assert!(
            shrink(gif, &fill(1, 1))
                .unwrap()
                .is_none()
        );
        assert!(shrink(b"<svg/>", &fill(1, 1)).is_err());
    }

    #[tokio::test]
    async fn a_broken_picture_is_sent_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut broken = written(noise(900, 600), ImageFormat::Png);
        broken.truncate(broken.len() / 2);
        assert!(broken.len() > LEAST_BYTES);
        let sent = (broken, "image/png".to_string());
        let got =
            ImageService::sized(dir.path(), "a", &fill(90, 60), sent.clone()).await;
        assert_eq!(got, sent);
    }

    #[test]
    fn a_huge_picture_in_a_small_file_is_not_decoded() {
        // Only the header is there: decoding would fail on the missing rest.
        let mut png = written(RgbImage::new(1, 1), ImageFormat::Png);
        png[16..24].copy_from_slice(&[0, 0, 0x75, 0x30, 0, 0, 0x75, 0x30]);
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        let refused = shrink(&png, &fill(300, 300)).unwrap_err();
        assert!(
            matches!(refused.downcast_ref(), Some(image::ImageError::Limits(_))),
            "{refused}"
        );
    }

    fn crc32(bytes: &[u8]) -> u32 {
        !bytes
            .iter()
            .fold(!0, |crc, byte| {
                (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                    (crc >> 1) ^ (0xEDB8_8320 * (crc & 1))
                })
            })
    }

    #[tokio::test]
    async fn a_picture_that_gets_no_smaller_is_tried_once() {
        let dir = tempfile::tempdir().unwrap();
        let ask = fill(90, 60);
        let mut broken = written(noise(900, 600), ImageFormat::Png);
        broken.truncate(broken.len() / 2);
        let broken = (broken, "image/png".to_string());
        ImageService::sized(dir.path(), "a", &ask, broken.clone()).await;
        let path = ImageService::sized_path(dir.path(), "a", &ask);
        assert!(matches!(made_before(&path).await, Some(Made::Whole)));
        // Whole, though this one could be made smaller: it isn't tried again.
        let good = (
            written(noise(900, 600), ImageFormat::Jpeg),
            "image/jpeg".to_string(),
        );
        let got = ImageService::sized(dir.path(), "a", &ask, good.clone()).await;
        assert_eq!(got, good);
        assert!(
            ImageService::cached_sized(dir.path(), "a", &ask)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn work_a_client_hung_up_on_keeps_its_turn_and_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let ask = fill(90, 60);
        let path = ImageService::sized_path(dir.path(), "a", &ask);
        let whole = Arc::new((
            written(noise(900, 600), ImageFormat::Jpeg),
            "image/jpeg".to_string(),
        ));
        let turns = Arc::new(Semaphore::new(1));
        let turn = turns
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        drop(make_in_turn(turn, path.clone(), whole, ask));
        assert_eq!(turns.available_permits(), 0);
        // Its turn is over once the result is there, not before.
        let _next = turns
            .acquire()
            .await
            .unwrap();
        assert!(matches!(made_before(&path).await, Some(Made::Smaller(..))));
    }

    #[tokio::test]
    async fn a_size_is_made_once() {
        let dir = tempfile::tempdir().unwrap();
        let ask = fill(90, 60);
        let whole = (
            written(noise(900, 600), ImageFormat::Jpeg),
            "image/jpeg".to_string(),
        );
        assert!(
            ImageService::cached_sized(dir.path(), "a", &ask)
                .await
                .is_none()
        );
        let made = ImageService::sized(dir.path(), "a", &ask, whole.clone()).await;
        assert!(
            made.0
                .len()
                < whole
                    .0
                    .len()
        );
        assert_eq!(
            ImageService::cached_sized(dir.path(), "a", &ask).await,
            Some(made)
        );
        for (source, other) in [("b", ask), ("a", fill(91, 60))] {
            assert!(
                ImageService::cached_sized(dir.path(), source, &other)
                    .await
                    .is_none()
            );
        }
    }
}
