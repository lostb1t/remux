use std::{collections::HashSet, io::Cursor, path::PathBuf};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use futures::StreamExt;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use imageproc::drawing::draw_text_mut;
use uuid::Uuid;

use super::duotone_cover;
use crate::{
    api::image::detect_content_type,
    db,
    db::ImageKind,
    sdks::remux::{
        CollectionFilter, CollectionFontFamily, CollectionFontWeight,
        CollectionImageConfig, CollectionOverlay, CollectionPosterLayout, ItemSortBy,
        MetadataLanguage, SortOrder,
    },
};

/// Width/height of generated library placeholder images (16:9).
const OUT_W: u32 = 960;
const OUT_H: u32 = 540;

/// Marks a generated per-language collection cover's file name
/// (`primary.<language>.generated.jpg`), so it is replaced with the default
/// cover while an admin's upload for that language is kept (see
/// `MediaImage::delete_translated`).
const GENERATED_SUFFIX: &str = ".generated";

/// Black overlay opacity — matches Jellyfin's `0x78` (≈ 47%).
const OVERLAY_ALPHA: f32 = 0x78 as f32 / 255.0;

/// Maximum text width as a fraction of image width before scaling down.
const MAX_TEXT_FRACTION: f32 = 0.90;

/// Standard poster dimensions (2:3 ratio) used in fan layout.
const POSTER_W: u32 = 190;
const POSTER_H: u32 = 285;

/// A three-by-three poster sheet gives the grid enough depth to overflow the frame.
const GRID_POSTER_LIMIT: usize = 9;
/// A grid cell should use its own source poster whenever the collection has
/// enough artwork. Repeating posters makes the projected sheet look synthetic.
const GRID_SOURCE_POSTER_LIMIT: usize = GRID_POSTER_LIMIT;
const GRID_COLUMNS: usize = 3;
const GRID_POSTER_W: u32 = 260;
const GRID_POSTER_H: u32 = 390;
const GRID_GUTTER: u32 = 10;

/// Inset for text overlays, so copy does not sit flush with the image edge.
const TEXT_LEFT_MARGIN: i32 = 115;

/// Side of the square buffer used for rotation (must exceed sqrt(POSTER_W²+POSTER_H²) ≈ 342).
const ROTATION_CANVAS: u32 = 380;

/// Rounded-corner radius on each poster (pixels).
const CORNER_RADIUS: u32 = 10;

/// Left text area: left edge of posters starts here (fan occupies right ~55% of canvas).
const TEXT_AREA_END: u32 = (OUT_W as f32 * 0.42) as u32;

static FONT_BOLD: &[u8] = include_bytes!("../../assets/fonts/LiberationSans-Bold.ttf");
static FONT_ROBOTO: &[u8] = include_bytes!("../../assets/fonts/Roboto.ttf");
static FONT_OPEN_SANS: &[u8] = include_bytes!("../../assets/fonts/OpenSans.ttf");
static FONT_LATO: &[u8] = include_bytes!("../../assets/fonts/Lato.ttf");
static FONT_MONTSERRAT: &[u8] = include_bytes!("../../assets/fonts/Montserrat.ttf");
static FONT_POPPINS: &[u8] = include_bytes!("../../assets/fonts/Poppins.ttf");
static FONT_OSWALD: &[u8] = include_bytes!("../../assets/fonts/Oswald.ttf");
static FONT_RALEWAY: &[u8] = include_bytes!("../../assets/fonts/Raleway.ttf");
static FONT_MERRIWEATHER: &[u8] = include_bytes!("../../assets/fonts/Merriweather.ttf");
static FONT_PLAYFAIR_DISPLAY: &[u8] =
    include_bytes!("../../assets/fonts/PlayfairDisplay.ttf");
static FONT_BEBAS_NEUE: &[u8] = include_bytes!("../../assets/fonts/BebasNeue.ttf");

/// Glyph-coverage fallback chain for text overlays: `ab_glyph` renders a
/// whole string with one font, so a codepoint missing from the user's chosen
/// font (a symbol like ♥ that not every display font includes) draws as
/// nothing rather than falling back to a font that has it. Tried in this
/// order for any character the primary font lacks; Merriweather is first
/// since it happens to carry the widest symbol coverage of the bundled set.
/// This does not add support for color/pictographic emoji — `ab_glyph` can
/// only rasterize monochrome vector outlines, so a true emoji codepoint has
/// no glyph in any of these fonts either and still renders as nothing.
const FALLBACK_FONT_BYTES: &[&[u8]] = &[
    FONT_MERRIWEATHER,
    FONT_ROBOTO,
    FONT_OPEN_SANS,
    FONT_LATO,
    FONT_MONTSERRAT,
    FONT_POPPINS,
    FONT_OSWALD,
    FONT_RALEWAY,
    FONT_PLAYFAIR_DISPLAY,
    FONT_BEBAS_NEUE,
    FONT_BOLD,
];
static PROVIDER_LOGO_NETFLIX: &[u8] =
    include_bytes!("../../assets/provider-logos/netflix.png");
static PROVIDER_LOGO_PRIME_VIDEO: &[u8] =
    include_bytes!("../../assets/provider-logos/prime-video.png");
static PROVIDER_LOGO_DISNEY_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/disney-plus.png");
static PROVIDER_LOGO_MAX: &[u8] = include_bytes!("../../assets/provider-logos/max.png");
static PROVIDER_LOGO_HULU: &[u8] =
    include_bytes!("../../assets/provider-logos/hulu.png");
static PROVIDER_LOGO_PARAMOUNT_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/paramount-plus.png");
static PROVIDER_LOGO_CRUNCHYROLL: &[u8] =
    include_bytes!("../../assets/provider-logos/crunchyroll.png");
static PROVIDER_LOGO_APPLE_TV: &[u8] =
    include_bytes!("../../assets/provider-logos/apple-tv.png");
static PROVIDER_LOGO_VIAPLAY: &[u8] =
    include_bytes!("../../assets/provider-logos/viaplay.png");
static PROVIDER_LOGO_SKYSHOWTIME: &[u8] =
    include_bytes!("../../assets/provider-logos/skyshowtime.png");
static PROVIDER_LOGO_PEACOCK: &[u8] =
    include_bytes!("../../assets/provider-logos/peacock.png");
static PROVIDER_LOGO_MUBI: &[u8] =
    include_bytes!("../../assets/provider-logos/mubi.png");
static PROVIDER_LOGO_PLUTO_TV: &[u8] =
    include_bytes!("../../assets/provider-logos/pluto-tv.png");
static PROVIDER_LOGO_YOUTUBE: &[u8] =
    include_bytes!("../../assets/provider-logos/youtube.png");
// Transparent wordmarks sourced from Wikimedia Commons (see
// assets/provider-logos/commons/original/ for the full downloaded catalog
// and its raw imageinfo). Only assets that are genuinely alpha-transparent —
// verified by inspection, not just declared PNG — are curated here; TMDB's
// own logo tiles are opaque and are never used as a fallback.
static PROVIDER_LOGO_AMC_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/amc-plus.png");
static PROVIDER_LOGO_ADN: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/adn.png");
static PROVIDER_LOGO_FUNIMATION_NOW: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/funimation-now.png");
static PROVIDER_LOGO_ILLICO_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/illico-plus.png");
static PROVIDER_LOGO_SKY_MAIS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/sky-mais.png");
static PROVIDER_LOGO_C_MORE: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/c-more.png");
static PROVIDER_LOGO_FOXTEL_NOW: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/foxtel-now.png");
static PROVIDER_LOGO_JIOHOTSTAR: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/jiohotstar.png");
static PROVIDER_LOGO_WETV: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/wetv.png");
static PROVIDER_LOGO_CHORKI: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/chorki.png");
static PROVIDER_LOGO_TVP_VOD: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/tvp-vod.png");
static PROVIDER_LOGO_KWELITV: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/kwelitv.png");
static PROVIDER_LOGO_VIDIO: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/vidio.png");
static PROVIDER_LOGO_VIVAMAX: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/vivamax.png");
static PROVIDER_LOGO_RUUTU: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/ruutu.png");
static PROVIDER_LOGO_SAMSUNG_TV_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/samsung-tv-plus.png");
static PROVIDER_LOGO_CRAFTSY: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/craftsy.png");
static PROVIDER_LOGO_MX_PLAYER: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/mx-player.png");
static PROVIDER_LOGO_AXN_NOW: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/axn-now.png");
static PROVIDER_LOGO_CLARO_VIDEO: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/claro-video.png");
static PROVIDER_LOGO_DIMSUM: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/dimsum.png");
static PROVIDER_LOGO_CATCHPLAY: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/catchplay.png");
static PROVIDER_LOGO_FANATIZ: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/fanatiz.png");
static PROVIDER_LOGO_MOVISTAR_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/movistar-plus.png");
static PROVIDER_LOGO_DISCOVERY_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/discovery-plus.png");
static PROVIDER_LOGO_KOCOWA: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/kocowa.png");
static PROVIDER_LOGO_TOKU: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/toku.png");
static PROVIDER_LOGO_WATCHA: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/watcha.png");
static PROVIDER_LOGO_WAKANIM: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/wakanim.png");
static PROVIDER_LOGO_DPLAY: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/dplay.png");
static PROVIDER_LOGO_FILMDOO: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/filmdoo.png");
static PROVIDER_LOGO_GLOBOPLAY: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/globoplay.png");
static PROVIDER_LOGO_MTV_KATSOMO: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/mtv-katsomo.png");
static PROVIDER_LOGO_U_NEXT: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/u-next.png");
static PROVIDER_LOGO_RCTI_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/rcti-plus.png");
static PROVIDER_LOGO_NFL_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/nfl-plus.png");
static PROVIDER_LOGO_NASA_PLUS: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/nasa-plus.png");
static PROVIDER_LOGO_IWANTTFC: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/iwanttfc.png");
static PROVIDER_LOGO_KAPAMILYA_ONLINE_LIVE: &[u8] = include_bytes!(
    "../../assets/provider-logos/commons/curated/kapamilya-online-live.png"
);
static PROVIDER_LOGO_HAYU: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/hayu.png");
static PROVIDER_LOGO_WATCH_IT: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/watch-it.png");
static PROVIDER_LOGO_STAN: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/stan.png");
static PROVIDER_LOGO_SHUDDER: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/shudder.png");
static PROVIDER_LOGO_ROXI: &[u8] =
    include_bytes!("../../assets/provider-logos/commons/curated/roxi.png");

#[allow(clippy::incompatible_msrv)]
static HTTP_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("remux-server/1.0")
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("failed to build image http client")
    });

fn collection_font_bytes(font: CollectionFontFamily) -> &'static [u8] {
    match font {
        CollectionFontFamily::Roboto => FONT_ROBOTO,
        CollectionFontFamily::OpenSans => FONT_OPEN_SANS,
        CollectionFontFamily::Lato => FONT_LATO,
        CollectionFontFamily::Montserrat => FONT_MONTSERRAT,
        CollectionFontFamily::Poppins => FONT_POPPINS,
        CollectionFontFamily::Oswald => FONT_OSWALD,
        CollectionFontFamily::Raleway => FONT_RALEWAY,
        CollectionFontFamily::Merriweather => FONT_MERRIWEATHER,
        CollectionFontFamily::PlayfairDisplay => FONT_PLAYFAIR_DISPLAY,
        CollectionFontFamily::BebasNeue => FONT_BEBAS_NEUE,
    }
}

// ---------------------------------------------------------------------------
// Image processing options
// ---------------------------------------------------------------------------

/// Parameters controlling server-side image transformation.
#[derive(Debug, Clone, Default)]
pub struct ImageProcessOptions {
    pub fill_width: Option<u32>,
    pub fill_height: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    /// JPEG encode quality (0–100). `None` → default 90.
    pub quality: Option<u8>,
    /// Gaussian blur sigma in pixels.
    pub blur: Option<u32>,
    pub background_color: Option<String>,
    /// "jpg" / "jpeg" / "png". `None` → jpeg.
    pub format: Option<String>,
}

impl ImageProcessOptions {
    /// Returns true when any transformation is requested.
    ///
    /// Disabled below (always `false`): different clients request wildly
    /// different exact dimensions for the same item, and `apply_sizing`'s
    /// crop-to-fill can cut into a generated collection image's text overlay
    /// depending on which aspect ratio a given client happens to ask for
    /// (#435). Until sizing is reworked to never crop into overlay content,
    /// not resizing at all is safer than resizing inconsistently per client.
    /// The real logic is kept below, dead, for when that rework happens.
    #[allow(unreachable_code)]
    pub fn needs_processing(&self) -> bool {
        return false;
        self.fill_width
            .is_some()
            || self
                .fill_height
                .is_some()
            || self
                .width
                .is_some()
            || self
                .height
                .is_some()
            || self
                .max_width
                .is_some()
            || self
                .max_height
                .is_some()
            || self
                .quality
                .is_some()
            || self
                .blur
                .is_some()
            || self
                .background_color
                .is_some()
            || self
                .format
                .is_some()
    }

    pub fn content_type(&self) -> &'static str {
        match self
            .format
            .as_deref()
        {
            Some("png") => "image/png",
            _ => "image/jpeg",
        }
    }

    /// Stable cache key derived from source identifier + all transform params.
    fn cache_key(&self, source: &str) -> String {
        let key_data = format!(
            "v2|{}|fw={:?}|fh={:?}|w={:?}|h={:?}|mw={:?}|mh={:?}|q={:?}|bl={:?}|bg={:?}|fmt={:?}",
            source,
            self.fill_width,
            self.fill_height,
            self.width,
            self.height,
            self.max_width,
            self.max_height,
            self.quality,
            self.blur,
            self.background_color,
            self.format,
        );
        Uuid::new_v5(&Uuid::NAMESPACE_URL, key_data.as_bytes()).to_string()
    }
}

// ---------------------------------------------------------------------------
// ImageService
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ImageService;

/// Width and height of an uploaded image, read from the header only (no pixel
/// decode). `None` when the format is unknown or the header is unreadable.
fn upload_dimensions(bytes: &[u8]) -> Option<(i64, i64)> {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
        .map(|(w, h)| (w as i64, h as i64))
}

impl ImageService {
    /// Returns the directory for a library item's local images.
    pub fn image_dir(data_dir: &std::path::Path, id: Uuid) -> PathBuf {
        data_dir
            .join("meta")
            .join("library")
            .join(id.to_string())
    }

