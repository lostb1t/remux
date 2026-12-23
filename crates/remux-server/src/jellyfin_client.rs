use crate::{
    api::{
        CollectionType, DeviceProfile, GetItemsQuery, ItemSortBy, SortOrder,
        SubtitleDeliveryMethod, SubtitleProfile,
    },
    db::auth::Device,
    device_profile::SubtitleCodec,
};

pub trait JellyfinClient: Send {
    /// Additional subtitle capabilities for this client. The client's reported
    /// profile is kept intact; these entries are merged into it per request.
    fn device_profile_subtitles(&self) -> Option<Vec<SubtitleProfile>> {
        None
    }

    fn hide_sources(&self) -> bool {
        false
    }

    fn mixed_collection_type(&self) -> Option<CollectionType> {
        None
    }

    /// Returns true when the query carries the client's built-in default sort,
    /// meaning the user has not expressed a preference and the collection's own
    /// sort order should be applied instead.
    fn is_default_sort(&self, q: &GetItemsQuery) -> bool {
        let sort_by = q
            .sort_by
            .as_deref()
            .unwrap_or_default();
        match sort_by.first() {
            None => true,
            // Apps list by name from A to Z; Z to A is the user's choice.
            Some(ItemSortBy::SortName | ItemSortBy::Name | ItemSortBy::IsFolder) => {
                !sorts_names_descending(q, sort_by)
            }
            // Newest first is a built-in default too, for example SenPlayer's
            // DateLastContentAdded,DateCreated,SortName.
            Some(ItemSortBy::DateCreated | ItemSortBy::DateLastContentAdded) => true,
            Some(_) => false,
        }
    }
}

/// Whether the first name sort in `sort_by` runs from Z to A. A sort without
/// an order of its own takes the first one.
fn sorts_names_descending(q: &GetItemsQuery, sort_by: &[ItemSortBy]) -> bool {
    let orders = q
        .sort_order
        .as_deref()
        .unwrap_or_default();
    sort_by
        .iter()
        .position(|s| matches!(s, ItemSortBy::SortName | ItemSortBy::Name))
        .and_then(|i| {
            orders
                .get(i)
                .or(orders.first())
        })
        .is_some_and(|order| *order == SortOrder::Descending)
}

pub struct Plezy;
pub struct Swiftfin;
pub struct SenPlayer;
pub struct Infuse;
pub struct JellyfinWeb;
pub struct GenericClient;

impl JellyfinClient for Plezy {
    fn hide_sources(&self) -> bool {
        true
    }
}

impl JellyfinClient for Swiftfin {
    fn mixed_collection_type(&self) -> Option<CollectionType> {
        // Swiftfin's SDK has no "mixed" case; homevideos is accepted and shows a home row.
        Some(CollectionType::Homevideos)
    }
}

impl JellyfinClient for SenPlayer {}

impl JellyfinClient for Infuse {
    fn device_profile_subtitles(&self) -> Option<Vec<SubtitleProfile>> {
        // Infuse can read these tracks inside the original video even though
        // its Jellyfin profile advertises only external subtitle delivery.
        Some(
            [
                SubtitleCodec::Pgs,
                SubtitleCodec::Srt,
                SubtitleCodec::Ass,
                SubtitleCodec::DvdSub,
                SubtitleCodec::DvbSub,
                SubtitleCodec::WebVtt,
                SubtitleCodec::MovText,
            ]
            .into_iter()
            .map(|format| SubtitleProfile {
                format: Some(format.to_string()),
                method: Some(SubtitleDeliveryMethod::Embed),
            })
            .collect(),
        )
    }
}

