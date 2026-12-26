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

    async fn segment_fetch(
        &self,
        media: &db::Media,
        _ctx: &AppContext,
    ) -> Result<MediaSegments> {
        let (imdb_id, episode) = lookup(media).ok_or_else(|| anyhow!("no imdb id"))?;
        remux_sdks::theintrodb::fetch_segments(imdb_id, episode).await
    }
}