    /// Returns the local path for a specific image type with the given extension.
    pub fn image_path(
        data_dir: &std::path::Path,
        id: Uuid,
        image_type: &str,
        ext: &str,
    ) -> PathBuf {
        Self::image_dir(data_dir, id).join(format!(
            "{}.{}",
            image_type.to_lowercase(),
            ext
        ))
    }

    /// Generate the library placeholder image, write it to disk, save the path
    /// to `media_images` in the DB, and return the bytes. When the cover shows
    /// the collection's name, one is also saved for each language with a
    /// translated title and no Primary image of its own, so readers of that
    /// language see their title. An existing file is served as is: language
    /// covers are drawn with the default one, or when a title is saved.
    pub async fn library_image(
        data_dir: &std::path::Path,
        id: Uuid,
        name: &str,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<Vec<u8>> {
        // Check for an existing generated file (either jpg or png), also
        // under the unmarked name older versions saved it as.
        for stem in [GENERATED_PRIMARY, "primary"] {
            for ext in ["jpg", "png"] {
                let p = Self::image_path(data_dir, id, stem, ext);
                if p.exists() {
                    return Ok(tokio::fs::read(&p).await?);
                }
            }
        }

        let translated = Self::titles_to_draw(db, id).await;
        let (bytes, localized) =
            Self::generate_localized(id, name, &translated, db, None, None, None)
                .await?;
        // A Duotone cover for a group container's member is portrait.
        let (width, height) = image_dimensions(&bytes)?;
        let ct = detect_content_type(&bytes);
        let ext = ext_for_content_type(ct);
        // The `.generated` name marks the row as ours, so `existing_cover`
        // can tell it from an upload of the same size.
        let path = Self::image_path(data_dir, id, GENERATED_PRIMARY, ext);
        Self::write_image_to_disk(&path, &bytes).await?;
        // INSERT OR IGNORE — don't replace if already exists (stable UUID for cache).
        // `created_at` comes from the same clock, and has the same precision,
        // as the collection's `updated_at`, which `drop_stale_generated_cover`
        // compares it with.
        sqlx::query(
            "INSERT OR IGNORE INTO media_images (id, media_id, image_type, image_index, path, width, height, created_at) VALUES (?, ?, 'primary', 0, ?, ?, ?, ?)"
        )
        .bind(Uuid::new_v4())
        .bind(id)
        .bind(path.to_string_lossy().as_ref())
        .bind(width as i64)
        .bind(height as i64)
        .bind(chrono::Utc::now().naive_utc())
        .execute(db)
        .await?;

        Self::save_language_covers(data_dir, id, localized, db).await?;
        Ok(bytes)
    }

    /// Draw the per-language covers missing next to an existing generated
    /// cover, such as for a title added after it was made. A cover that
    /// doesn't show the collection's name has none, so nothing is loaded or
    /// drawn for it.
    async fn fill_language_covers(
        data_dir: &std::path::Path,
        collection: &db::Media,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        if !draws_name(collection, db).await {
            return Ok(());
        }
        let translated = Self::titles_to_draw(db, collection.id).await;
        if translated.is_empty() {
            return Ok(());
        }
        let (_, localized) = Self::generate_localized(
            collection.id,
            &collection.title,
            &translated,
            db,
            None,
            None,
            None,
        )
        .await?;
        Self::save_language_covers(data_dir, collection.id, localized, db).await
    }

    /// Update a collection's generated per-language covers after its title
    /// in `language` changed: only that language's generated cover is
    /// dropped and drawn again. Nothing is drawn when the default cover was
    /// not generated (an upload or a provider image), and an admin's upload
    /// for `language` is kept.
    pub async fn retitle_language_cover(
        data_dir: &std::path::Path,
        media: &db::Media,
        language: &MetadataLanguage,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        if let Some(path) = db::MediaImage::delete_generated_for_language(
            db,
            media.id,
            ImageKind::Primary,
            language,
        )
        .await?
        {
            let _ = tokio::fs::remove_file(path).await;
        }
        let generated = media
            .images
            .get(ImageKind::Primary)
            .is_some_and(is_generated_primary);
        if generated {
            Self::fill_language_covers(data_dir, media, db).await?;
        }
        Ok(())
    }

    /// Translated titles to draw a cover for: those of languages with no
    /// Primary image of their own.
    async fn titles_to_draw(
        db: &sqlx::SqlitePool,
        id: Uuid,
    ) -> Vec<(MetadataLanguage, String)> {
        db::MediaTranslation::titles_without_primary(db, id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(id = %id, error = %e, "loading translated titles failed");
                Vec::new()
            })
    }

    async fn save_language_covers(
        data_dir: &std::path::Path,
        id: Uuid,
        localized: Vec<(MetadataLanguage, Vec<u8>)>,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        for (language, cover) in localized {
            let path = Self::image_path(
                data_dir,
                id,
                &format!("primary.{language}{GENERATED_SUFFIX}"),
                "jpg",
            );
            Self::write_image_to_disk(&path, &cover).await?;
            let (width, height) = image_dimensions(&cover)?;
            db::MediaImage::save_translated(
                db,
                id,
                ImageKind::Primary,
                &language,
                path.to_string_lossy()
                    .as_ref(),
                Some(width as i64),
                Some(height as i64),
            )
            .await?;
        }
        Ok(())
    }

    /// Remove the generated covers' files: the default one and each
    /// language's. The per-language rows go with the default Primary's (see
    /// `MediaImage::delete_translated`).
    async fn remove_generated_covers(data_dir: &std::path::Path, id: Uuid) {
        let Ok(mut entries) = tokio::fs::read_dir(Self::image_dir(data_dir, id)).await
        else {
            return;
        };
        while let Ok(Some(entry)) = entries
            .next_entry()
            .await
        {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("primary.") && name.contains(GENERATED_SUFFIX) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }

    /// Render a collection image from draft, unsaved state — no disk write, no
    /// DB write, no cache row. `config`/`smart_filter` override whatever is
    /// currently stored on the collection, so the caller can preview an
    /// in-progress edit before it's saved. Used by the dashboard's "Update
    /// preview" action, which must never mutate the live collection.
    pub async fn generate_preview(
        id: Uuid,
        name: &str,
        db: &sqlx::SqlitePool,
        config: &CollectionImageConfig,
        smart_filter: Option<&CollectionFilter>,
    ) -> anyhow::Result<(Vec<u8>, &'static str)> {
        let bytes =
            Self::generate(id, name, db, Some(config), smart_filter, None).await?;
        let ct = detect_content_type(&bytes);
        Ok((bytes, ct))
    }

    /// Disk-cached wrapper around `synthetic_thumb`, keyed on the *source*
    /// Backdrop/Logo row ids rather than the media id: `sync_from_media`
    /// regenerates an image's id whenever a refresh replaces it, so keying
    /// on those ids means a stale composite is never served — a changed
    /// Backdrop or Logo naturally misses the old cache file and regenerates.
    /// Never registered in `media_images` — purely a cache entry, wiped like
    /// any other by the Clear Cache and Clean Cache Directory tasks. Returns the derived cache key
    /// alongside the bytes so the caller can reuse it as `process_image`'s
    /// `source_key`, giving per-size variants the same change-detection.
    pub async fn cached_synthetic_thumb(
        data_dir: &std::path::Path,
        backdrop_id: Uuid,
        logo_id: Option<Uuid>,
        backdrop_path: &str,
        logo_path: Option<&str>,
        title: &str,
    ) -> anyhow::Result<(Vec<u8>, String)> {
        let cache_key = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("synthetic-thumb|{backdrop_id}|{logo_id:?}").as_bytes(),
        )
        .to_string();
        let path = Self::cache_dir(data_dir).join(format!("{cache_key}.jpg"));
        if path.exists() {
            return Ok((tokio::fs::read(&path).await?, cache_key));
        }
        let bytes = Self::synthetic_thumb(backdrop_path, logo_path, title).await?;
        Self::write_image_to_disk(&path, &bytes).await?;
        Ok((bytes, cache_key))
    }

    /// The Primary tag of a movie or series with no poster, naming the title
    /// card drawn for `title` and `year` (see `cached_title_card`). It
    /// follows the title the reader sees, so clients cache each language's
    /// card apart.
    pub fn title_card_tag(title: &str, year: Option<i32>) -> String {
        let year = year.map_or_else(String::new, |y| y.to_string());
        let hash =
            Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{title}|{year}").as_bytes());
        format!(
            "title-{}",
            &hash
                .simple()
                .to_string()[..16]
        )
    }

