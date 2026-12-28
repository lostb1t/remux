use anyhow::{Result, anyhow};
use async_trait::async_trait;
use remux_sdks::remux::MediaSegments;
use std::sync::Arc;
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    MediaKind, ResourceType, SegmentAddon, theintrodb::probed_duration_ms,
};
use crate::{AppContext, db};

pub struct IntroDbPreset;

impl AddonPreset for IntroDbPreset {
    fn id(&self) -> &'static str {
        "introdb"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "introdb".to_string(),
            display_name: "IntroDb".to_string(),
            description:
                "Fetches intro/credits timestamps from the community IntroDb database."
                    .to_string(),
            icon: None,
            supported_resources: vec![AddonMetadata::simple_resource(
                ResourceType::Segment,
            )],
            supported_types: vec![MediaKind::Episode],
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
        let addon = Arc::new(IntroDbAddon);
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            segment: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(IntroDbPreset))
}

/// What can follow the credits in the same cut: a scene or a preview.
const MAX_AFTER_OUTRO_MS: i64 = 3 * 60_000;

/// Whether the credits end too long before the end of the played file to have
/// been timed on its cut. IntroDb doesn't say how long the file was that its
/// segments were timed on.
fn is_shorter_cut(segments: &MediaSegments, duration_ms: i64) -> bool {
    segments
        .outro
        .as_ref()
        .is_some_and(|outro| {
            duration_ms - outro.end_ticks / 10_000 > MAX_AFTER_OUTRO_MS
        })
}

pub struct IntroDbAddon;

#[async_trait]
impl AddonKind for IntroDbAddon {
    fn id(&self) -> &'static str {
        "introdb"
    }
}

#[async_trait]
impl SegmentAddon for IntroDbAddon {
    fn supports(&self, media: &db::Media) -> bool {
        matches!(media.kind, db::MediaKind::Episode | db::MediaKind::Stream)
            && media
                .grandparent
                .as_deref()
                .map_or(false, |gp| {
                    gp.external_ids
                        .imdb
                        .is_some()
                })
            && media
                .parent_idx
                .is_some()
            && media
                .idx
                .is_some()
    }

    async fn segment_fetch(
        &self,
        media: &db::Media,
        _ctx: &AppContext,
    ) -> Result<MediaSegments> {
        let imdb_id = media
            .grandparent
            .as_deref()
            .and_then(|gp| {
                gp.external_ids
                    .imdb
                    .as_deref()
            })
            .ok_or_else(|| anyhow!("no grandparent imdb"))?;
        remux_sdks::introdb::fetch_episode_segments(
            imdb_id,
            media
                .parent_idx
                .unwrap(),
            media
                .idx
                .unwrap(),
        )
        .await
    }

    /// Nothing where the segments are a shorter cut's: its credits, and often
    /// its intro, are at another time in this release.
    async fn segment_fetch_for_release(
        &self,
        media: &db::Media,
        release: Uuid,
        ctx: &AppContext,
    ) -> Result<MediaSegments> {
        let segments = self
            .segment_fetch(media, ctx)
            .await?;
        if segments
            .outro
            .is_none()
        {
            return Ok(segments);
        }
        let stream = db::Media::get_by_id(&ctx.db, &release).await?;
        match probed_duration_ms(media.id, stream) {
            Some(duration_ms) if is_shorter_cut(&segments, duration_ms) => {
                Ok(MediaSegments::default())
            }
            _ => Ok(segments),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::Segment;

    fn with_outro(start_secs: i64, end_secs: i64) -> MediaSegments {
        MediaSegments {
            outro: Some(Segment {
                start_ticks: start_secs * 10_000_000,
                end_ticks: end_secs * 10_000_000,
            }),
            ..Default::default()
        }
    }

    /// The Office (US) S9E12 and S5E22: credits of the aired cut, played in
    /// the extended one.
    #[test]
    fn credits_far_before_the_end_are_a_shorter_cuts() {
        assert!(is_shorter_cut(&with_outro(1284, 1335), 1_894_000));
        assert!(is_shorter_cut(&with_outro(1260, 1298), 1_972_000));
    }

    #[test]
    fn credits_near_the_end_are_kept() {
        // To the end of the file, and a little past it.
        assert!(!is_shorter_cut(&with_outro(1260, 1298), 1_298_000));
        assert!(!is_shorter_cut(&with_outro(1260, 1298), 1_296_000));
        // Followed by a scene or a preview.
        assert!(!is_shorter_cut(
            &with_outro(1260, 1298),
            1_298_000 + 180_000
        ));
    }

    #[test]
    fn without_credits_nothing_tells_the_cut() {
        assert!(!is_shorter_cut(&MediaSegments::default(), 1_894_000));
    }
}