impl JellyfinClient for JellyfinWeb {
    fn is_default_sort(&self, q: &GetItemsQuery) -> bool {
        // jellyfin-web's built-in defaults, all ascending:
        // - a collection's own page sends no SortBy
        //   (apps/legacy/controllers/itemDetails/index.js)
        // - the library pages send SortName, or SeriesSortName on the
        //   Episodes tab (apps/modern/features/libraries/utils/settings.ts)
        // - the older Movies page sends SortName,ProductionYear
        //   (apps/legacy/controllers/movies/movies.js)
        // - the folder view sends IsFolder,SortName (apps/legacy/controllers/list.js)
        // Any other sort is one the user picked, and beats the collection's.
        let ascending = q
            .sort_order
            .as_deref()
            .is_none_or(|order| {
                order
                    .iter()
                    .all(|o| *o == SortOrder::Ascending)
            });
        let Some(sort_by) = q
            .sort_by
            .as_deref()
        else {
            return true;
        };
        ascending
            && matches!(
                sort_by,
                [] | [ItemSortBy::SortName]
                    | [ItemSortBy::SeriesSortName]
                    | [ItemSortBy::SortName, ItemSortBy::ProductionYear]
                    | [ItemSortBy::IsFolder, ItemSortBy::SortName]
            )
    }
}

impl JellyfinClient for GenericClient {}

pub fn from_device(device: &Device) -> Box<dyn JellyfinClient> {
    match device
        .app_name
        .as_str()
    {
        "Plezy" => Box::new(Plezy),
        s if s.contains("Swiftfin") => Box::new(Swiftfin),
        "SenPlayer" => Box::new(SenPlayer),
        "Jellyfin Web" => Box::new(JellyfinWeb),
        s if s
            .to_ascii_lowercase()
            .starts_with("infuse") =>
        {
            Box::new(Infuse)
        }
        _ => Box::new(GenericClient),
    }
}