    /// Disk-cached title card for a movie or series the provider has no
    /// poster for. Like `cached_synthetic_thumb`, it is never registered in
    /// `media_images`, so a poster added by a later refresh is served on the
    /// next request with nothing to invalidate. Returns the cache key
    /// alongside the bytes for `process_image`'s `source_key`.
    pub async fn cached_title_card(
        data_dir: &std::path::Path,
        id: Uuid,
        title: &str,
        year: Option<i32>,
    ) -> anyhow::Result<(Vec<u8>, String)> {
        let cache_key = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("title-card|{id}|{title}|{year:?}|v1").as_bytes(),
        )
        .to_string();
        let path = Self::cache_dir(data_dir).join(format!("{cache_key}.jpg"));
        if path.exists() {
            return Ok((tokio::fs::read(&path).await?, cache_key));
        }
        let title = title.to_string();
        let bytes =
            tokio::task::spawn_blocking(move || title_card(&title, year)).await??;
        Self::write_image_to_disk(&path, &bytes).await?;
        Ok((bytes, cache_key))
    }

    /// Composite a landscape Thumb from a Backdrop and, if available, a Logo —
    /// for items with no dedicated Thumb (TMDB has no matching English
    /// title-card backdrop for them). Runs entirely in memory: no disk write,
    /// no `media_images` row. A later refresh that adds a real Thumb, or a
    /// better Backdrop/Logo, is picked up on the very next request with
    /// nothing to invalidate.
    pub async fn synthetic_thumb(
        backdrop_path: &str,
        logo_path: Option<&str>,
        title: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let backdrop = if backdrop_path.contains("://") {
            Self::fetch_rgb(backdrop_path).await?
        } else {
            Self::read_rgb(backdrop_path).await?
        };
        let logo = match logo_path {
            Some(path) if path.contains("://") => Self::fetch_rgba(path)
                .await
                .ok(),
            Some(path) => Self::read_rgba(path)
                .await
                .ok(),
            None => None,
        };

        let title = title.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
            let resized = image::imageops::resize(
                &backdrop,
                OUT_W,
                OUT_H,
                image::imageops::FilterType::Lanczos3,
            );
            let dimmed = apply_dark_overlay(resized);

            match logo {
                Some(logo) => {
                    let mut canvas = DynamicImage::ImageRgb8(dimmed).into_rgba8();
                    let max_logo_h = OUT_H * 3 / 4;
                    let max_logo_w = (OUT_W as f32 * 0.9) as u32;
                    let scale = (max_logo_h as f32 / logo.height() as f32)
                        .min(max_logo_w as f32 / logo.width() as f32);
                    let lw = (logo.width() as f32 * scale) as u32;
                    let lh = (logo.height() as f32 * scale) as u32;
                    let scaled = image::imageops::resize(
                        &logo,
                        lw,
                        lh,
                        image::imageops::FilterType::Lanczos3,
                    );
                    let lx = (OUT_W.saturating_sub(lw) / 2) as i64;
                    let ly = (OUT_H.saturating_sub(lh) / 2) as i64;
                    image::imageops::overlay(&mut canvas, &scaled, lx, ly);
                    encode_jpeg_rgba(canvas)
                }
                None => encode_jpeg(draw_label(dimmed, &title)?),
            }
        })
        .await?
    }

    /// Save an uploaded image for `id`/`image_type`, write to disk, update DB.
    pub async fn save_image(
        data_dir: &std::path::Path,
        id: Uuid,
        kind: ImageKind,
        bytes: &[u8],
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        let ext = ext_for_content_type(detect_content_type(bytes));
        let path = Self::image_path(data_dir, id, &kind.to_string(), ext);
        Self::write_image_to_disk(&path, bytes).await?;
        if kind == ImageKind::Primary {
            // The upload replaces the generated covers; drop their files too.
            Self::remove_generated_covers(data_dir, id).await;
        }
        let (img_w, img_h) = upload_dimensions(bytes).unzip();
        db::MediaImage::save(
            db,
            id,
            kind,
            path.to_string_lossy()
                .as_ref(),
            img_w,
            img_h,
        )
        .await
        .map_err(anyhow::Error::from)?;
        Ok(())
    }

    /// Save an uploaded image of `kind` for readers of `language` as
    /// `<kind>.<language>.<ext>`, replacing an earlier upload for it.
    pub async fn save_translated_image(
        data_dir: &std::path::Path,
        id: Uuid,
        kind: ImageKind,
        language: &MetadataLanguage,
        bytes: &[u8],
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        Self::delete_translated_image(data_dir, id, kind, language, db).await?;
        let ext = ext_for_content_type(detect_content_type(bytes));
        let path = Self::image_path(data_dir, id, &format!("{kind}.{language}"), ext);
        Self::write_image_to_disk(&path, bytes).await?;
        let (img_w, img_h) = image::load_from_memory(bytes)
            .map(|img| (img.width() as i64, img.height() as i64))
            .ok()
            .unzip();
        db::MediaImage::save_translated(
            db,
            id,
            kind,
            language,
            path.to_string_lossy()
                .as_ref(),
            img_w,
            img_h,
        )
        .await?;
        Ok(())
    }

    /// Delete the image of `kind` for readers of `language`, and its file
    /// when it was uploaded.
    pub async fn delete_translated_image(
        data_dir: &std::path::Path,
        id: Uuid,
        kind: ImageKind,
        language: &MetadataLanguage,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        let path = db::MediaImage::delete_for_language(db, id, kind, language).await?;
        // Only a file this server wrote; a provider image is a URL.
        if let Some(path) = path
            .map(PathBuf::from)
            .filter(|p| p.starts_with(Self::image_dir(data_dir, id)))
        {
            let _ = tokio::fs::remove_file(path).await;
        }
        Ok(())
    }

    /// Delete the local image for `id`/`kind` and remove from media_images.
    pub async fn delete_image(
        data_dir: &std::path::Path,
        id: Uuid,
        kind: ImageKind,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        // Look up the stored path from the DB rather than reconstructing it —
        // the extension varies by format (gif, png, webp, jpg).
        if let Ok(images) = db::MediaImage::get_for_media(db, &id).await {
            if let Some(img) = images.get(kind) {
                if img
                    .path
                    .starts_with('/')
                {
                    let _ =
                        tokio::fs::remove_file(std::path::Path::new(&img.path)).await;
                }
            }
        }
        // Sweep all known extensions for this kind — previous uploads of different
        // formats leave orphan files behind, and the generated placeholder is
        // primary.generated.jpg (primary.jpg before) whatever the DB row says.
        let kind_name = kind.to_string();
        for stem in [kind_name.as_str(), GENERATED_PRIMARY] {
            if stem == GENERATED_PRIMARY && kind != ImageKind::Primary {
                continue;
            }
            for ext in ["jpg", "png", "gif", "webp"] {
                let _ =
                    tokio::fs::remove_file(Self::image_path(data_dir, id, stem, ext))
                        .await;
            }
        }
        if kind == ImageKind::Primary {
            Self::remove_generated_covers(data_dir, id).await;
        }
        db::MediaImage::delete_for_type(db, id, kind)
            .await
            .map_err(anyhow::Error::from)?;
        // Touch updated_at so the synthetic image tag (derived from it) changes,
        // busting client caches that keyed on the old tag.
        let _ = sqlx::query("UPDATE media SET updated_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc())
            .bind(id)
            .execute(db)
            .await;
        Ok(())
    }

    /// Serve a locally-stored image file, returning (bytes, content_type).
    pub async fn serve_local(
        path: &PathBuf,
    ) -> anyhow::Result<(Vec<u8>, &'static str)> {
        let bytes = tokio::fs::read(path).await?;
        let ct = detect_content_type(&bytes);
        Ok((bytes, ct))
    }

    /// Directory for processed image cache.
    pub fn cache_dir(data_dir: &std::path::Path) -> PathBuf {
        data_dir
            .join("cache")
            .join("images")
    }

    /// Where a picture fetched from the web is kept. An image refresh gives the
    /// row a new id, so the picture is then fetched again.
    fn remote_cache_path(data_dir: &std::path::Path, img: &db::MediaImage) -> PathBuf {
        // By the tag, so a logo that expired is fetched again.
        let key = format!("remote|{}|{}", img.tag(), img.path);
        Self::cache_dir(data_dir).join(format!(
            "{}.remote",
            Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        ))
    }

    /// The bytes and type of a web picture kept by [`Self::cache_remote`].
    pub async fn cached_remote(
        data_dir: &std::path::Path,
        img: &db::MediaImage,
    ) -> Option<(Vec<u8>, &'static str)> {
        let bytes = tokio::fs::read(Self::remote_cache_path(data_dir, img))
            .await
            .ok()?;
        let ct = image::guess_format(&bytes)
            .ok()?
            .to_mime_type();
        Some((bytes, ct))
    }

    /// Keeps a fetched web picture in the image cache, which the daily Clean
    /// Cache Directory task empties of files older than 30 days. Skips one
    /// whose type its bytes don't tell, such as an SVG.
    pub async fn cache_remote(
        data_dir: &std::path::Path,
        img: &db::MediaImage,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        if image::guess_format(bytes).is_err() {
            return Ok(());
        }
        let path = Self::remote_cache_path(data_dir, img);
        // Renamed into place, so another request never reads half a file.
        let tmp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        Self::write_image_to_disk(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }

    /// Apply image transformations described by `opts`, returning (bytes, content_type).
    ///
    /// * If no processing is needed, the raw bytes are returned as-is.
    /// * Processed results are cached at `cache_dir()/{uuid_key}.{ext}`.
    pub async fn process_image(
        data_dir: &std::path::Path,
        bytes: Vec<u8>,
        opts: &ImageProcessOptions,
        source_key: &str,
    ) -> anyhow::Result<(Vec<u8>, &'static str)> {
        if !opts.needs_processing() {
            let ct = detect_content_type(&bytes);
            return Ok((bytes, ct));
        }

        // GIFs are always served as-is to preserve animation.
        if detect_content_type(&bytes) == "image/gif" {
            return Ok((bytes, "image/gif"));
        }

        let cache_key = opts.cache_key(source_key);
        let cache_dir = Self::cache_dir(data_dir);

        // Check both extensions — alpha auto-detection may produce PNG even when opts say JPEG.
        for (ext, ct) in [("png", "image/png"), ("jpg", "image/jpeg")] {
            let path = cache_dir.join(format!("{cache_key}.{ext}"));
            if path.exists() {
                let cached = tokio::fs::read(&path).await?;
                return Ok((cached, ct));
            }
        }

        let opts_clone = opts.clone();
        let (processed, content_type) = tokio::task::spawn_blocking(move || {
            process_image_sync(&bytes, &opts_clone)
        })
        .await??;

        let ext = if content_type == "image/png" {
            "png"
        } else {
            "jpg"
        };
        tokio::fs::create_dir_all(&cache_dir).await?;
        tokio::fs::write(cache_dir.join(format!("{cache_key}.{ext}")), &processed)
            .await?;

        Ok((processed, content_type))
    }

    async fn write_image_to_disk(path: &PathBuf, bytes: &[u8]) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(path, bytes).await?;
        Ok(())
    }

    /// Regenerate the collection image: delete cached file and DB row, then
    /// re-generate on next request. Call after `collection_image_config` changes.
    pub async fn invalidate_collection_image(
        data_dir: &std::path::Path,
        id: Uuid,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        Self::delete_image(data_dir, id, ImageKind::Primary, db).await
    }

    /// Drop a generated cover that is older than the collection's last
    /// change, so the next request redraws it from the current members.
    /// Membership changes move `updated_at` (the image tag derives from it),
    /// while the cover is drawn once; its `media_images` row's `created_at`
    /// against `updated_at` is the whole check. Both are Remux timestamps in
    /// the DB, so a data folder on a share whose clock differs cannot make a
    /// fresh cover look stale. One indexed lookup per request for a generated
    /// cover, and one redraw per change however many requests follow.
    /// Uploads and remote covers are never touched. Returns whether a cover
    /// was dropped.
    pub async fn drop_stale_generated_cover(
        data_dir: &std::path::Path,
        media: &db::Media,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<bool> {
        let Some(primary) = media
            .images
            .get(ImageKind::Primary)
        else {
            return Ok(false);
        };
        if !primary
            .path
            .contains(".generated.")
        {
            return Ok(false);
        }
        let Some(drawn) =
            db::MediaImage::created_at(db, media.id, ImageKind::Primary).await?
        else {
            return Ok(false);
        };
        if drawn >= media.updated_at {
            return Ok(false);
        }
        Self::invalidate_collection_image(data_dir, media.id, db).await?;
        Ok(true)
    }

    /// Keep a collection's existing cover when its first image config is
    /// saved: copy it to Backdrop, where `upload_item_image` puts a fresh
    /// upload, so `generate` draws the overlay on it instead of replacing it.
    /// Call before storing the config; it does nothing for a GIF, a generated
    /// fallback cover or a collection that already has a config or source.
    pub async fn adopt_existing_cover(
        data_dir: &std::path::Path,
        media: &db::Media,
        db: &sqlx::SqlitePool,
    ) -> anyhow::Result<()> {
        let Some(ExistingCover::Source(primary)) = existing_cover(media) else {
            return Ok(());
        };
        if primary
            .path
            .contains("://")
        {
            db::MediaImage::save(
                db,
                media.id,
                ImageKind::Backdrop,
                &primary.path,
                primary.width,
                primary.height,
            )
            .await?;
        } else {
            let bytes = tokio::fs::read(&primary.path).await?;
            Self::save_image(data_dir, media.id, ImageKind::Backdrop, &bytes, db)
                .await?;
        }
        Ok(())
    }

    /// `config_override`/`smart_filter_override` take precedence over whatever
    /// is stored on the collection row when present — the preview path
    /// (`generate_preview`) supplies unsaved draft state this way, while the
    /// persisting path (`library_image`) passes `None` for both and reads the
    /// stored config as before. `background_override` similarly stands in for
    /// a locally-picked-but-not-yet-uploaded custom background.
    async fn generate(
        id: Uuid,
        name: &str,
        db: &sqlx::SqlitePool,
        config_override: Option<&CollectionImageConfig>,
        smart_filter_override: Option<&CollectionFilter>,
        background_override: Option<Vec<u8>>,
    ) -> anyhow::Result<Vec<u8>> {
        Self::generate_localized(
            id,
            name,
            &[],
            db,
            config_override,
            smart_filter_override,
            background_override,
        )
        .await
        .map(|(bytes, _)| bytes)
    }

    /// [`Self::generate`], plus the same cover with each of `translated`'s
    /// titles in place of `name`, from one set of poster loads. Covers whose
    /// overlay doesn't show the name come back with no translated variants.
    async fn generate_localized(
        id: Uuid,
        name: &str,
        translated: &[(MetadataLanguage, String)],
        db: &sqlx::SqlitePool,
        config_override: Option<&CollectionImageConfig>,
        smart_filter_override: Option<&CollectionFilter>,
        background_override: Option<Vec<u8>>,
    ) -> anyhow::Result<(Vec<u8>, Vec<(MetadataLanguage, Vec<u8>)>)> {
        let collection = db::Media::get_by_id(db, &id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("collection {id} not found"))?;
        let config = config_override
            .cloned()
            .or_else(|| {
                collection
                    .collection_image_config
                    .clone()
            });
        let layout = config
            .as_ref()
            .map(|c| c.layout)
            .unwrap_or_default();
        let brand_color = config
            .as_ref()
            .and_then(|config| match &config.overlay {
                CollectionOverlay::StreamingLogo { provider_name, .. } => provider_name
                    .as_deref()
                    .and_then(
                        crate::services::stream_provider::StreamProvider::brand_color,
                    )
                    .and_then(parse_hex_color),
                _ => None,
            });
        let configured_color = config
            .as_ref()
            .and_then(|config| {
                config
                    .background_color
                    .as_ref()
                    .and_then(|color| parse_hex_color(color.as_ref()))
            })
            .or(brand_color);
        let background_color = configured_color.unwrap_or([0, 0, 0]);
        let duotone = layout == CollectionPosterLayout::Duotone;
        let aspect = if duotone && is_group_member(&collection, db).await {
            duotone_cover::Aspect::Portrait
        } else {
            duotone_cover::Aspect::Landscape
        };
        let (out_w, out_h) = aspect.size();

        // Resolve a custom background before looking up the poster grid. It is
        // the entire composition when present, so poster downloads would be
        // wasted work.
        let custom_background = if let Some(bytes) = background_override {
            image::load_from_memory(&bytes)
                .ok()
                .map(|img| img.into_rgba8())
        } else {
            // Before the first config is saved, a preview draws on the cover
            // `adopt_existing_cover` will keep as the source.
            let custom_background_path = config
                .as_ref()
                .and_then(|_| {
                    collection
                        .images
                        .get(ImageKind::Backdrop)
                        .or_else(|| match existing_cover(&collection) {
                            Some(ExistingCover::Source(primary)) => Some(primary),
                            _ => None,
                        })
                        .map(|image| {
                            image
                                .path
                                .clone()
                        })
                });
            if let Some(path) = custom_background_path {
                let result = if path.contains("://") {
                    Self::fetch_rgba(&path).await
                } else {
                    Self::read_rgba(&path).await
                };
                result.ok()
            } else {
                None
            }
        };

        let poster_limit = match layout {
            CollectionPosterLayout::Grid => GRID_SOURCE_POSTER_LIMIT as u32,
            CollectionPosterLayout::Duotone => aspect.slices() as u32,
            _ => 4u32,
        };
        let poster_urls = if custom_background.is_none()
            && duotone
            && collection.collection_media_kind
                == Some(db::CollectionMediaKind::Collection)
        {
            // A container's own members are generated covers; slice the
            // posters inside them instead.
            container_poster_urls(&collection, db, poster_limit).await
        } else if custom_background.is_none() && layout != CollectionPosterLayout::None
        {
            collect_poster_urls(
                id,
                &collection,
                db,
                poster_limit,
                smart_filter_override,
            )
            .await
        } else {
            Vec::new()
        };

        if poster_urls.is_empty() && config.is_none() {
            // Fallback: single backdrop with label (original behaviour).
            let bg = match find_backdrop_url_from_collection(&collection, db).await {
                Ok(src) => {
                    let result = if src.contains("://") {
                        Self::fetch_rgb(&src).await
                    } else {
                        Self::read_rgb(&src).await
                    };
                    match result {
                        Ok(img) => {
                            let resized = image::imageops::resize(
                                &img,
                                OUT_W,
                                OUT_H,
                                image::imageops::FilterType::Lanczos3,
                            );
                            apply_dark_overlay(resized)
                        }
                        Err(_) => solid_background(),
                    }
                }
                Err(_) => solid_background(),
            };
            let localized = translated
                .iter()
                .map(|(language, title)| {
                    Ok((
                        language.clone(),
                        encode_jpeg(draw_label(bg.clone(), title)?)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let img = draw_label(bg, name)?;
            return Ok((encode_jpeg(img)?, localized));
        }

        let posters =
            Self::load_poster_images(&poster_urls, poster_limit as usize).await;

        // Bundled provider wordmarks are transparent and avoid TMDB's opaque app tiles.
        let logo_image: Option<RgbaImage> = match config
            .as_ref()
            .map(|c| &c.overlay)
        {
            Some(CollectionOverlay::StreamingLogo { provider_name, .. }) => {
                provider_wordmark(provider_name.as_deref())
            }
            _ => None,
        };

        // CPU-bound fan composition + PNG encode runs on the blocking pool.
        let name_owned = name.to_string();
        let translated_owned = translated.to_vec();
        let config_owned = config;
        let covers = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let has_custom_background = custom_background.is_some();
            let seed = configured_color
                .unwrap_or_else(|| duotone_cover::seed_color(&posters, &name_owned));
            let mut canvas = custom_background
                .map(|image| {
                    DynamicImage::ImageRgba8(image)
                        .resize_to_fill(
                            out_w,
                            out_h,
                            image::imageops::FilterType::Lanczos3,
                        )
                        .into_rgba8()
                })
                .unwrap_or_else(|| {
                    if duotone {
                        duotone_cover::render(&posters, seed, &name_owned, aspect)
                    } else {
                        gradient_background(background_color)
                    }
                });

            let max_n = if layout == CollectionPosterLayout::Grid {
                GRID_POSTER_LIMIT
            } else {
                4
            };
            let n = posters
                .len()
                .min(max_n);
            if layout != CollectionPosterLayout::None
                && !duotone
                && n > 0
                && !has_custom_background
            {
                if layout == CollectionPosterLayout::Grid {
                    stamp_grid(&mut canvas, &posters[..n]);
                } else {
                    let positions = layout_positions(layout, n);
                    for idx in (0..n).rev() {
                        let (cx, cy, angle_deg) = positions[idx];
                        let resized = image::imageops::resize(
                            &posters[idx],
                            POSTER_W,
                            POSTER_H,
                            image::imageops::FilterType::Lanczos3,
                        );
                        rotate_and_stamp(&mut canvas, resized, cx, cy, angle_deg);
                    }
                }
            }

            let overlay = config_owned
                .as_ref()
                .map(|c| &c.overlay)
                .unwrap_or(&CollectionOverlay::None);
            let area = if duotone {
                OverlayArea::duotone(aspect, Some(brand_color.unwrap_or(seed)))
            } else {
                OverlayArea::standard(layout == CollectionPosterLayout::None)
            };
            let render = |name: &str| -> anyhow::Result<Vec<u8>> {
                let mut cover = canvas.clone();
                apply_overlay_sync(
                    &mut cover,
                    overlay,
                    name,
                    logo_image.clone(),
                    area,
                )?;
                encode_jpeg_rgba(cover)
            };
            let localized = if shows_name(overlay) {
                translated_owned
                    .into_iter()
                    .map(|(language, title)| Ok((language, render(&title)?)))
                    .collect::<anyhow::Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            Ok((render(&name_owned)?, localized))
        })
        .await??;

        Ok(covers)
    }

    async fn load_poster_images(urls: &[String], limit: usize) -> Vec<RgbaImage> {
        futures::stream::iter(
            urls.iter()
                .take(limit)
                .cloned()
                .map(|url| async move {
                    let img = if url.contains("://") {
                        Self::fetch_rgba(&url).await
                    } else {
                        Self::read_rgba(&url).await
                    };
                    img
                }),
        )
        // Keep source order stable while downloading up to eight images at
        // once. The old serial loop made a single generated image wait for
        // every remote poster in sequence.
        .buffered(8)
        .filter_map(|image| async move { image.ok() })
        .collect()
        .await
    }

    async fn fetch_rgb(url: &str) -> anyhow::Result<RgbImage> {
        let bytes = HTTP_CLIENT
            .get(url)
            .send()
            .await?
            .bytes()
            .await?;
        Ok(image::load_from_memory(&bytes)?.into_rgb8())
    }

    async fn read_rgb(path: &str) -> anyhow::Result<RgbImage> {
        let bytes = tokio::fs::read(path).await?;
        Ok(image::load_from_memory(&bytes)?.into_rgb8())
    }

    async fn fetch_rgba(url: &str) -> anyhow::Result<RgbaImage> {
        // A TMDB logo may be stored as an SVG, which `image` cannot decode.
        let url = crate::addons::tmdb::tmdb_bitmap_url(url);
        let bytes = HTTP_CLIENT
            .get(url.as_ref())
            .send()
            .await?
            .bytes()
            .await?;
        Ok(image::load_from_memory(&bytes)?.into_rgba8())
    }

    async fn read_rgba(path: &str) -> anyhow::Result<RgbaImage> {
        let bytes = tokio::fs::read(path).await?;
        Ok(image::load_from_memory(&bytes)?.into_rgba8())
    }
}

/// Builds the query that finds a collection's own member items, for poster
/// selection. Regression: this used to filter only by `collection_media_kind`
/// with no membership scoping at all (no `parent_id`, no `filter_rules`), so
/// the generated collage pulled arbitrary movies/shows matching that kind from
/// the whole library rather than this collection's actual members. Mirrors the
/// scoping `/items?parentId=` already uses (`api/items.rs`):
/// - A "collection of collections" group container holds children via
///   `parent_id`, regardless of its own `collection_kind` — same as
///   `group_container_has_visible_content`'s walk above.
/// - A Manual collection holds members via `media_relations`; `parent` (in
///   addition to `parent_id`) is what makes `get_by_filter_inner` take that
///   join path instead of a literal `parent_id` scan.
/// - A Smart collection floats freely (no `parent_id`) and is scoped by
///   `filter_rules` alone. `smart_filter_override` lets a caller preview an
///   unsaved filter edit without it ever being persisted.
///
/// Items come in the order the collection lists them (`cover_sort`).
fn collection_item_filter(
    collection: &db::Media,
    smart_filter_override: Option<&CollectionFilter>,
) -> db::MediaFilter {
    match &collection.kind {
        db::MediaKind::Collection => {
            let (sort_by, sort_order) = cover_sort(collection, smart_filter_override);
            if collection.collection_media_kind
                == Some(db::CollectionMediaKind::Collection)
            {
                return db::MediaFilter {
                    kind: Some(vec![db::MediaKind::Collection]),
                    sort_by,
                    sort_order,
                    parent_id: Some(collection.id),
                    limit: Some(8),
                    ..Default::default()
                };
            }
            let kinds = match &collection.collection_media_kind {
                Some(db::CollectionMediaKind::Movie) => vec![db::MediaKind::Movie],
                Some(db::CollectionMediaKind::Series) => vec![db::MediaKind::Series],
                Some(db::CollectionMediaKind::Episode) => vec![db::MediaKind::Episode],
                Some(db::CollectionMediaKind::Mixed) => {
                    vec![db::MediaKind::Movie, db::MediaKind::Series]
                }
                Some(db::CollectionMediaKind::Music) => {
                    vec![db::MediaKind::Album, db::MediaKind::Artist]
                }
                Some(db::CollectionMediaKind::Playlist) => {
                    vec![db::MediaKind::Playlist]
                }
                Some(db::CollectionMediaKind::Recording) => {
                    vec![db::MediaKind::Recording]
                }
                Some(db::CollectionMediaKind::Collection) => {
                    unreachable!("handled above")
                }
                None => vec![db::MediaKind::Movie, db::MediaKind::Series],
            };
            if collection.collection_kind == Some(db::CollectionKind::Manual) {
                db::MediaFilter {
                    kind: Some(kinds),
                    sort_by,
                    sort_order,
                    parent_id: Some(collection.id),
                    parent: Some(collection.clone()),
                    limit: Some(8),
                    ..Default::default()
                }
            } else {
                db::MediaFilter {
                    kind: Some(kinds),
                    sort_by,
                    sort_order,
                    filter_rules: smart_filter_override
                        .cloned()
                        .or_else(|| {
                            collection
                                .parse_smart_filter()
                                .cloned()
                        }),
                    limit: Some(8),
                    ..Default::default()
                }
            }
        }
        _ => db::MediaFilter {
            parent_id: Some(collection.id),
            limit: Some(8),
            ..Default::default()
        },
    }
}

/// Whether the collection lists upcoming titles. Only smart collections use
/// their filter.
fn lists_upcoming(
    collection: &db::Media,
    smart_filter_override: Option<&CollectionFilter>,
) -> bool {
    collection.collection_kind != Some(db::CollectionKind::Manual)
        && smart_filter_override
            .or_else(|| collection.parse_smart_filter())
            .is_some_and(CollectionFilter::requires_upcoming)
}

/// The order `/items` lists the collection in when the client picks none, so
/// its cover shows the titles at the top. Empty means the query's own order,
/// also for sorts on a user's own data: the cover is shared by everyone.
fn cover_sort(
    collection: &db::Media,
    smart_filter_override: Option<&CollectionFilter>,
) -> (Vec<ItemSortBy>, Vec<SortOrder>) {
    let sort_by = collection
        .collection_default_sort
        .clone()
        .unwrap_or_default();
    if sort_by.is_empty() {
        return if lists_upcoming(collection, smart_filter_override) {
            (
                vec![ItemSortBy::DigitalReleaseDate],
                vec![SortOrder::Ascending],
            )
        } else {
            Default::default()
        };
    }
    if sort_by
        .iter()
        .any(|sort| {
            matches!(
                sort,
                ItemSortBy::DatePlayed
                    | ItemSortBy::PlayCount
                    | ItemSortBy::IsPlayed
                    | ItemSortBy::IsUnplayed
                    | ItemSortBy::IsFavoriteOrLiked
                    | ItemSortBy::DateWatchlisted
            )
        })
    {
        return Default::default();
    }
    let sort_order = collection
        .collection_default_sort_order
        .clone()
        .unwrap_or_default();
    (sort_by, sort_order)
}

/// `collection_item_filter` for the titles a cover is made from: at most
/// `limit`, without the unreleased ones browsing hides.
async fn cover_title_filter(
    collection: &db::Media,
    smart_filter_override: Option<&CollectionFilter>,
    limit: u32,
    db: &sqlx::SqlitePool,
) -> db::MediaFilter {
    let digital_released_before = if lists_upcoming(collection, smart_filter_override) {
        None
    } else {
        db::Settings::get_config_or_default(db)
            .await
            .release_date_threshold()
    };
    db::MediaFilter {
        limit: Some(limit),
        digital_released_before,
        ..collection_item_filter(collection, smart_filter_override)
    }
}

/// Whether the collection's items differ per user (favourites or watchlist
/// rule, or recordings, which are as visible as their channel). Its image is shared by everyone, so it must not show any one user's
/// items.
fn is_per_user(
    collection: &db::Media,
    smart_filter_override: Option<&CollectionFilter>,
) -> bool {
    collection.collection_media_kind == Some(db::CollectionMediaKind::Recording)
        || smart_filter_override
            .or_else(|| collection.parse_smart_filter())
            .is_some_and(CollectionFilter::is_per_user)
}

/// Collect distinct poster image paths/URLs from collection items.
/// Whether `overlay` draws the collection's name: a Text overlay without
/// custom text.
fn shows_name(overlay: &CollectionOverlay) -> bool {
    matches!(overlay, CollectionOverlay::Text { text: None, .. })
}

/// Whether `collection`'s generated cover draws its name: through its
/// overlay, or, with no image config, as the label of the backdrop fallback
/// used when it has no posters.
async fn draws_name(collection: &db::Media, db: &sqlx::SqlitePool) -> bool {
    match &collection.collection_image_config {
        Some(config) => shows_name(&config.overlay),
        // Same lookup as `generate_localized`: no config means a grid.
        None => collect_poster_urls(
            collection.id,
            collection,
            db,
            GRID_SOURCE_POSTER_LIMIT as u32,
            None,
        )
        .await
        .is_empty(),
    }
}

async fn collect_poster_urls(
    _id: Uuid,
    collection: &db::Media,
    db: &sqlx::SqlitePool,
    limit: u32,
    smart_filter_override: Option<&CollectionFilter>,
) -> Vec<String> {
    if is_per_user(collection, smart_filter_override) {
        return Vec::new();
    }
    // Inspect extra records so duplicate artwork does not consume a grid cell.
    let filter = cover_title_filter(
        collection,
        smart_filter_override,
        limit.saturating_mul(2),
        db,
    )
    .await;
    let Ok(result) = db::Media::get_by_filter(db, &filter).await else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    result
        .records
        .iter()
        .filter_map(|m| {
            m.images
                .get(ImageKind::Primary)
                .map(|i| {
                    i.path
                        .clone()
                })
                .or_else(|| {
                    m.images
                        .get(ImageKind::Backdrop)
                        .map(|i| {
                            i.path
                                .clone()
                        })
                })
        })
        .filter(|path| seen.insert(path.clone()))
        .take(limit as usize)
        .collect()
}

/// Whether `collection` is a member of a group container ("collection of
/// collections"), which shows its members as portrait posters.
async fn is_group_member(collection: &db::Media, db: &sqlx::SqlitePool) -> bool {
    let Some(parent_id) = collection.parent_id else {
        return false;
    };
    matches!(
        db::Media::get_by_id(db, &parent_id).await,
        Ok(Some(parent)) if parent.kind == db::MediaKind::Collection
            && parent.collection_media_kind == Some(db::CollectionMediaKind::Collection)
    )
}

/// Posters for a group container: the first poster of each member
/// collection's own items, skipping one already picked from an earlier
/// member.
async fn container_poster_urls(
    container: &db::Media,
    db: &sqlx::SqlitePool,
    limit: u32,
) -> Vec<String> {
    let Ok(members) =
        db::Media::get_by_filter(db, &collection_item_filter(container, None)).await
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for member in members
        .records
        .iter()
        .filter(|member| {
            member.collection_media_kind != Some(db::CollectionMediaKind::Collection)
                && !is_per_user(member, None)
        })
    {
        if urls.len() >= limit as usize {
            break;
        }
        // A few candidates, in case two members share the same top title.
        let filter = cover_title_filter(member, None, 5, db).await;
        let Ok(items) = db::Media::get_by_filter(db, &filter).await else {
            continue;
        };
        if let Some(path) = items
            .records
            .iter()
            .filter_map(|item| {
                item.images
                    .get(ImageKind::Primary)
            })
            .map(|image| {
                image
                    .path
                    .clone()
            })
            .find(|path| !seen.contains(path))
        {
            seen.insert(path.clone());
            urls.push(path);
        }
    }
    urls
}

/// Find a backdrop or poster URL from collection items (for the legacy single-image path).
async fn find_backdrop_url_from_collection(
    collection: &db::Media,
    db: &sqlx::SqlitePool,
) -> anyhow::Result<String> {
    if is_per_user(collection, None) {
        anyhow::bail!(
            "collection {} lists different items per user",
            collection.id
        );
    }
    let filter = cover_title_filter(collection, None, 8, db).await;
    let items = db::Media::get_by_filter(db, &filter)
        .await?
        .records;

    items
        .iter()
        .find_map(|m| {
            m.images
                .get(ImageKind::Backdrop)
                .map(|i| {
                    i.path
                        .clone()
                })
        })
        .or_else(|| {
            items
                .iter()
                .find_map(|m| {
                    m.images
                        .get(ImageKind::Primary)
                        .map(|i| {
                            i.path
                                .clone()
                        })
                })
        })
        .ok_or_else(|| {
            anyhow::anyhow!("no image found for collection {}", collection.id)
        })
}

/// Poster positions (canvas center_x, center_y, clockwise angle°) for a given layout and n posters.
fn layout_positions(layout: CollectionPosterLayout, n: usize) -> Vec<(i64, i64, f32)> {
    let positions = match layout {
        // No posters are stamped for these layouts — None skips them entirely,
        // Grid is rendered as one transformed 3×3 plane by `stamp_grid`, and
        // Duotone slices them into its background.
        CollectionPosterLayout::None
        | CollectionPosterLayout::Grid
        | CollectionPosterLayout::Duotone => Vec::new(),
        // Clean horizontal shelf, barely overlapping.
        CollectionPosterLayout::Row => match n {
            1 => vec![(720, 270, 0.0)],
            2 => vec![(645, 270, 0.0), (795, 270, 0.0)],
            3 => vec![(570, 270, 0.0), (715, 270, 0.0), (860, 270, 0.0)],
            _ => vec![
                (515, 270, 0.0),
                (638, 270, 0.0),
                (762, 270, 0.0),
                (885, 270, 0.0),
            ],
        },
        // Wide artistic scatter with bold angles and height variation.
        CollectionPosterLayout::Scatter => match n {
            1 => vec![(720, 270, 0.0)],
            2 => vec![(628, 288, -14.0), (808, 248, 16.0)],
            3 => vec![(570, 298, -17.0), (718, 245, 10.0), (850, 285, -11.0)],
            _ => vec![
                (545, 302, -19.0),
                (668, 240, 13.0),
                (778, 296, -9.0),
                (882, 244, 17.0),
            ],
        },
    };

    if matches!(
        layout,
        CollectionPosterLayout::Row | CollectionPosterLayout::Scatter
    ) {
        positions
            .into_iter()
            .map(|(x, y, angle)| (x + 50, y, angle))
            .collect()
    } else {
        positions
    }
}

/// Apply rounded corners (CORNER_RADIUS px) to an RGBA image in-place.
fn apply_rounded_corners(img: &mut RgbaImage) {
    let w = img.width();
    let h = img.height();
    let r = CORNER_RADIUS as f32;
    for py in 0..h {
        for px in 0..w {
            let fx = px as f32;
            let fy = py as f32;
            let in_corner = (fx < r && fy < r)
                || (fx > w as f32 - r - 1.0 && fy < r)
                || (fx < r && fy > h as f32 - r - 1.0)
                || (fx > w as f32 - r - 1.0 && fy > h as f32 - r - 1.0);
            if in_corner {
                let cx = if fx < r { r } else { w as f32 - r - 1.0 };
                let cy = if fy < r { r } else { h as f32 - r - 1.0 };
                if ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() > r {
                    img.get_pixel_mut(px, py)[3] = 0;
                }
            }
        }
    }
}

/// Build a non-overlapping 3×3 poster sheet, then project it as a single
/// skewed plane. The plane starts beyond the text area and is intentionally
/// larger than the output canvas, so it reads as a background element.
fn stamp_grid(canvas: &mut RgbaImage, posters: &[RgbaImage]) {
    let (grid_w, grid_h) = grid_dimensions();
    let mut grid = RgbaImage::new(grid_w, grid_h);

    let prepared_posters: Vec<RgbaImage> = posters
        .iter()
        .map(|poster| {
            let mut resized = image::imageops::resize(
                poster,
                GRID_POSTER_W,
                GRID_POSTER_H,
                image::imageops::FilterType::Lanczos3,
            );
            apply_rounded_corners(&mut resized);
            resized
        })
        .collect();

    // Smaller collections still need a complete background plane. Reuse their
    // prepared posters cyclically instead of resizing the same image per cell.
    for idx in 0..GRID_POSTER_LIMIT {
        let poster = &prepared_posters[idx % prepared_posters.len()];
        let col = idx % GRID_COLUMNS;
        let row = idx / GRID_COLUMNS;
        let x = col as u32 * (GRID_POSTER_W + GRID_GUTTER);
        let y = row as u32 * (GRID_POSTER_H + GRID_GUTTER);
        image::imageops::overlay(&mut grid, poster, x.into(), y.into());
    }

    // An affine projection with a subtle clockwise rotation and horizontal
    // shear. Its centre sits off the right edge; most of the 3×3 sheet is
    // therefore clipped, leaving roughly the right third of the image visible.
    let (a, b, c, d) = (0.74f32, -0.23f32, 0.23f32, 0.71f32);
    let determinant = a * d - b * c;
    let centre_x = 835.0;
    let centre_y = 320.0;
    let half_w = grid_w as f32 / 2.0;
    let half_h = grid_h as f32 / 2.0;
    let mut projected = RgbaImage::new(OUT_W, OUT_H);

    for y in 0..OUT_H {
        for x in 0..OUT_W {
            let dx = x as f32 - centre_x;
            let dy = y as f32 - centre_y;
            let src_x = (d * dx - b * dy) / determinant + half_w;
            let src_y = (-c * dx + a * dy) / determinant + half_h;
            if src_x < 0.0
                || src_y < 0.0
                || src_x >= (grid_w - 1) as f32
                || src_y >= (grid_h - 1) as f32
            {
                continue;
            }

            let x0 = src_x as u32;
            let y0 = src_y as u32;
            let x1 = x0 + 1;
            let y1 = y0 + 1;
            let tx = src_x.fract();
            let ty = src_y.fract();
            let interpolate = |p00: u8, p10: u8, p01: u8, p11: u8| {
                let top = p00 as f32 + (p10 as f32 - p00 as f32) * tx;
                let bottom = p01 as f32 + (p11 as f32 - p01 as f32) * tx;
                (top + (bottom - top) * ty) as u8
            };
            let p00 = grid
                .get_pixel(x0, y0)
                .0;
            let p10 = grid
                .get_pixel(x1, y0)
                .0;
            let p01 = grid
                .get_pixel(x0, y1)
                .0;
            let p11 = grid
                .get_pixel(x1, y1)
                .0;
            projected.put_pixel(
                x,
                y,
                Rgba([
                    interpolate(p00[0], p10[0], p01[0], p11[0]),
                    interpolate(p00[1], p10[1], p01[1], p11[1]),
                    interpolate(p00[2], p10[2], p01[2], p11[2]),
                    interpolate(p00[3], p10[3], p01[3], p11[3]),
                ]),
            );
        }
    }

    image::imageops::overlay(canvas, &projected, 0, 0);
}

fn grid_dimensions() -> (u32, u32) {
    let rows = GRID_POSTER_LIMIT.div_ceil(GRID_COLUMNS) as u32;
    (
        GRID_COLUMNS as u32 * GRID_POSTER_W + (GRID_COLUMNS as u32 - 1) * GRID_GUTTER,
        rows * GRID_POSTER_H + (rows - 1) * GRID_GUTTER,
    )
}

/// Rotate `poster` by `angle_deg` (clockwise) and stamp it onto `canvas`
/// so its centre lands at (`cx`, `cy`).
fn rotate_and_stamp(
    canvas: &mut RgbaImage,
    mut poster: RgbaImage,
    cx: i64,
    cy: i64,
    angle_deg: f32,
) {
    apply_rounded_corners(&mut poster);

    let pw = poster.width();
    let ph = poster.height();

    // Embed the poster centred in a square big enough that rotation never clips it.
    let buf_size = ROTATION_CANVAS;
    let ox = ((buf_size - pw) / 2) as i64;
    let oy = ((buf_size - ph) / 2) as i64;
    let mut buf = RgbaImage::new(buf_size, buf_size);
    image::imageops::overlay(&mut buf, &poster, ox, oy);

    // Bilinear inverse-mapping rotation (no external imageproc dep needed).
    let bx = buf_size as i32;
    let by = buf_size as i32;
    let half_x = buf_size as f32 / 2.0;
    let half_y = buf_size as f32 / 2.0;
    let theta = angle_deg * std::f32::consts::PI / 180.0;
    let cos_a = theta.cos();
    let sin_a = theta.sin();
    let mut rotated = RgbaImage::new(buf_size, buf_size);
    for oy in 0..buf_size {
        for ox in 0..buf_size {
            let fx = ox as f32 - half_x;
            let fy = oy as f32 - half_y;
            // Inverse rotation (CW angle → CCW inverse)
            let src_x = fx * cos_a + fy * sin_a + half_x;
            let src_y = -fx * sin_a + fy * cos_a + half_y;
            if src_x >= 0.0
                && src_x < (bx - 1) as f32
                && src_y >= 0.0
                && src_y < (by - 1) as f32
            {
                let x0 = src_x as u32;
                let y0 = src_y as u32;
                let x1 = (x0 + 1).min(buf_size - 1);
                let y1 = (y0 + 1).min(buf_size - 1);
                let fx2 = src_x.fract();
                let fy2 = src_y.fract();
                let p00 = buf
                    .get_pixel(x0, y0)
                    .0;
                let p10 = buf
                    .get_pixel(x1, y0)
                    .0;
                let p01 = buf
                    .get_pixel(x0, y1)
                    .0;
                let p11 = buf
                    .get_pixel(x1, y1)
                    .0;
                let interp = |a: u8, b: u8, c: u8, d: u8| -> u8 {
                    let top = a as f32 + (b as f32 - a as f32) * fx2;
                    let bot = c as f32 + (d as f32 - c as f32) * fx2;
                    (top + (bot - top) * fy2) as u8
                };
                rotated.put_pixel(
                    ox,
                    oy,
                    Rgba([
                        interp(p00[0], p10[0], p01[0], p11[0]),
                        interp(p00[1], p10[1], p01[1], p11[1]),
                        interp(p00[2], p10[2], p01[2], p11[2]),
                        interp(p00[3], p10[3], p01[3], p11[3]),
                    ]),
                );
            }
        }
    }

    let stamp_x = cx - buf_size as i64 / 2;
    let stamp_y = cy - buf_size as i64 / 2;
    image::imageops::overlay(canvas, &rotated, stamp_x, stamp_y);
}

/// Where [`apply_overlay_sync`] draws the title or logo.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OverlayArea {
    /// Centre the overlay horizontally instead of starting it at `left`.
    centered: bool,
    left: i32,
    text_max_w: f32,
    /// Top of the text block; centred vertically when `None`.
    text_top: Option<i32>,
    logo_max_w: u32,
    logo_max_h: u32,
    /// Vertical centre of the logo; the canvas centre when `None`.
    logo_center_y: Option<i32>,
    /// Brand color bloomed behind a streaming logo.
    glow: Option<[u8; 3]>,
}

impl OverlayArea {
    /// The poster layouts' area: centred for [`CollectionPosterLayout::None`],
    /// where no posters reserve space on one side, otherwise the text box on
    /// the left.
    fn standard(centered: bool) -> Self {
        Self {
            centered,
            left: TEXT_LEFT_MARGIN,
            text_max_w: if centered {
                OUT_W as f32 * 0.85
            } else {
                TEXT_AREA_END as f32 - TEXT_LEFT_MARGIN as f32
            },
            text_top: None,
            logo_max_w: if centered {
                (OUT_W as f32 * 0.7) as u32
            } else {
                (OUT_W as f32 * 0.34) as u32
            },
            logo_max_h: if centered {
                OUT_H * 9 / 25
            } else {
                OUT_H * 3 / 10
            },
            logo_center_y: None,
            glow: None,
        }
    }

    /// The Duotone layout's area: upper left, over the dark title pool.
    fn duotone(aspect: duotone_cover::Aspect, glow: Option<[u8; 3]>) -> Self {
        let title = aspect.title_box();
        Self {
            centered: false,
            left: title.left,
            text_max_w: title.text_max_w,
            text_top: Some(title.top),
            logo_max_w: title.logo_max_w,
            logo_max_h: title.logo_max_h,
            logo_center_y: Some(title.top + title.logo_max_h as i32 / 2),
            glow,
        }
    }
}

/// Sync overlay renderer — called from inside `spawn_blocking`.
/// `logo_image` is the already-downloaded streaming logo (if any).
fn apply_overlay_sync(
    canvas: &mut RgbaImage,
    overlay: &CollectionOverlay,
    fallback_name: &str,
    logo_image: Option<RgbaImage>,
    area: OverlayArea,
) -> anyhow::Result<()> {
    let (canvas_w, canvas_h) = canvas.dimensions();
    let centered = area.centered;
    match overlay {
        CollectionOverlay::None => {}
        CollectionOverlay::Text {
            text,
            font_size,
            font_family,
            font_weight,
        } => {
            let label = text
                .as_deref()
                .unwrap_or(fallback_name);
            let size = (*font_size).unwrap_or(90) as f32;
            let font_bytes = collection_font_bytes(font_family.unwrap_or_default());
            let mut font = FontRef::try_from_slice(font_bytes)
                .map_err(|e| anyhow::anyhow!("font load: {e:?}"))?;
            use ab_glyph::VariableFont;
            let weight = match font_weight.unwrap_or_default() {
                CollectionFontWeight::Regular => 400.0,
                CollectionFontWeight::Bold => 700.0,
            };
            let _ = font.set_variation(b"wght", weight);
            let fallbacks = fallback_fonts(weight);

            let max_w = area.text_max_w;
            let scale = PxScale::from(size);

            let lines = wrap_words(&font, scale, label, max_w);

            let sf = font.as_scaled(scale);
            let line_h = sf.ascent() - sf.descent();
            let line_gap = line_h * 0.18;
            let step = line_h + line_gap;
            let total_h = step * lines.len() as f32 - line_gap;
            let start_y = area
                .text_top
                .unwrap_or(((canvas_h as f32 - total_h) / 2.0) as i32);

            for (i, line) in lines
                .iter()
                .enumerate()
            {
                let y = start_y + (i as f32 * step) as i32;
                let x = if centered {
                    ((canvas_w as f32 - measure_text_width(&font, scale, line)) / 2.0)
                        as i32
                } else {
                    area.left
                };
                draw_text_with_fallback(
                    canvas,
                    Rgba([255, 255, 255, 255]),
                    x,
                    y,
                    scale,
                    &font,
                    &fallbacks,
                    line,
                );
            }
        }
        CollectionOverlay::StreamingLogo { .. } => {
            if let Some(logo) = logo_image {
                let max_logo_h = area.logo_max_h;
                let max_logo_w = area.logo_max_w;
                let scale = (max_logo_h as f32 / logo.height() as f32)
                    .min(max_logo_w as f32 / logo.width() as f32);
                let lw = (logo.width() as f32 * scale) as u32;
                let lh = (logo.height() as f32 * scale) as u32;
                let scaled = image::imageops::resize(
                    &logo,
                    lw,
                    lh,
                    image::imageops::FilterType::Lanczos3,
                );
                let lx = if centered {
                    (canvas_w.saturating_sub(lw) / 2) as i64
                } else {
                    area.left as i64
                };
                let ly = area
                    .logo_center_y
                    .map_or((canvas_h.saturating_sub(lh) / 2) as i64, |cy| {
                        (cy - lh as i32 / 2).max(0) as i64
                    });
                if let Some(color) = area.glow {
                    duotone_cover::glow(
                        canvas,
                        lx as f32 + lw as f32 / 2.0,
                        ly as f32 + lh as f32 / 2.0,
                        lw.max(lh) as f32 * 0.8,
                        color,
                    );
                }
                let mut shadow = scaled.clone();
                for pixel in shadow.pixels_mut() {
                    if pixel[3] > 0 {
                        pixel[0] = 0;
                        pixel[1] = 0;
                        pixel[2] = 0;
                        pixel[3] = (pixel[3] as f32 * 0.35) as u8;
                    }
                }
                image::imageops::overlay(canvas, &shadow, lx + 3, ly + 3);
                image::imageops::overlay(canvas, &scaled, lx, ly);
            }
        }
    }
    Ok(())
}

fn provider_wordmark(provider_name: Option<&str>) -> Option<RgbaImage> {
    let bytes = match provider_name?
        .to_ascii_lowercase()
        .as_str()
    {
        "netflix" => PROVIDER_LOGO_NETFLIX,
        "amazon prime video" | "prime video" => PROVIDER_LOGO_PRIME_VIDEO,
        "disney plus" | "disney+" => PROVIDER_LOGO_DISNEY_PLUS,
        "max" | "hbo max" => PROVIDER_LOGO_MAX,
        "hulu" => PROVIDER_LOGO_HULU,
        "paramount plus" | "paramount+" => PROVIDER_LOGO_PARAMOUNT_PLUS,
        "crunchyroll" => PROVIDER_LOGO_CRUNCHYROLL,
        "apple tv plus" | "apple tv+" | "apple tv" => PROVIDER_LOGO_APPLE_TV,
        "viaplay" => PROVIDER_LOGO_VIAPLAY,
        "skyshowtime" => PROVIDER_LOGO_SKYSHOWTIME,
        "peacock" => PROVIDER_LOGO_PEACOCK,
        "mubi" => PROVIDER_LOGO_MUBI,
        "pluto tv" => PROVIDER_LOGO_PLUTO_TV,
        "youtube" | "youtube premium" => PROVIDER_LOGO_YOUTUBE,
        "amc+" | "amc plus" => PROVIDER_LOGO_AMC_PLUS,
        "adn" | "animation digital network" => PROVIDER_LOGO_ADN,
        "funimation now" | "funimation" => PROVIDER_LOGO_FUNIMATION_NOW,
        "illico+" | "illico plus" => PROVIDER_LOGO_ILLICO_PLUS,
        "sky mais" | "skymais" => PROVIDER_LOGO_SKY_MAIS,
        "c more" | "cmore" => PROVIDER_LOGO_C_MORE,
        "foxtel now" => PROVIDER_LOGO_FOXTEL_NOW,
        "jiohotstar" => PROVIDER_LOGO_JIOHOTSTAR,
        "wetv" => PROVIDER_LOGO_WETV,
        "chorki" => PROVIDER_LOGO_CHORKI,
        "tvp vod" => PROVIDER_LOGO_TVP_VOD,
        "kwelitv" => PROVIDER_LOGO_KWELITV,
        "vidio" => PROVIDER_LOGO_VIDIO,
        "vivamax" => PROVIDER_LOGO_VIVAMAX,
        "ruutu" => PROVIDER_LOGO_RUUTU,
        "samsung tv plus" => PROVIDER_LOGO_SAMSUNG_TV_PLUS,
        "craftsy" => PROVIDER_LOGO_CRAFTSY,
        "mx player" => PROVIDER_LOGO_MX_PLAYER,
        "axn now" | "axnnow" => PROVIDER_LOGO_AXN_NOW,
        "claro video" => PROVIDER_LOGO_CLARO_VIDEO,
        "dimsum" => PROVIDER_LOGO_DIMSUM,
        "catchplay+" | "catchplay" => PROVIDER_LOGO_CATCHPLAY,
        "fanatiz" => PROVIDER_LOGO_FANATIZ,
        "movistar plus+" | "movistar+" | "movistar plus" => PROVIDER_LOGO_MOVISTAR_PLUS,
        "discovery+" | "discovery plus" => PROVIDER_LOGO_DISCOVERY_PLUS,
        "kocowa" => PROVIDER_LOGO_KOCOWA,
        "toku" => PROVIDER_LOGO_TOKU,
        "watcha" => PROVIDER_LOGO_WATCHA,
        "wakanim" => PROVIDER_LOGO_WAKANIM,
        "dplay" => PROVIDER_LOGO_DPLAY,
        "filmdoo" => PROVIDER_LOGO_FILMDOO,
        "globoplay" => PROVIDER_LOGO_GLOBOPLAY,
        "mtv katsomo" => PROVIDER_LOGO_MTV_KATSOMO,
        "u-next" | "unext" => PROVIDER_LOGO_U_NEXT,
        "rcti+" | "rcti plus" => PROVIDER_LOGO_RCTI_PLUS,
        "nfl+" | "nfl plus" => PROVIDER_LOGO_NFL_PLUS,
        "nasa+" | "nasa plus" => PROVIDER_LOGO_NASA_PLUS,
        "iwanttfc" | "iwant" => PROVIDER_LOGO_IWANTTFC,
        "kapamilya online live" => PROVIDER_LOGO_KAPAMILYA_ONLINE_LIVE,
        "hayu" => PROVIDER_LOGO_HAYU,
        "watch it" => PROVIDER_LOGO_WATCH_IT,
        "stan" => PROVIDER_LOGO_STAN,
        "shudder" => PROVIDER_LOGO_SHUDDER,
        "roxi" => PROVIDER_LOGO_ROXI,
        _ => return None,
    };
    image::load_from_memory(bytes)
        .ok()
        .map(|image| image.into_rgba8())
}

/// A title card's title size, and the smallest it shrinks to for a long one.
const TITLE_CARD_TITLE_PX: f32 = 84.0;
const TITLE_CARD_MIN_TITLE_PX: f32 = 44.0;
const TITLE_CARD_YEAR_PX: f32 = 44.0;

/// A portrait Duotone card with `title` in bold in the upper-left title box,
/// and `year` on a smaller line under it.
fn title_card(title: &str, year: Option<i32>) -> anyhow::Result<Vec<u8>> {
    use ab_glyph::VariableFont;
    let aspect = duotone_cover::Aspect::Portrait;
    let mut canvas = duotone_cover::render(
        &[],
        duotone_cover::seed_color(&[], title),
        title,
        aspect,
    );
    let area = OverlayArea::duotone(aspect, None);
    let font_bytes = collection_font_bytes(CollectionFontFamily::default());
    let load = |weight: f32| -> anyhow::Result<FontRef<'static>> {
        let mut font = FontRef::try_from_slice(font_bytes)
            .map_err(|e| anyhow::anyhow!("font load: {e:?}"))?;
        let _ = font.set_variation(b"wght", weight);
        Ok(font)
    };
    let bold = load(700.0)?;
    let bold_fallbacks = fallback_fonts(700.0);

    // A long title shrinks until it fits the box in at most four lines.
    let mut size = TITLE_CARD_TITLE_PX;
    let lines = loop {
        let scale = PxScale::from(size);
        let lines = wrap_words(&bold, scale, title, area.text_max_w);
        let fits = lines.len() <= 4
            && lines
                .iter()
                .all(|line| measure_text_width(&bold, scale, line) <= area.text_max_w);
        if fits || size <= TITLE_CARD_MIN_TITLE_PX {
            break lines;
        }
        size -= 8.0;
    };
    let scale = PxScale::from(size);
    let line_h = {
        let scaled = bold.as_scaled(scale);
        scaled.ascent() - scaled.descent()
    };
    let mut y = area
        .text_top
        .unwrap_or_default() as f32;
    for line in &lines {
        draw_text_with_fallback(
            &mut canvas,
            Rgba([255, 255, 255, 255]),
            area.left,
            y as i32,
            scale,
            &bold,
            &bold_fallbacks,
            line,
        );
        y += line_h * 1.18;
    }
    if let Some(year) = year {
        let regular = load(400.0)?;
        draw_text_with_fallback(
            &mut canvas,
            Rgba([220, 220, 220, 255]),
            area.left,
            (y + line_h * 0.1) as i32,
            PxScale::from(TITLE_CARD_YEAR_PX),
            &regular,
            &fallback_fonts(400.0),
            &year.to_string(),
        );
    }
    encode_jpeg_rgba(canvas)
}

/// Break `text` into lines where each line fits within `max_w` pixels at `scale`.
fn wrap_words(
    font: &FontRef<'_>,
    scale: PxScale,
    text: &str,
    max_w: f32,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if !current.is_empty() && measure_text_width(font, scale, &candidate) > max_w {
            lines.push(current);
            current = word.to_string();
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(text.to_string());
    }
    lines
}

fn solid_background() -> RgbImage {
    RgbImage::from_pixel(OUT_W, OUT_H, Rgb([0, 0, 0]))
}

fn parse_hex_color(value: &str) -> Option<[u8; 3]> {
    let value = value.strip_prefix('#')?;
    if value.len() != 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&value[0..2], 16).ok()?,
        u8::from_str_radix(&value[2..4], 16).ok()?,
        u8::from_str_radix(&value[4..6], 16).ok()?,
    ])
}

