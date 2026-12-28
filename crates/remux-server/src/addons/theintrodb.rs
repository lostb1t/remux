use anyhow::{Result, anyhow};
use async_trait::async_trait;
use remux_sdks::remux::MediaSegments;
use std::sync::Arc;
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    MediaKind, ResourceType, SegmentAddon,
};
use crate::{AppContext, db};

pub struct TheIntroDbPreset;

impl AddonPreset for TheIntroDbPreset {
    fn id(&self) -> &'static str {
        "theintrodb"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "theintrodb".to_string(),
            display_name: "TheIntroDB".to_string(),
            description:
                "Fetches intro/credits timestamps from the community TheIntroDB database."
                    .to_string(),
            icon: None,
            supported_resources: vec![AddonMetadata::simple_resource(
                ResourceType::Segment,
            )],
            supported_types: vec![MediaKind::Movie, MediaKind::Episode],
            supported_resources_user: vec![],
            supported_types_user: vec![],
            options: vec![],
        }
    }

    fn from_cfg(
        &self,
        _addon_id: Uuid,
        _cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let addon = Arc::new(TheIntroDbAddon);
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            segment: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(TheIntroDbPreset))
}

pub struct TheIntroDbAddon;

#[async_trait]
impl AddonKind for TheIntroDbAddon {
    fn id(&self) -> &'static str {
        "theintrodb"
    }
}

/// The IMDb id to ask by, with the numbers of an episode.
fn lookup(media: &db::Media) -> Option<(&str, Option<(i64, i64)>)> {
    let (title, episode) = match media.kind {
        db::MediaKind::Movie => (media, None),
        db::MediaKind::Episode => (
            media
                .grandparent
                .as_deref()?,
            Some((media.parent_idx?, media.idx?)),
        ),
        _ => return None,
    };
    let imdb_id = title
        .external_ids
        .imdb
        .as_deref()?;
    Some((imdb_id, episode))
}

#[async_trait]
impl SegmentAddon for TheIntroDbAddon {
    fn supports(&self, media: &db::Media) -> bool {
        lookup(media).is_some()
    }

    /// Without a release its length isn't known, so a movie has none.
    async fn segment_fetch(
        &self,
        media: &db::Media,
        _ctx: &AppContext,
    ) -> Result<MediaSegments> {
        fetch(media, None).await
    }

    /// The segments timed on the release's own cut.
    async fn segment_fetch_for_release(
        &self,
        media: &db::Media,
        release: Uuid,
        ctx: &AppContext,
    ) -> Result<MediaSegments> {
        let stream = db::Media::get_by_id(&ctx.db, &release).await?;
        fetch(media, probed_duration_ms(media.id, stream)).await
    }
}

async fn fetch(media: &db::Media, duration_ms: Option<i64>) -> Result<MediaSegments> {
    let (imdb_id, episode) = lookup(media).ok_or_else(|| anyhow!("no imdb id"))?;
    remux_sdks::theintrodb::fetch_segments(imdb_id, episode, duration_ms).await
}

/// `stream`'s probed length, where it is a release of `item`. A filename guess
/// carries the title's runtime, not the file's.
pub(super) fn probed_duration_ms(item: Uuid, stream: Option<db::Media>) -> Option<i64> {
    stream
        .filter(|s| s.kind == db::MediaKind::Stream && s.parent_id == Some(item))
        .and_then(|s| s.probe_data)
        .filter(|probe| !probe.is_filename_guess())
        .and_then(|probe| probe.run_time_ticks)
        .filter(|ticks| *ticks > 0)
        .map(|ticks| ticks / 10_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::{MediaSourceInfo, MediaSourceRemuxInfo, ProbeOrigin};

    #[test]
    fn only_a_probed_release_of_the_item_has_a_length() {
        let film = Uuid::new_v4();
        let release = |parent, origin| {
            Some(db::Media {
                kind: db::MediaKind::Stream,
                parent_id: Some(parent),
                probe_data: Some(MediaSourceInfo {
                    run_time_ticks: Some(136_800_000_000),
                    remux: Some(MediaSourceRemuxInfo {
                        source: Some(origin),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        assert_eq!(
            probed_duration_ms(film, release(film, ProbeOrigin::Ffprobe)),
            Some(13_680_000)
        );
        assert_eq!(
            probed_duration_ms(film, release(film, ProbeOrigin::FilenameGuess)),
            None
        );
        assert_eq!(
            probed_duration_ms(film, release(Uuid::new_v4(), ProbeOrigin::Ffprobe)),
            None
        );
        assert_eq!(probed_duration_ms(film, None), None);
    }
}