pub fn merge_device_profile_subtitles(
    device: &Device,
    profile: Option<DeviceProfile>,
) -> Option<DeviceProfile> {
    let mut profile = profile?;
    if let Some(additional) = from_device(device).device_profile_subtitles() {
        for subtitle in additional {
            if !profile
                .subtitle_profiles
                .iter()
                .any(|existing| {
                    existing.method == subtitle.method
                        && existing
                            .format
                            .as_deref()
                            .zip(
                                subtitle
                                    .format
                                    .as_deref(),
                            )
                            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
                })
            {
                profile
                    .subtitle_profiles
                    .push(subtitle);
            }
        }
    }
    Some(profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_created_sort_counts_as_default_sort() {
        let q = |sort_by| GetItemsQuery {
            sort_by,
            ..Default::default()
        };
        assert!(GenericClient.is_default_sort(&q(Some(vec![ItemSortBy::DateCreated]))));
        assert!(
            GenericClient
                .is_default_sort(&q(Some(vec![ItemSortBy::DateLastContentAdded])))
        );
        assert!(GenericClient.is_default_sort(&q(Some(vec![ItemSortBy::SortName]))));
        assert!(
            !GenericClient.is_default_sort(&q(Some(vec![ItemSortBy::CommunityRating])))
        );
    }

    #[test]
    fn a_descending_name_sort_is_the_users_choice() {
        use ItemSortBy::{DateCreated, DateLastContentAdded, IsFolder, Name, SortName};
        use SortOrder::{Ascending, Descending};
        let q = |sort_by: &[ItemSortBy], sort_order: &[SortOrder]| GetItemsQuery {
            sort_by: Some(sort_by.to_vec()),
            sort_order: Some(sort_order.to_vec()),
            ..Default::default()
        };
        for client in [&GenericClient as &dyn JellyfinClient, &SenPlayer, &Infuse] {
            assert!(!client.is_default_sort(&q(&[SortName], &[Descending])));
            assert!(!client.is_default_sort(&q(&[Name], &[Descending])));
            assert!(!client.is_default_sort(&q(&[IsFolder, SortName], &[Descending])));
            assert!(
                !client.is_default_sort(&q(
                    &[IsFolder, SortName],
                    &[Ascending, Descending]
                ))
            );

            assert!(client.is_default_sort(&q(&[SortName], &[Ascending])));
            assert!(client.is_default_sort(&q(&[SortName], &[])));
            assert!(client.is_default_sort(&q(&[DateCreated], &[Descending])));
            // SenPlayer's built-in default.
            assert!(client.is_default_sort(&q(
                &[DateLastContentAdded, DateCreated, SortName],
                &[Descending]
            )));
        }
    }

    #[test]
    fn jellyfin_webs_built_in_sorts_are_its_only_defaults() {
        let web = from_device(&Device {
            app_name: "Jellyfin Web".into(),
            ..Default::default()
        });
        let q = |sort_by: Option<Vec<ItemSortBy>>,
                 sort_order: Option<Vec<SortOrder>>| {
            GetItemsQuery {
                sort_by,
                sort_order,
                ..Default::default()
            }
        };
        let asc = || Some(vec![SortOrder::Ascending]);

        // What web sends before the user picks a sort.
        assert!(web.is_default_sort(&q(None, None)));
        assert!(web.is_default_sort(&q(Some(vec![ItemSortBy::SortName]), asc())));
        assert!(web.is_default_sort(&q(Some(vec![ItemSortBy::SeriesSortName]), asc())));
        assert!(web.is_default_sort(&q(
            Some(vec![ItemSortBy::SortName, ItemSortBy::ProductionYear]),
            asc()
        )));
        assert!(web.is_default_sort(&q(
            Some(vec![ItemSortBy::IsFolder, ItemSortBy::SortName]),
            None
        )));

        // A sort the user picked beats the collection's.
        assert!(!web.is_default_sort(&q(
            Some(vec![ItemSortBy::DateCreated, ItemSortBy::SortName]),
            asc()
        )));
        assert!(!web.is_default_sort(&q(
            Some(vec![ItemSortBy::DatePlayed, ItemSortBy::SortName]),
            asc()
        )));
        assert!(!web.is_default_sort(&q(
            Some(vec![ItemSortBy::CommunityRating, ItemSortBy::SortName]),
            asc()
        )));
        assert!(!web.is_default_sort(&q(
            Some(vec![ItemSortBy::SortName]),
            Some(vec![SortOrder::Descending])
        )));
    }

    #[test]
    fn infuse_adds_embed_without_replacing_reported_subtitle_profiles() {
        let device = Device {
            app_name: "Infuse-Direct".into(),
            ..Default::default()
        };
        let reported = DeviceProfile {
            max_streaming_bitrate: Some(200_000_000),
            subtitle_profiles: vec![SubtitleProfile {
                format: Some("vtt".into()),
                method: Some(SubtitleDeliveryMethod::External),
            }],
            ..Default::default()
        };

        let merged =
            merge_device_profile_subtitles(&device, Some(reported.clone())).unwrap();
        assert_eq!(merged.max_streaming_bitrate, reported.max_streaming_bitrate);
        assert!(
            merged
                .subtitle_profiles
                .iter()
                .any(|profile| {
                    profile
                        .format
                        .as_deref()
                        == Some("vtt")
                        && profile.method == Some(SubtitleDeliveryMethod::External)
                })
        );
        for codec in ["pgssub", "subrip", "ass"] {
            assert!(merged.subtitle_profiles.iter().any(|profile| {
                profile.method == Some(SubtitleDeliveryMethod::Embed)
                    && profile.format.as_deref().is_some_and(|format| {
                        crate::device_profile::subtitle_codec_matches_profile(codec, format)
                    })
            }));
        }
        assert_eq!(
            reported
                .subtitle_profiles
                .len(),
            1
        );

        let merged_again =
            merge_device_profile_subtitles(&device, Some(merged.clone())).unwrap();
        assert_eq!(
            merged_again
                .subtitle_profiles
                .len(),
            merged
                .subtitle_profiles
                .len()
        );
    }

    #[test]
    fn generic_client_does_not_change_profile_and_missing_profile_stays_missing() {
        let generic = Device {
            app_name: "Generic".into(),
            ..Default::default()
        };
        let profile = DeviceProfile {
            subtitle_profiles: vec![SubtitleProfile {
                format: Some("vtt".into()),
                method: Some(SubtitleDeliveryMethod::External),
            }],
            ..Default::default()
        };
        let merged = merge_device_profile_subtitles(&generic, Some(profile)).unwrap();
        assert_eq!(
            merged
                .subtitle_profiles
                .len(),
            1
        );

        let infuse = Device {
            app_name: "Infuse".into(),
            ..Default::default()
        };
        assert!(merge_device_profile_subtitles(&infuse, None).is_none());
    }
}