fn gradient_background(color: [u8; 3]) -> RgbaImage {
    let mut image = RgbaImage::new(OUT_W, OUT_H);
    for y in 0..OUT_H {
        let t = y as f32 / (OUT_H.saturating_sub(1)) as f32;
        let factor = 0.7 + t * 0.3;
        let pixel = Rgba([
            (color[0] as f32 * factor) as u8,
            (color[1] as f32 * factor) as u8,
            (color[2] as f32 * factor) as u8,
            255,
        ]);
        for x in 0..OUT_W {
            image.put_pixel(x, y, pixel);
        }
    }
    image
}

/// Blend a semi-transparent black overlay over the image to darken it,
/// matching Jellyfin's `SKColors.Black.WithAlpha(0x78)` step.
fn apply_dark_overlay(mut img: RgbImage) -> RgbImage {
    let inv = 1.0 - OVERLAY_ALPHA;
    for pixel in img.pixels_mut() {
        pixel[0] = (pixel[0] as f32 * inv) as u8;
        pixel[1] = (pixel[1] as f32 * inv) as u8;
        pixel[2] = (pixel[2] as f32 * inv) as u8;
    }
    img
}

/// Render the library name centered on the image in white text.
fn draw_label(mut img: RgbImage, name: &str) -> anyhow::Result<RgbImage> {
    let font = FontRef::try_from_slice(FONT_BOLD)
        .map_err(|e| anyhow::anyhow!("font load failed: {e:?}"))?;

    // Start at ~20% of image height and scale down until it fits within 90% width.
    let mut scale = PxScale::from(OUT_H as f32 * 0.20);
    let max_width = OUT_W as f32 * MAX_TEXT_FRACTION;
    let mut tw = measure_text_width(&font, scale, name);
    if tw > max_width {
        scale = PxScale::from(scale.x * max_width / tw);
        tw = measure_text_width(&font, scale, name);
    }

    let text_height = {
        let sf = font.as_scaled(scale);
        sf.ascent() - sf.descent()
    };

    let x = ((OUT_W as f32 - tw) / 2.0) as i32;
    let y = ((OUT_H as f32 - text_height) / 2.0) as i32;

    draw_text_mut(&mut img, Rgb([255, 255, 255]), x, y, scale, &font, name);

    Ok(img)
}

