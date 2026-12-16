use anyhow::Result;
use async_trait::async_trait;
use remux_sdks::remux::MediaSegments;
use std::sync::Arc;
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    MediaKind, ResourceType, SegmentAddon,
};
use crate::{AppContext, db};

pub struct ProbePreset;

impl AddonPreset for ProbePreset {
    fn id(&self) -> &'static str {
        "probe"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "probe".to_string(),
            display_name: "Probe Segments".to_string(),
            description:
                "Extracts segment markers (intro, outro, chapters) from the media file's probe data. Includes probe data from remuxdb if enabled."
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
        let addon = Arc::new(ProbeAddon {});
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            segment: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(ProbePreset))
}

pub struct ProbeAddon {}

#[async_trait]
impl AddonKind for ProbeAddon {
    fn id(&self) -> &'static str {
        "probe"
    }
}

#[async_trait]
impl SegmentAddon for ProbeAddon {
    fn supports(&self, media: &db::Media) -> bool {
        matches!(media.kind, db::MediaKind::Episode | db::MediaKind::Movie)
    }

    async fn segment_fetch(
        &self,
        media: &db::Media,
        ctx: &AppContext,
    ) -> Result<MediaSegments> {
        let sources = db::Media::get_by_filter(
            &ctx.db,
            &db::MediaFilter {
                parent_id: Some(media.id),
                kind: Some(vec![db::MediaKind::Stream]),
                ..Default::default()
            },
        )
        .await
        .map(|r| r.records)
        .unwrap_or_default();

        let mut merged = MediaSegments::default();
        for source in sources {
            if let Some(probe) = source.probe_data {
                if let Some(segs) = probe.segments {
                    merged.merge_from(segs);
                }
            }
        }
        Ok(merged)
    }

    /// Only the given release's own chapters: another release can be another
    /// cut (a theatrical cut's credits fall mid-film in a longer cut), so
    /// nothing is borrowed from it. A release not yet probed, or one whose
    /// chapters name no segment, marks nothing.
    async fn segment_fetch_for_release(
        &self,
        media: &db::Media,
        release: Uuid,
        ctx: &AppContext,
    ) -> Result<MediaSegments> {
        let stream = db::Media::get_by_id(&ctx.db, &release).await?;
        Ok(release_segments(media.id, stream))
    }
}

/// `stream`'s probed segments, where it is a release of `item`.
fn release_segments(item: Uuid, stream: Option<db::Media>) -> MediaSegments {
    stream
        .filter(|s| s.kind == db::MediaKind::Stream && s.parent_id == Some(item))
        .and_then(|s| s.probe_data)
        .and_then(|probe| probe.segments)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::{MediaSourceInfo, Segment};

    fn release(parent: Uuid, outro_minutes: Option<i64>) -> db::Media {
        let segments = outro_minutes.map(|m| MediaSegments {
            outro: Some(Segment {
                start_ticks: m * 600_000_000,
                end_ticks: (m + 6) * 600_000_000,
            }),
            ..Default::default()
        });
        db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Stream,
            parent_id: Some(parent),
            probe_data: Some(MediaSourceInfo {
                segments,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A long cut's credits come from its own chapters, not from a shorter
    /// cut's release of the same film.
    #[test]
    fn a_release_keeps_its_own_segments() {
        let film = Uuid::new_v4();
        let long_cut = release(film, Some(177));
        assert_eq!(
            release_segments(film, Some(long_cut))
                .outro
                .map(|s| s.start_ticks),
            Some(177 * 600_000_000)
        );
    }

    #[test]
    fn a_release_without_chapters_marks_nothing() {
        let film = Uuid::new_v4();
        assert!(release_segments(film, Some(release(film, None))).is_empty());
        assert!(release_segments(film, None).is_empty());
    }

    #[test]
    fn another_items_stream_marks_nothing() {
        let other = release(Uuid::new_v4(), Some(147));
        assert!(release_segments(Uuid::new_v4(), Some(other)).is_empty());
    }
}