fn measure_text_width(font: &FontRef<'_>, scale: PxScale, text: &str) -> f32 {
    let scaled = font.as_scaled(scale);
    let mut width = 0.0f32;
    let mut prev: Option<ab_glyph::GlyphId> = None;
    for c in text.chars() {
        let glyph_id = scaled.glyph_id(c);
        if let Some(p) = prev {
            width += scaled.kern(p, glyph_id);
        }
        width += scaled.h_advance(glyph_id);
        prev = Some(glyph_id);
    }
    width
}

/// Loads the fallback chain (see `FALLBACK_FONT_BYTES`) at the given variable
/// weight, matching whatever the primary font was set to. Built fresh per
/// call — cheap, since this only parses font headers, not glyph outlines.
fn fallback_fonts(weight: f32) -> Vec<FontRef<'static>> {
    use ab_glyph::VariableFont;
    FALLBACK_FONT_BYTES
        .iter()
        .filter_map(|bytes| FontRef::try_from_slice(bytes).ok())
        .map(|mut font| {
            let _ = font.set_variation(b"wght", weight);
            font
        })
        .collect()
}

/// Whether `font` has a real glyph for `c`. `ab_glyph` returns glyph id 0
/// (`.notdef`) for anything outside the font's coverage, which is otherwise
/// indistinguishable from a legitimately empty glyph.
fn font_covers(font: &FontRef<'_>, c: char) -> bool {
    c.is_whitespace()
        || font
            .glyph_id(c)
            .0
            != 0
}

/// Draws `text` at `(x, y)`, substituting the first fallback font that has a
/// given character instead of leaving it blank when `primary` doesn't cover
/// it — e.g. a symbol like ♥ that only some of the bundled fonts include.
/// Splits `text` into runs by resolved font and draws each run separately;
/// kerning across a font switch is not applied, a minor cosmetic gap next to
/// an already-uncommon fallback character. This does not add support for
/// color/pictographic emoji: `ab_glyph` only rasterizes monochrome vector
/// outlines, so a true emoji codepoint has no glyph in any of these fonts
/// either and still renders as nothing.
fn draw_text_with_fallback<'f>(
    canvas: &mut RgbaImage,
    color: Rgba<u8>,
    x: i32,
    y: i32,
    scale: PxScale,
    primary: &'f FontRef<'f>,
    fallbacks: &'f [FontRef<'f>],
    text: &str,
) {
    let font_for = |c: char| -> &'f FontRef<'f> {
        if font_covers(primary, c) {
            return primary;
        }
        fallbacks
            .iter()
            .find(|f| font_covers(f, c))
            .unwrap_or(primary)
    };

    let mut cursor_x = x as f32;
    let mut run = String::new();
    let mut run_font: Option<&'f FontRef<'f>> = None;

    for c in text.chars() {
        let f = font_for(c);
        let same = run_font.is_some_and(|rf| std::ptr::eq(rf, f));
        if !same && !run.is_empty() {
            let font = run_font.unwrap();
            draw_text_mut(canvas, color, cursor_x as i32, y, scale, font, &run);
            cursor_x += measure_text_width(font, scale, &run);
            run.clear();
        }
        run_font = Some(f);
        run.push(c);
    }
    if !run.is_empty() {
        let font = run_font.unwrap();
        draw_text_mut(canvas, color, cursor_x as i32, y, scale, font, &run);
    }
}

/// A collection's Primary image from before it had an image config.
#[derive(Debug, Clone, Copy)]
pub enum ExistingCover<'a> {
    /// An uploaded or provider cover the configurator can use as its source.
    Source(&'a db::MediaImage),
    /// A GIF, served as-is to keep its animation, so it gets no config.
    Gif,
}

/// Pixel size of an encoded image, read from its header.
fn image_dimensions(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    Ok(image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()?)
}

/// File stem `library_image` saves the generated fallback cover under.
const GENERATED_PRIMARY: &str = "primary.generated";

/// Whether `library_image` generated this Primary. Its file name says so; a
/// row from before that mark is recognised by the fixed `OUT_W`x`OUT_H` size.
fn is_generated_primary(image: &db::MediaImage) -> bool {
    image
        .path
        .contains(".generated.")
        || (image.width == Some(OUT_W as i64) && image.height == Some(OUT_H as i64))
}

/// Classify the Primary of a collection that has no image config yet. A
/// cover `library_image` generated is not one: it is rebuilt from the
/// config, and keeping it would draw the old title under the new overlay. A
/// collection that already has a Backdrop uses that as its source instead.
pub fn existing_cover(media: &db::Media) -> Option<ExistingCover<'_>> {
    if !matches!(
        media.kind,
        db::MediaKind::Collection | db::MediaKind::Folder
    ) || media
        .collection_image_config
        .is_some()
    {
        return None;
    }
    let primary = media
        .images
        .get(ImageKind::Primary)?;
    if primary
        .path
        .to_ascii_lowercase()
        .ends_with(".gif")
    {
        return Some(ExistingCover::Gif);
    }
    if is_generated_primary(primary)
        || media
            .images
            .get(ImageKind::Backdrop)
            .is_some()
    {
        return None;
    }
    Some(ExistingCover::Source(primary))
}

fn ext_for_content_type(ct: &str) -> &'static str {
    match ct {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpg",
    }
}

fn encode_jpeg(img: RgbImage) -> anyhow::Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Jpeg)?;
    Ok(buf.into_inner())
}

/// Generated collection art is fully opaque photographic content. JPEG avoids
/// the disproportionately expensive lossless PNG compression of a poster grid.
fn encode_jpeg_rgba(img: RgbaImage) -> anyhow::Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let rgb = DynamicImage::ImageRgba8(img).into_rgb8();
    use image::codecs::jpeg::JpegEncoder;
    JpegEncoder::new_with_quality(&mut buf, 90)
        .encode_image(&DynamicImage::ImageRgb8(rgb))?;
    Ok(buf.into_inner())
}

// ---------------------------------------------------------------------------
// Image processing helpers (sync — run in spawn_blocking)
// ---------------------------------------------------------------------------

fn process_image_sync(
    bytes: &[u8],
    opts: &ImageProcessOptions,
) -> anyhow::Result<(Vec<u8>, &'static str)> {
    let img = image::load_from_memory(bytes)?;
    let has_alpha = img
        .color()
        .has_alpha();
    let img = apply_sizing(img, opts);
    let img = if let Some(sigma) = opts.blur {
        img.blur(sigma as f32)
    } else {
        img
    };

    // Auto-preserve transparency: use PNG when the source has alpha and the caller
    // didn't explicitly request a lossy format.
    let use_png = matches!(
        opts.format
            .as_deref(),
        Some("png")
    ) || (has_alpha
        && !matches!(
            opts.format
                .as_deref(),
            Some("jpeg" | "jpg")
        ));

    let quality = opts
        .quality
        .unwrap_or(90);
    let mut buf = Cursor::new(Vec::<u8>::new());
    if use_png {
        img.write_to(&mut buf, ImageFormat::Png)?;
        Ok((buf.into_inner(), "image/png"))
    } else {
        use image::codecs::jpeg::JpegEncoder;
        img.write_with_encoder(JpegEncoder::new_with_quality(&mut buf, quality))?;
        Ok((buf.into_inner(), "image/jpeg"))
    }
}

/// Resize `img` according to sizing params (fill → exact → max priority order).
fn apply_sizing(img: DynamicImage, opts: &ImageProcessOptions) -> DynamicImage {
    let orig_w = img.width();
    let orig_h = img.height();

    // Priority 1: fill — cover the requested box, including upscaling local
    // generated art when the client asks for a larger rendition. With both
    // dimensions supplied this deliberately crops the excess so the response
    // has the exact dimensions requested by Jellyfin clients.
    if opts
        .fill_width
        .is_some()
        || opts
            .fill_height
            .is_some()
    {
        return match (opts.fill_width, opts.fill_height) {
            (Some(width), Some(height)) => {
                img.resize_to_fill(width, height, image::imageops::FilterType::Lanczos3)
            }
            (Some(width), None) => {
                img.resize(width, u32::MAX, image::imageops::FilterType::Lanczos3)
            }
            (None, Some(height)) => {
                img.resize(u32::MAX, height, image::imageops::FilterType::Lanczos3)
            }
            (None, None) => unreachable!("fill sizing requires a dimension"),
        };
    }

    // Priority 2: exact width / height (missing dimension maintains AR).
    if opts
        .width
        .is_some()
        || opts
            .height
            .is_some()
    {
        let nw = opts
            .width
            .unwrap_or(u32::MAX);
        let nh = opts
            .height
            .unwrap_or(u32::MAX);
        return img.resize(nw, nh, image::imageops::FilterType::Lanczos3);
    }

    // Priority 3: max — cap size, scale down only.
    let cap_w = opts
        .max_width
        .unwrap_or(u32::MAX);
    let cap_h = opts
        .max_height
        .unwrap_or(u32::MAX);
    if orig_w > cap_w || orig_h > cap_h {
        return img.resize(cap_w, cap_h, image::imageops::FilterType::Lanczos3);
    }

    img
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_watchlist_collection_is_not_drawn_from_anyones_items() {
        use remux_sdks::remux::{CollectionFilter, FilterGroup, FilterRule};
        let filter = |rule| CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![rule],
                ..Default::default()
            }],
            ..Default::default()
        };
        let collection = db::Media {
            collection_smart_filter: Some(filter(FilterRule::Watchlist {
                value: true,
            })),
            ..Default::default()
        };
        assert!(super::is_per_user(&collection, None));
        // A preview of an edited filter is judged by that filter instead.
        let edited = filter(FilterRule::HasTrailer { value: true });
        assert!(!super::is_per_user(&collection, Some(&edited)));
    }

    use super::*;

    #[test]
    fn upload_dimensions_reads_header_only() {
        let mut png = Vec::new();
        RgbImage::new(7, 3)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert_eq!(upload_dimensions(&png), Some((7, 3)));
        // A truncated file has a readable header but cannot be fully decoded.
        let mut big = Vec::new();
        RgbImage::from_fn(64, 64, |x, y| {
            Rgb([(x * 4) as u8, (y * 4) as u8, (x ^ y) as u8])
        })
        .write_to(&mut Cursor::new(&mut big), ImageFormat::Png)
        .unwrap();
        let cut = &big[..big.len() / 2];
        assert!(image::load_from_memory(cut).is_err());
        assert_eq!(upload_dimensions(cut), Some((64, 64)));

        let mut jpeg = Vec::new();
        RgbImage::new(11, 5)
            .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        assert_eq!(upload_dimensions(&jpeg), Some((11, 5)));

        assert_eq!(upload_dimensions(b""), None);
        assert_eq!(upload_dimensions(b"not an image at all"), None);
        assert_eq!(upload_dimensions(&png[..4]), None);
    }

    #[test]
    fn grid_is_four_by_four_with_gutters() {
        assert_eq!(
            grid_dimensions(),
            (
                3 * GRID_POSTER_W + 2 * GRID_GUTTER,
                3 * GRID_POSTER_H + 2 * GRID_GUTTER,
            )
        );
    }

    #[test]
    fn fill_dimensions_upscale_and_crop_to_the_requested_size() {
        let source = DynamicImage::new_rgba8(960, 540);
        let opts = ImageProcessOptions {
            fill_width: Some(1170),
            fill_height: Some(657),
            ..Default::default()
        };

        let result = apply_sizing(source, &opts);

        assert_eq!((result.width(), result.height()), (1170, 657));
    }

    #[test]
    fn missing_streaming_logo_does_not_render_placeholder_text() {
        let mut canvas = RgbaImage::from_pixel(OUT_W, OUT_H, Rgba([18, 18, 22, 255]));
        let expected = canvas.clone();

        apply_overlay_sync(
            &mut canvas,
            &CollectionOverlay::StreamingLogo {
                provider_id: 0,
                provider_name: None,
                logo_path: None,
            },
            "Collection",
            None,
            OverlayArea::standard(false),
        )
        .unwrap();

        assert_eq!(canvas, expected);
    }

    #[tokio::test]
    async fn synthetic_thumb_composites_backdrop_and_logo_at_thumb_size() {
        let dir = tempfile::tempdir().unwrap();
        let backdrop_path = dir
            .path()
            .join("backdrop.jpg");
        RgbImage::from_pixel(1280, 720, Rgb([40, 60, 80]))
            .save(&backdrop_path)
            .unwrap();
        let logo_path = dir
            .path()
            .join("logo.png");
        RgbaImage::from_pixel(500, 200, Rgba([255, 255, 255, 255]))
            .save(&logo_path)
            .unwrap();

        let bytes = ImageService::synthetic_thumb(
            backdrop_path
                .to_str()
                .unwrap(),
            Some(
                logo_path
                    .to_str()
                    .unwrap(),
            ),
            "Some Title",
        )
        .await
        .unwrap();

        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (OUT_W, OUT_H));
        assert_eq!(detect_content_type(&bytes), "image/jpeg");
    }

    #[tokio::test]
    async fn synthetic_thumb_falls_back_to_title_text_without_a_logo() {
        let dir = tempfile::tempdir().unwrap();
        let backdrop_path = dir
            .path()
            .join("backdrop.jpg");
        RgbImage::from_pixel(1280, 720, Rgb([40, 60, 80]))
            .save(&backdrop_path)
            .unwrap();

        let bytes = ImageService::synthetic_thumb(
            backdrop_path
                .to_str()
                .unwrap(),
            None,
            "Some Title",
        )
        .await
        .unwrap();

        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (OUT_W, OUT_H));
    }

    #[tokio::test]
    async fn cached_synthetic_thumb_persists_under_the_image_cache_dir() {
        let source_dir = tempfile::tempdir().unwrap();
        let backdrop_path = source_dir
            .path()
            .join("backdrop.jpg");
        RgbImage::from_pixel(1280, 720, Rgb([40, 60, 80]))
            .save(&backdrop_path)
            .unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let backdrop_id = Uuid::new_v4();

        let (first, cache_key) = ImageService::cached_synthetic_thumb(
            data_dir.path(),
            backdrop_id,
            None,
            backdrop_path
                .to_str()
                .unwrap(),
            None,
            "Some Title",
        )
        .await
        .unwrap();
        let cache_path =
            ImageService::cache_dir(data_dir.path()).join(format!("{cache_key}.jpg"));
        assert!(cache_path.exists(), "composite should be written to disk");

        // Deleting the source backdrop proves a second call for the same
        // backdrop/logo ids is served from the cache file, not regenerated.
        std::fs::remove_file(&backdrop_path).unwrap();
        let (second, _) = ImageService::cached_synthetic_thumb(
            data_dir.path(),
            backdrop_id,
            None,
            backdrop_path
                .to_str()
                .unwrap(),
            None,
            "Some Title",
        )
        .await
        .unwrap();
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn cached_synthetic_thumb_regenerates_when_the_backdrop_changes() {
        let source_dir = tempfile::tempdir().unwrap();
        let backdrop_path = source_dir
            .path()
            .join("backdrop.jpg");
        RgbImage::from_pixel(1280, 720, Rgb([40, 60, 80]))
            .save(&backdrop_path)
            .unwrap();

        let data_dir = tempfile::tempdir().unwrap();

        let (_, first_key) = ImageService::cached_synthetic_thumb(
            data_dir.path(),
            Uuid::new_v4(),
            None,
            backdrop_path
                .to_str()
                .unwrap(),
            None,
            "Some Title",
        )
        .await
        .unwrap();

        // A refresh that replaces the Backdrop gets a new `media_images` row
        // id (see `sync_from_media`) — the cache key must follow it so the
        // stale composite is never served for the new artwork.
        let (_, second_key) = ImageService::cached_synthetic_thumb(
            data_dir.path(),
            Uuid::new_v4(),
            None,
            backdrop_path
                .to_str()
                .unwrap(),
            None,
            "Some Title",
        )
        .await
        .unwrap();

        assert_ne!(first_key, second_key);
    }

    fn duotone_backdrop(aspect: duotone_cover::Aspect) -> RgbaImage {
        duotone_cover::render(&[], [40, 110, 220], "Mesh", aspect)
    }

    #[test]
    fn duotone_draws_the_title_in_its_upper_left_box_at_both_aspects() {
        for aspect in [
            duotone_cover::Aspect::Landscape,
            duotone_cover::Aspect::Portrait,
        ] {
            let background = duotone_backdrop(aspect);
            let mut canvas = background.clone();
            apply_overlay_sync(
                &mut canvas,
                &CollectionOverlay::Text {
                    text: Some("Drama".into()),
                    font_size: None,
                    font_family: None,
                    font_weight: None,
                },
                "Collection",
                None,
                OverlayArea::duotone(aspect, None),
            )
            .unwrap();
            assert_eq!(canvas.dimensions(), aspect.size());
            let title = aspect.title_box();
            let changed = |x0: u32, y0: u32, x1: u32, y1: u32| {
                (y0..y1)
                    .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                    .filter(|&(x, y)| {
                        canvas.get_pixel(x, y) != background.get_pixel(x, y)
                    })
                    .count()
            };
            let (left, top) = (title.left as u32, title.top as u32);
            assert!(changed(left, top, left + 200, top + 110) > 500);
            // Nothing is drawn in the lower half.
            let (w, h) = aspect.size();
            assert_eq!(changed(0, h / 2, w, h), 0);
        }
    }

    #[test]
    fn duotone_blooms_the_brand_color_behind_a_streaming_logo() {
        let aspect = duotone_cover::Aspect::Landscape;
        let logo = provider_wordmark(Some("Netflix")).unwrap();
        let overlay = CollectionOverlay::StreamingLogo {
            provider_id: 8,
            provider_name: Some("Netflix".into()),
            logo_path: None,
        };
        let draw = |glow| {
            let mut canvas = duotone_backdrop(aspect);
            apply_overlay_sync(
                &mut canvas,
                &overlay,
                "Netflix",
                Some(logo.clone()),
                OverlayArea::duotone(aspect, glow),
            )
            .unwrap();
            canvas
        };
        let plain = draw(None);
        let glowing = draw(Some([229, 9, 20]));
        assert_ne!(plain, glowing);
        // Just right of the logo the glow is red.
        let title = aspect.title_box();
        let probe = |img: &RgbaImage| {
            *img.get_pixel(
                (title.left + title.logo_max_w as i32 + 8) as u32,
                (title.top + title.logo_max_h as i32 / 2) as u32,
            )
        };
        let (before, after) = (probe(&plain), probe(&glowing));
        assert!(after[0] > before[0] + 20, "{before:?} -> {after:?}");
    }

    /// A group container's member gets a portrait cover; the container gets a
    /// landscape one sliced from the posters inside its members.
    #[tokio::test]
    async fn duotone_cover_shape_and_posters_follow_the_collection_tree() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let duotone = Some(CollectionImageConfig {
            layout: CollectionPosterLayout::Duotone,
            overlay: CollectionOverlay::Text {
                text: None,
                font_size: None,
                font_family: None,
                font_weight: None,
            },
            background_color: None,
        });
        let mut container = db::Media {
            title: "Genres".into(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            collection_image_config: duotone.clone(),
            ..Default::default()
        };
        container
            .save(&db)
            .await
            .unwrap();
        let mut poster_paths = Vec::new();
        let mut members = Vec::new();
        for (i, genre) in ["Action", "Comedy"]
            .into_iter()
            .enumerate()
        {
            let mut member = db::Media {
                title: genre.into(),
                kind: db::MediaKind::Collection,
                parent_id: Some(container.id),
                collection_kind: Some(db::CollectionKind::Manual),
                collection_media_kind: Some(db::CollectionMediaKind::Movie),
                collection_image_config: duotone.clone(),
                ..Default::default()
            };
            member
                .save(&db)
                .await
                .unwrap();
            let mut movies = Vec::new();
            for j in 0..2u8 {
                let path = dir
                    .path()
                    .join(format!("{genre}-{j}.png"));
                RgbaImage::from_pixel(200, 300, Rgba([60 * i as u8, 40 * j, 200, 255]))
                    .save(&path)
                    .unwrap();
                let external_ids = db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(format!("tt9{i}{j}")).ok(),
                    ..Default::default()
                };
                let mut movie = db::Media {
                    id: Uuid::from(&db::MediaIdRaw {
                        kind: db::MediaKind::Movie,
                        external_ids: external_ids.clone(),
                        season: None,
                        episode: None,
                    }),
                    title: format!("{genre} {j}"),
                    kind: db::MediaKind::Movie,
                    external_ids,
                    digital_released_at: Some(chrono::Utc::now().naive_utc()),
                    ..Default::default()
                };
                movie
                    .images
                    .primary
                    .push(db::MediaImage {
                        id: Uuid::new_v4(),
                        media_id: movie.id,
                        image_type: "primary".into(),
                        image_index: 0,
                        path: path
                            .to_string_lossy()
                            .into_owned(),
                        width: Some(200),
                        height: Some(300),
                        ..Default::default()
                    });
                poster_paths.push(
                    path.to_string_lossy()
                        .into_owned(),
                );
                movies.push(movie);
            }
            db::Media::upsert(&db, &movies)
                .await
                .unwrap();
            let ids: Vec<Uuid> = movies
                .iter()
                .map(|m| m.id)
                .collect();
            db::MediaRelation::add_collection_items(&db, &member.id, &ids)
                .await
                .unwrap();
            members.push(member);
        }

        assert!(is_group_member(&members[0], &db).await);
        assert!(!is_group_member(&container, &db).await);
        let sampled = container_poster_urls(&container, &db, 5).await;
        assert_eq!(sampled.len(), 2, "one poster per member: {sampled:?}");
        assert!(
            sampled
                .iter()
                .all(|path| poster_paths.contains(path))
        );

        let size = |bytes: &[u8]| {
            let image = image::load_from_memory(bytes).unwrap();
            (image.width(), image.height())
        };
        let member_cover =
            ImageService::library_image(dir.path(), members[0].id, "Action", &db)
                .await
                .unwrap();
        assert_eq!(size(&member_cover), (600, 900));
        let stored = db::MediaImage::get_for_media(&db, &members[0].id)
            .await
            .unwrap();
        let primary = stored
            .get(ImageKind::Primary)
            .unwrap();
        assert_eq!((primary.width, primary.height), (Some(600), Some(900)));
        let container_cover =
            ImageService::library_image(dir.path(), container.id, "Genres", &db)
                .await
                .unwrap();
        assert_eq!(size(&container_cover), (960, 540));
    }

    /// A generated cover is redrawn once the collection changes after it was
    /// written (a member added or removed moves `updated_at`), and only then.
    #[tokio::test]
    async fn generated_cover_is_redrawn_after_the_collection_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut collection = db::Media {
            title: "Picks".into(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            collection_image_config: Some(CollectionImageConfig {
                layout: CollectionPosterLayout::Duotone,
                overlay: CollectionOverlay::Text {
                    text: None,
                    font_size: None,
                    font_family: None,
                    font_weight: None,
                },
                background_color: None,
            }),
            ..Default::default()
        };
        collection
            .save(&db)
            .await
            .unwrap();
        ImageService::library_image(dir.path(), collection.id, "Picks", &db)
            .await
            .unwrap();
        let load = || async {
            db::Media::get_by_id(&db, &collection.id)
                .await
                .unwrap()
                .unwrap()
        };

        assert!(
            !ImageService::drop_stale_generated_cover(dir.path(), &load().await, &db)
                .await
                .unwrap(),
            "a cover newer than the collection stays"
        );

        let later = chrono::Utc::now().naive_utc() + chrono::Duration::seconds(5);
        sqlx::query("UPDATE media SET updated_at = ? WHERE id = ?")
            .bind(later)
            .bind(collection.id)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            ImageService::drop_stale_generated_cover(dir.path(), &load().await, &db)
                .await
                .unwrap(),
            "a collection changed after its cover drops it"
        );
        assert!(
            db::MediaImage::get_for_media(&db, &collection.id)
                .await
                .unwrap()
                .get(ImageKind::Primary)
                .is_none()
        );
        ImageService::library_image(dir.path(), collection.id, "Picks", &db)
            .await
            .unwrap();
        assert!(
            !ImageService::drop_stale_generated_cover(dir.path(), &load().await, &db)
                .await
                .unwrap(),
            "the redrawn cover is current again"
        );
    }

    /// A movie collection sorted descending by `sort`, and the movies "A", "B"
    /// and "C", rated 1, 2 and 3, out in this many `days`, each with its title
    /// as poster path. A manual collection holds them as "B", "C", "A".
    async fn collection_of_movies(
        kind: db::CollectionKind,
        sort: Option<Vec<ItemSortBy>>,
        days: [i64; 3],
    ) -> (sqlx::SqlitePool, db::Media) {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let now = chrono::Utc::now().naive_utc();
        let movies: Vec<db::Media> = ["A", "B", "C"]
            .into_iter()
            .zip(days)
            .enumerate()
            .map(|(i, (title, days))| {
                let external_ids = db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(format!("tt800{i}")).ok(),
                    ..Default::default()
                };
                let mut movie = db::Media {
                    id: Uuid::from(&db::MediaIdRaw {
                        kind: db::MediaKind::Movie,
                        external_ids: external_ids.clone(),
                        season: None,
                        episode: None,
                    }),
                    title: title.into(),
                    kind: db::MediaKind::Movie,
                    external_ids,
                    rating_audience: Some((i + 1) as f64),
                    digital_released_at: Some(now + chrono::Duration::days(days)),
                    ..Default::default()
                };
                movie
                    .images
                    .primary
                    .push(db::MediaImage {
                        id: Uuid::new_v4(),
                        media_id: movie.id,
                        image_type: "primary".into(),
                        image_index: 0,
                        path: title.into(),
                        width: Some(200),
                        height: Some(300),
                        ..Default::default()
                    });
                movie
            })
            .collect();
        db::Media::upsert(&db, &movies)
            .await
            .unwrap();
        let mut collection = db::Media {
            title: "Top".into(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(kind.clone()),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            collection_default_sort: sort,
            collection_default_sort_order: Some(vec![SortOrder::Descending]),
            ..Default::default()
        };
        collection
            .save(&db)
            .await
            .unwrap();
        if kind == db::CollectionKind::Manual {
            db::MediaRelation::add_collection_items(
                &db,
                &collection.id,
                &[movies[1].id, movies[2].id, movies[0].id],
            )
            .await
            .unwrap();
        }
        (db, collection)
    }

    #[tokio::test]
    async fn cover_posters_follow_the_collections_default_sort() {
        use db::CollectionKind::{Manual, Smart};
        for (kind, sort, expected) in [
            (
                Smart,
                Some(vec![ItemSortBy::CommunityRating]),
                ["C", "B", "A"],
            ),
            (
                Manual,
                Some(vec![ItemSortBy::CommunityRating]),
                ["C", "B", "A"],
            ),
            (Smart, Some(vec![]), ["A", "B", "C"]),
            (Smart, None, ["A", "B", "C"]),
            (Manual, None, ["B", "C", "A"]),
            // Differs per user, so a shared cover cannot follow it.
            (Smart, Some(vec![ItemSortBy::DatePlayed]), ["A", "B", "C"]),
        ] {
            let case = format!("{kind:?} {sort:?}");
            let (db, collection) = collection_of_movies(kind, sort, [-30; 3]).await;
            let posters =
                collect_poster_urls(collection.id, &collection, &db, 3, None).await;
            assert_eq!(posters, expected, "{case}");
            let single = find_backdrop_url_from_collection(&collection, &db)
                .await
                .unwrap();
            assert_eq!(single, expected[0], "{case}");
        }
    }

    /// Newest first would otherwise fill the cover with titles the collection
    /// itself hides until they are out.
    #[tokio::test]
    async fn cover_leaves_out_unreleased_titles_when_browsing_hides_them() {
        let newest_first = Some(vec![ItemSortBy::DigitalReleaseDate]);
        let (db, collection) = collection_of_movies(
            db::CollectionKind::Smart,
            newest_first,
            [-20, -10, 30],
        )
        .await;
        let mut container = db::Media {
            title: "Group".into(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            ..Default::default()
        };
        container
            .save(&db)
            .await
            .unwrap();
        // `save` keeps the parent of a stored row.
        sqlx::query("UPDATE media SET parent_id = ? WHERE id = ?")
            .bind(container.id)
            .bind(collection.id)
            .execute(&db)
            .await
            .unwrap();

        let posters =
            collect_poster_urls(collection.id, &collection, &db, 3, None).await;
        assert_eq!(posters, ["B", "A"]);
        let single = find_backdrop_url_from_collection(&collection, &db)
            .await
            .unwrap();
        assert_eq!(single, "B");
        assert_eq!(container_poster_urls(&container, &db, 3).await, ["B"]);

        let mut config = db::Settings::get_config_or_default(&db).await;
        config.filter_by_digital_release_date = false;
        db::Settings::set_config(&db, &config)
            .await
            .unwrap();
        let posters =
            collect_poster_urls(collection.id, &collection, &db, 3, None).await;
        assert_eq!(posters, ["C", "B", "A"], "browsing shows them too");
    }

    #[tokio::test]
    async fn upcoming_collection_cover_shows_the_soonest_titles() {
        use remux_sdks::remux::{FilterGroup, FilterRule};
        let upcoming = CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![FilterRule::Upcoming { value: true }],
                ..Default::default()
            }],
            ..Default::default()
        };
        for (kind, expected) in [
            (db::CollectionKind::Smart, vec!["B", "A"]),
            // A manual collection does not use its filter.
            (db::CollectionKind::Manual, vec!["C"]),
        ] {
            let (db, mut collection) =
                collection_of_movies(kind, None, [60, 30, -30]).await;
            collection.collection_smart_filter = Some(upcoming.clone());
            let posters =
                collect_poster_urls(collection.id, &collection, &db, 3, None).await;
            assert_eq!(posters, expected, "{:?}", collection.collection_kind);
        }
    }

    /// The staleness check reads Remux's own timestamps, never the cover
    /// file's: on a data folder whose clock runs behind (a network share), a
    /// cover drawn after the collection's last change is kept.
    #[tokio::test]
    async fn fresh_cover_stays_when_the_data_folder_clock_runs_behind() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut collection = db::Media {
            title: "Picks".into(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            ..Default::default()
        };
        collection
            .save(&db)
            .await
            .unwrap();
        ImageService::library_image(dir.path(), collection.id, "Picks", &db)
            .await
            .unwrap();
        let media = db::Media::get_by_id(&db, &collection.id)
            .await
            .unwrap()
            .unwrap();
        let cover = media
            .images
            .get(ImageKind::Primary)
            .unwrap()
            .path
            .clone();
        std::fs::File::options()
            .write(true)
            .open(&cover)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
            )
            .unwrap();

        assert!(
            !ImageService::drop_stale_generated_cover(dir.path(), &media, &db)
                .await
                .unwrap(),
            "a cover drawn after the last change stays, whatever its file's mtime"
        );
        assert!(std::path::Path::new(&cover).exists());
    }

    fn collection_with_primary(path: &str, width: i64, height: i64) -> db::Media {
        let mut media = db::Media {
            kind: db::MediaKind::Collection,
            ..Default::default()
        };
        media
            .images
            .primary
            .push(db::MediaImage {
                id: Uuid::new_v4(),
                media_id: media.id,
                image_type: "primary".into(),
                image_index: 0,
                path: path.into(),
                width: Some(width),
                height: Some(height),
                ..Default::default()
            });
        media
    }

    /// The generated fallback is told by its file name, whatever its size.
    #[test]
    fn existing_cover_spots_a_generated_cover_by_its_name() {
        let media = collection_with_primary("/data/c/primary.generated.jpg", 640, 360);
        assert!(existing_cover(&media).is_none());
    }

    /// Rows saved before the mark fall back to the generated cover's size.
    #[test]
    fn existing_cover_takes_an_older_unmarked_cover_at_the_generated_size_as_generated()
    {
        let media =
            collection_with_primary("/data/c/primary.jpg", OUT_W as i64, OUT_H as i64);
        assert!(existing_cover(&media).is_none());
    }

    #[test]
    fn existing_cover_offers_an_upload_as_the_source() {
        let media = collection_with_primary("/data/c/primary.png", 640, 360);
        assert!(matches!(
            existing_cover(&media),
            Some(ExistingCover::Source(image)) if image.path == "/data/c/primary.png"
        ));
    }
}
