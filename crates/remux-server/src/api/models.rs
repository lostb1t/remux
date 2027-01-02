pub use remux_sdks::remux::*;

use crate::{common, db};
use anyhow::Result;
use chrono::Datelike;
use remux_macros::dto;

pub fn fields_include_relations(fields: Option<&[ItemFields]>) -> bool {
    fields.is_some_and(|fields| {
        fields.contains(&ItemFields::People)
            || fields.contains(&ItemFields::Genres)
            || fields.contains(&ItemFields::Studios)
            || fields.contains(&ItemFields::ProductionLocations)
    })
}

pub fn fields_include_people(fields: Option<&[ItemFields]>) -> bool {
    fields.is_some_and(|fields| fields.contains(&ItemFields::People))
}

/// `Some(true)` for a guide programme its guide marks with `mark` ("Live",
/// "Repeat", "Premiere"), else `None`.
fn program_mark(media: &db::Media, mark: &str) -> Option<bool> {
    (media.kind == db::MediaKind::TvProgram
        && media
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case(mark)))
    .then_some(true)
}

/// A guide programme's genres: its guide's `<category>` values, which the
/// IPTV refresh keeps as tags (`iptv::GENRE_TAG`), in the guide's order.
fn program_genres(media: &db::Media) -> Vec<String> {
    media
        .tags
        .iter()
        .filter_map(|tag| tag.strip_prefix(crate::iptv::GENRE_TAG))
        .map(str::to_string)
        .collect()
}

pub fn fields_include_tags(fields: Option<&[ItemFields]>) -> bool {
    fields.is_some_and(|fields| fields.contains(&ItemFields::Tags))
}

pub fn inject_lyric_stream(source: &mut MediaSourceInfo) {
    let next_idx = source
        .media_streams
        .iter()
        .map(|s| s.index)
        .max()
        .unwrap_or(-1)
        + 1;
    source
        .media_streams
        .push(MediaStream {
            type_: MediaStreamType::Lyric,
            index: next_idx,
            is_external: true,
            ..Default::default()
        });
}

pub trait MediaSourceInfoExt {
    fn probe(&self) -> Result<MediaSourceInfo>;
    fn probe_with_url(&self, url: &str) -> Result<MediaSourceInfo>;
}

impl MediaSourceInfoExt for db::Media {
    fn probe(&self) -> Result<MediaSourceInfo> {
        use crate::stream::StreamDescriptor;
        let url = match self
            .stream_info
            .as_ref()
            .map(|si| &si.descriptor)
        {
            Some(StreamDescriptor::Http { url, .. }) => url.clone(),
            Some(StreamDescriptor::Local(p)) => p
                .to_string_lossy()
                .into_owned(),
            _ => return Err(anyhow::anyhow!("cannot probe this stream type directly")),
        };
        self.probe_with_url(&url)
    }

    fn probe_with_url(&self, url: &str) -> Result<MediaSourceInfo> {
        let (mut probed, _) = crate::playback::probe::probe_media(url)?;

        probed.id = self
            .id
            .clone();
        probed.name = Some(
            self.title
                .clone(),
        );
        probed.path = self
            .stream_info
            .as_ref()
            .and_then(|si| {
                si.descriptor
                    .as_http_url()
                    .map(str::to_owned)
            });

        Ok(probed)
    }
}

pub fn device_info_from(
    device: &db::auth::Device,
    username: Option<&str>,
    caller_token: &str,
) -> DeviceInfo {
    DeviceInfo {
        name: Some(
            device
                .name
                .clone(),
        ),
        custom_name: None,
        access_token: None,
        id: Some(
            device
                .id
                .clone(),
        ),
        last_user_name: username.map(str::to_owned),
        app_name: Some(
            device
                .app_name
                .clone(),
        ),
        app_version: Some(
            device
                .app_version
                .clone(),
        ),
        last_user_id: Some(device.user_id),
        date_last_activity: device.last_activity_at,
        icon_url: None,
        date_created: device.created_at,
        remux: Some(DeviceInfoRemux {
            remote_end_point: device
                .remote_ip
                .clone(),
            user_id: Some(device.user_id),
            is_current_session: Some(
                device
                    .access_token
                    .expose()
                    == caller_token,
            ),
            four_k: Some(device.four_k_support()),
        }),
    }
}

pub fn db_display_prefs_to_dto(
    prefs: db::JellyfinDisplayPrefs,
) -> DisplayPreferencesDto {
    let data = prefs.data;
    DisplayPreferencesDto {
        id: Some(prefs.id),
        view_type: data
            .view_type
            .clone(),
        sort_by: data
            .sort_by
            .clone(),
        index_by: data
            .index_by
            .clone(),
        remember_indexing: data.remember_indexing,
        primary_image_height: data.primary_image_height,
        primary_image_width: data.primary_image_width,
        custom_prefs: data
            .custom_prefs
            .clone(),
        scroll_direction: data
            .scroll_direction
            .clone(),
        show_backdrop: data.show_backdrop,
        remember_sorting: data.remember_sorting,
        sort_order: data
            .sort_order
            .clone(),
        show_sidebar: data.show_sidebar,
        client: prefs.client,
    }
}

impl Into<MediaType> for db::MediaKind {
    fn into(self) -> MediaType {
        match self {
            db::MediaKind::Movie => MediaType::Movie,
            db::MediaKind::Series => MediaType::Series,
            db::MediaKind::Season => MediaType::Season,
            db::MediaKind::Episode => MediaType::Episode,
            db::MediaKind::Collection => MediaType::BoxSet,
            db::MediaKind::Folder => MediaType::Folder,
            db::MediaKind::Genre => MediaType::Genre,
            db::MediaKind::MusicGenre => MediaType::MusicGenre,
            db::MediaKind::Person => MediaType::Person,
            db::MediaKind::Studio => MediaType::Studio,
            db::MediaKind::Country => MediaType::Studio,
            db::MediaKind::TvChannel => MediaType::TvChannel,
            db::MediaKind::TvProgram => MediaType::Program,
            db::MediaKind::Track => MediaType::Audio,
            db::MediaKind::Album => MediaType::MusicAlbum,
            db::MediaKind::Artist => MediaType::MusicArtist,
            db::MediaKind::Playlist => MediaType::Playlist,
            db::MediaKind::Stream | db::MediaKind::StreamGroup => MediaType::Video,
            db::MediaKind::Subtitle => MediaType::Video,
            db::MediaKind::Intro => MediaType::Video,
            db::MediaKind::Trailer => MediaType::Trailer,
            db::MediaKind::Recording => MediaType::Video,
        }
    }
}

pub fn db_media_kind_to_collection_type(
    kind: db::CollectionMediaKind,
) -> Option<CollectionType> {
    match kind {
        db::CollectionMediaKind::Movie => Some(CollectionType::Movies),
        db::CollectionMediaKind::Series => Some(CollectionType::Tvshows),
        // Jellyfin has no type for episodes; a tvshows library is expected to
        // hold series, so clients get the neutral mixed type instead.
        db::CollectionMediaKind::Episode | db::CollectionMediaKind::Mixed => {
            Some(CollectionType::Mixed)
        }
        // Jellyfin sends no type, but its web client then asks for films and
        // series only, and most recordings are neither.
        db::CollectionMediaKind::Recording => Some(CollectionType::Homevideos),
        db::CollectionMediaKind::Music => Some(CollectionType::Music),
        db::CollectionMediaKind::Collection => Some(CollectionType::Boxsets),
        db::CollectionMediaKind::Playlist => Some(CollectionType::Playlists),
    }
}

impl db::Media {
    /// What a recording is sent as. As in Jellyfin: a recorded film is a movie,
    /// anything else a video.
    pub fn recording_type(&self) -> MediaType {
        if self.program_kind == Some(db::ProgramKind::Movie) {
            MediaType::Movie
        } else {
            MediaType::Video
        }
    }
}

pub fn db_user_to_dto(data_dir: &std::path::Path, user: db::User) -> UserDto {
    let can_delete_content = user.can_delete_content();
    let config = user
        .configuration
        .map(|c| c.0)
        .unwrap_or_default();
    let mut policy = user
        .policy
        .map(|p| p.0)
        .unwrap_or_default();
    policy.is_administrator = user.is_admin;
    policy.enable_content_deletion = can_delete_content;
    if user.is_admin {
        policy.enable_collection_management = true;
        policy.enable_live_tv_management = true;
        policy.enable_subtitle_management = true;
    }
    // SyncPlay requires group lifecycle, playback commands, and websocket
    // coordination. Do not advertise it while those server APIs are absent.
    policy.sync_play_access = SyncPlayUserAccessType::None;
    let defaults = UserPolicy::default();
    macro_rules! default_if_empty {
        ($field:ident) => {
            if policy
                .$field
                .is_empty()
            {
                policy.$field = defaults
                    .$field
                    .clone();
            }
        };
    }
    default_if_empty!(authentication_provider_id);
    default_if_empty!(password_reset_provider_id);
    let primary_image_tag = if crate::api::users::user_has_avatar(data_dir, &user.id) {
        Some(
            user.id
                .to_string(),
        )
    } else {
        None
    };
    UserDto {
        server_id: common::server_id(),
        name: user.username,
        id: user.id,
        configuration: Some(config),
        policy,
        primary_image_tag,
        enable_auto_login: Some(false),
        has_configured_easy_password: false,
        has_configured_password: true,
        has_password: true,
        last_activity_date: None,
        last_login_date: None,
        primary_image_aspect_ratio: None,
        server_name: None,
    }
}

fn media_image_tag(media: &db::Media, kind: db::ImageKind) -> Option<String> {
    media
        .images
        .get(kind)
        .map(|i| {
            i.tag()
                .to_string()
        })
}

fn parent_image_tag(parent: Option<&db::Media>, kind: db::ImageKind) -> Option<String> {
    parent?
        .images
        .get(kind)
        .map(|i| {
            i.tag()
                .to_string()
        })
}

/// A series' or season's `PlayedPercentage`: Jellyfin reports it from the
/// episode counts, 0 included, rather than from a playback position.
fn folder_played_percentage(media: &db::Media) -> Option<f32> {
    matches!(media.kind, db::MediaKind::Series | db::MediaKind::Season)
        .then_some(media.played_percentage)
        .flatten()
        .map(|p| p as f32)
}

/// Derive a series' or season's `Played` flag from its episode counts when
/// both `played_percentage` and `unplayed_item_count` were populated.
fn folder_is_played(media: &db::Media) -> Option<bool> {
    folder_played_percentage(media).and_then(|_| {
        media
            .unplayed_item_count
            .map(|u| u == 0)
    })
}

pub fn db_state_to_dto(
    state: db::UserMediaState,
    media: &db::Media,
) -> UserItemDataDto {
    use crate::common::ToRunTimeTicks;
    // Live TV has no position to resume from; clients would open the channel
    // at that offset.
    let position = if media
        .kind
        .supports_position_resume()
    {
        state.playback_position
    } else {
        0
    };
    let played_percentage = media
        .runtime
        .filter(|&r| r > 0)
        .map(|r| (position as f32 / r as f32 * 100.0).clamp(0.0, 100.0));
    UserItemDataDto {
        played: folder_is_played(media).unwrap_or_else(|| {
            state.play_count > 0
                || state
                    .played_at
                    .is_some()
        }),
        last_played_date: state
            .last_played_at
            .or(state.played_at)
            .map(|x| x.and_utc()),
        playback_position_ticks: position
            .to_ticks(common::TickUnit::Seconds)
            .unwrap_or(0),
        play_count: state.play_count as i32,
        is_favorite: state.favorite,
        rating: state.rating,
        likes: state.likes(),
        played_percentage: folder_played_percentage(media).or(
            // Jellyfin omits a video's PlayedPercentage when it is 0
            played_percentage.filter(|&p| p > 0.0),
        ),
        unplayed_item_count: media.unplayed_item_count,
        key: media
            .id
            .to_string(),
        item_id: media.id,
        ..Default::default()
    }
}

/// A row's `UserData`, from the user state and folder counts
/// `Media::get_by_filter` filled in.
pub fn user_data_dto(media: &db::Media) -> UserItemDataDto {
    media
        .user_state
        .clone()
        .map(|s| db_state_to_dto(s, media))
        .unwrap_or_else(|| UserItemDataDto {
            played: folder_is_played(media).unwrap_or(false),
            item_id: media
                .id
                .clone(),
            key: media
                .id
                .to_string(),
            unplayed_item_count: media.unplayed_item_count,
            played_percentage: folder_played_percentage(media),
            ..Default::default()
        })
}

/// Stub sources for items without resolvable sources: two entries so
/// multi-version clients (e.g. Infuse) expose a version picker.
fn stub_sources(media: &db::Media) -> Vec<MediaSourceInfo> {
    vec![
        media
            .clone()
            .into(),
        MediaSourceInfo {
            id: uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                format!("{}-stub2", media.id).as_bytes(),
            ),
            e_tag: media.id,
            name: Some(format!("{} (2)", media.title)),
            protocol: MediaProtocol::File,
            container: None,
            ..Default::default()
        },
    ]
}

/// The rating shown to clients. The stored `rating_audience` is weighted
/// towards a prior, which suits sorting but pulls an episode, which has few
/// votes, to nearly the same score as every other episode. Episodes show the
/// provider's own score instead.
fn community_rating(media: &db::Media) -> Option<f64> {
    let provider = media
        .external_ratings
        .as_ref()
        .filter(|ratings| {
            ratings
                .tmdb
                .is_some()
        });
    match (&media.kind, provider) {
        (db::MediaKind::Episode, Some(ratings)) => ratings.provider_rating(),
        _ => media.rating_audience,
    }
}

/// The response item for `media`, in the language of `translations`
/// (`db::Translations::none()` for the server language).
pub fn db_media_to_item(
    media: db::Media,
    hide_sources: bool,
    translations: &db::Translations,
) -> BaseItemDto {
    db_media_to_item_inner(media, hide_sources, true, translations)
}

pub fn db_media_to_item_for_list(
    media: db::Media,
    hide_sources: bool,
    fields: Option<&[ItemFields]>,
    translations: &db::Translations,
) -> BaseItemDto {
    let include_sources = fields.is_some_and(|fields| {
        fields.contains(&ItemFields::MediaSources) || fields.contains(&ItemFields::Path)
    });
    db_media_to_item_inner(media, hide_sources, include_sources, translations)
}

fn db_media_to_item_inner(
    mut media: db::Media,
    hide_sources: bool,
    include_sources: bool,
    translations: &db::Translations,
) -> BaseItemDto {
    use crate::common::ToRunTimeTicks;

    translations.localize(&mut media);

    let type_ = media
        .kind
        .clone()
        .into();

    let primary_tag = media_image_tag(&media, db::ImageKind::Primary).or_else(|| {
        if media.kind == db::MediaKind::Track {
            // Tracks inherit album art when they have no dedicated cover.
            parent_image_tag(
                media
                    .parent
                    .as_deref(),
                db::ImageKind::Primary,
            )
        } else if matches!(
            media.kind,
            db::MediaKind::Collection | db::MediaKind::Folder
        ) {
            // For collections/folders with no poster image, set a synthetic
            // tag so clients know to request the generated placeholder.
            // Include updated_at so deleting an image (which touches it)
            // produces a new tag and busts the client cache.
            // A UUID like any other tag, as many clients accept nothing else.
            let changed_at = media
                .updated_at
                .and_utc()
                .timestamp();
            Some(uuid::Uuid::new_v5(&media.id, &changed_at.to_be_bytes()).to_string())
        } else if matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Series) {
            // A movie or series the provider has no poster for gets a
            // generated title card (see `api/images.rs`). Without a tag,
            // clients that draw a frame from the video show the "No streams
            // available" clip as its poster. The tag follows the title this
            // reader sees, so each language's card is cached apart.
            Some(crate::services::image::ImageService::title_card_tag(
                &media.title,
                media
                    .released_at
                    .map(|d| d.year()),
            ))
        } else {
            None
        }
    });

    let mut item = BaseItemDto {
        id: media
            .id
            .clone(),
        server_id: common::server_id(),
        name: Some(
            media
                .title
                .clone(),
        ),
        overview: media
            .description
            .clone()
            .map(Into::into),
        play_access: Some("Full".to_string()),
        can_delete: Some(false),
        can_download: Some(false),
        lock_data: Some(media.is_locked),
        locked_fields: media
            .locked_fields
            .iter()
            .map(|f| f.to_string())
            .collect(),
        has_lyrics: (media.kind == db::MediaKind::Track).then_some(true),
        type_,
        parent_id: media
            .parent_id
            .clone(),
        // YouTube trailers only: clients hand a remote trailer to YouTube and
        // can't play any other URL. Direct ones are local trailers.
        remote_trailers: media
            .trailers
            .iter()
            .flatten()
            .filter_map(|t| {
                Some(ExternalUrl {
                    name: t
                        .name
                        .clone(),
                    url: Some(t.youtube_url()?),
                })
            })
            .collect(),
        local_trailer_count: media
            .trailers
            .as_ref()
            .map(|trailers| {
                trailers
                    .iter()
                    .filter(|t| {
                        t.direct_url()
                            .is_some()
                    })
                    .count() as i64
            }),
        extra_type: (media.kind == db::MediaKind::Trailer)
            .then(|| "Trailer".to_string()),
        series_id: matches!(media.kind, db::MediaKind::Episode | db::MediaKind::Season)
            .then(|| {
                media
                    .grandparent_id
                    .or(media.parent_id)
            })
            .flatten(),
        season_id: (media.kind == db::MediaKind::Episode)
            .then(|| media.parent_id)
            .flatten(),
        user_data: Some(user_data_dto(&media)),
        media_type: match media.kind {
            db::MediaKind::Movie
            | db::MediaKind::Episode
            | db::MediaKind::TvChannel
            | db::MediaKind::TvProgram
            | db::MediaKind::Intro
            | db::MediaKind::Trailer
            | db::MediaKind::Recording => MediaType::Video,
            db::MediaKind::Track => MediaType::Audio,
            db::MediaKind::Playlist => match media.collection_media_kind {
                Some(db::CollectionMediaKind::Music) => MediaType::Audio,
                Some(_) => MediaType::Video,
                None => MediaType::Other,
            },
            _ => MediaType::Other,
        },
        is_movie: (media.kind == db::MediaKind::Movie
            || matches!(media.program_kind, Some(db::ProgramKind::Movie)))
        .then_some(true),
        // Jellyfin also counts a programme with an episode number as a series.
        is_series: (matches!(media.program_kind, Some(db::ProgramKind::Series))
            || (media.kind == db::MediaKind::TvProgram
                && (media
                    .idx
                    .is_some()
                    // As in Jellyfin: an episode title makes it a series.
                    || crate::iptv::sub_title(&media).is_some())))
        .then_some(true),
        is_news: media
            .program_kind
            .as_ref()
            .map(|k| matches!(k, db::ProgramKind::News)),
        is_kids: media
            .program_kind
            .as_ref()
            .map(|k| matches!(k, db::ProgramKind::Kids)),
        is_sports: media
            .program_kind
            .as_ref()
            .map(|k| matches!(k, db::ProgramKind::Sports)),
        is_place_holder: media
            .sources
            .as_ref()
            .map(|sources| sources.is_empty()),
        premiere_date: media
            .released_at
            .clone()
            .map(|d| d.and_utc()),
        production_year: media
            .effective_release_year()
            .map(|y| y as i64),
        community_rating: community_rating(&media).map(|r| (r * 10.0).round() / 10.0),
        critic_rating: media
            .rating_critic
            .clone(),
        official_rating: media
            .certification
            .clone(),
        parent_index_number: media.parent_idx,
        image_tags: Some(ImageTags {
            primary: primary_tag.clone(),
            logo: media_image_tag(&media, db::ImageKind::Logo),
            backdrop: media_image_tag(&media, db::ImageKind::Backdrop),
            // A collection has no dedicated Thumb of its own — Thumb is just
            // the generated Primary artwork (see the matching serve-time
            // fallback in api/images.rs), so report the identical tag rather
            // than nothing, or a value a client would treat as a distinct
            // image and cache separately.
            thumb: media_image_tag(&media, db::ImageKind::Thumb).or_else(|| {
                if media.kind == db::MediaKind::Collection {
                    primary_tag.clone()
                } else {
                    None
                }
            }),
        }),
        index_number: media.idx,
        is_folder: media
            .kind
            .is_folder(),
        channel_type: if matches!(
            media.kind,
            db::MediaKind::TvChannel | db::MediaKind::TvProgram
        ) {
            Some("TV".to_string())
        } else {
            None
        },
        channel_number: media
            .channel_number
            .or_else(|| {
                media
                    .parent
                    .as_ref()
                    .and_then(|p| p.channel_number)
            })
            .map(|n| n.to_string()),
        start_date: media
            .live_start
            .map(|d| {
                d.and_utc()
                    .to_rfc3339()
            }),
        end_date: media
            .end_date
            .or(media.live_end)
            .map(|d| {
                d.and_utc()
                    .to_rfc3339()
            }),
        // A channel is live; a guide programme as its guide marks it (the
        // tags `iptv::save_marks` writes), sent only when true, as Jellyfin does.
        is_live: if media.kind == db::MediaKind::TvChannel {
            Some(true)
        } else {
            program_mark(&media, "Live")
        },
        is_repeat: program_mark(&media, "Repeat"),
        is_premiere: program_mark(&media, "Premiere"),
        backdrop_image_tags: media_image_tag(&media, db::ImageKind::Backdrop)
            .map(|tag| vec![tag])
            .unwrap_or_default(),
        provider_ids: Some(ProviderIds {
            // Episodes ingested before the per-episode external_ids fix
            // have no IMDB id of their own — fall back to the series's
            // IMDB so reviews / remote-image lookups have something to
            // work with on existing data without forcing a re-import.
            imdb: media
                .external_ids
                .imdb
                .as_deref()
                .or_else(|| {
                    if matches!(
                        media.kind,
                        db::MediaKind::Episode | db::MediaKind::Season
                    ) {
                        media
                            .grandparent
                            .as_deref()
                            .and_then(|gp| {
                                gp.external_ids
                                    .imdb
                                    .as_deref()
                            })
                    } else {
                        None
                    }
                })
                .map(|s| s.to_string()),
            tmdb: media
                .external_ids
                .tmdb
                .map(|id| id.to_string()),
            tvdb: media
                .external_ids
                .tvdb
                .map(|id| id.to_string()),
            ..Default::default()
        }),
        run_time_ticks: media
            .runtime
            .map(|r| {
                r.to_ticks(common::TickUnit::Seconds)
                    .unwrap()
            })
            .or_else(|| {
                if let (Some(start), Some(end)) = (media.live_start, media.live_end) {
                    // 0 for a programme that ends when it starts, as Jellyfin
                    // sends. Wholphin crashes on one without a length.
                    (end - start)
                        .num_seconds()
                        .max(0)
                        .to_ticks(common::TickUnit::Seconds)
                } else {
                    None
                }
            }),
        episode_title: crate::iptv::sub_title(&media).map(str::to_string),
        genres: if media.kind == db::MediaKind::TvProgram {
            program_genres(&media)
        } else {
            media
                .relations
                .as_ref()
                .map(|rels| {
                    rels.iter()
                        .filter(|(_, m)| {
                            matches!(
                                m.kind,
                                db::MediaKind::Genre | db::MediaKind::MusicGenre
                            )
                        })
                        .map(|(_, m)| {
                            m.title
                                .clone()
                        })
                        .collect()
                })
                .unwrap_or_default()
        },
        genre_items: media
            .relations
            .as_ref()
            .map(|rels| {
                rels.iter()
                    .filter(|(_, m)| {
                        matches!(
                            m.kind,
                            db::MediaKind::Genre | db::MediaKind::MusicGenre
                        )
                    })
                    .map(|(_, m)| NameIdPair {
                        id: m.id,
                        name: m
                            .title
                            .clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        people: media
            .relations
            .as_ref()
            .map(|rels| {
                rels.iter()
                    .filter(|(_, m)| m.kind == db::MediaKind::Person)
                    .map(|(rel, m)| BaseItemPerson {
                        id: m.id,
                        name: m
                            .title
                            .clone(),
                        role: rel
                            .role
                            .as_ref()
                            .and_then(|r| match r {
                                db::RelationRole::Actor => rel
                                    .character
                                    .clone()
                                    .or_else(|| Some("Actor".to_string())),
                                db::RelationRole::Director => {
                                    Some("Director".to_string())
                                }
                                db::RelationRole::Writer => Some("Writer".to_string()),
                                db::RelationRole::Producer => {
                                    Some("Producer".to_string())
                                }
                                db::RelationRole::Creator => {
                                    Some("Creator".to_string())
                                }
                                db::RelationRole::Catalog
                                | db::RelationRole::Playlist
                                | db::RelationRole::Collection => None,
                            }),
                        type_: rel
                            .role
                            .as_ref()
                            .and_then(|r| match r {
                                db::RelationRole::Actor => Some(
                                    if media.kind == db::MediaKind::Episode {
                                        "GuestStar"
                                    } else {
                                        "Actor"
                                    }
                                    .to_string(),
                                ),
                                db::RelationRole::Director => {
                                    Some("Director".to_string())
                                }
                                db::RelationRole::Writer => Some("Writer".to_string()),
                                db::RelationRole::Producer => {
                                    Some("Producer".to_string())
                                }
                                db::RelationRole::Creator => {
                                    Some("Creator".to_string())
                                }
                                db::RelationRole::Catalog
                                | db::RelationRole::Playlist
                                | db::RelationRole::Collection => None,
                            }),
                        primary_image_tag: media_image_tag(m, db::ImageKind::Primary),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        studios: media
            .relations
            .as_ref()
            .map(|rels| {
                rels.iter()
                    .filter(|(_, m)| m.kind == db::MediaKind::Studio)
                    .map(|(_, m)| NameIdPair {
                        id: m.id,
                        name: m
                            .title
                            .clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        child_count: media.child_count,
        recursive_item_count: media.recursive_item_count,
        album_count: media.album_count,
        song_count: media.song_count,
        movie_count: media.movie_count,
        series_count: media.series_count,
        // Music track fields: album name, album id, artist name
        album: (media.kind == db::MediaKind::Track)
            .then(|| {
                media
                    .parent
                    .as_ref()
                    .map(|p| {
                        p.title
                            .clone()
                    })
                    .or_else(|| {
                        media
                            .external_ids
                            .album_title
                            .clone()
                    })
            })
            .flatten(),
        album_id: (media.kind == db::MediaKind::Track)
            .then_some(media.parent_id)
            .flatten(),
        album_primary_image_tag: (media.kind == db::MediaKind::Track)
            .then(|| {
                parent_image_tag(
                    media
                        .parent
                        .as_deref(),
                    db::ImageKind::Primary,
                )
            })
            .flatten(),
        album_artist: matches!(media.kind, db::MediaKind::Track | db::MediaKind::Album)
            .then(|| {
                media
                    .grandparent
                    .as_ref()
                    .map(|gp| {
                        gp.title
                            .clone()
                    })
                    .or_else(|| {
                        media
                            .external_ids
                            .artist_name
                            .clone()
                    })
            })
            .flatten(),
        album_artists: if matches!(
            media.kind,
            db::MediaKind::Track | db::MediaKind::Album
        ) {
            media
                .grandparent_id
                .zip(
                    media
                        .grandparent
                        .as_ref()
                        .map(|gp| {
                            gp.title
                                .clone()
                        }),
                )
                .map(|(id, name)| vec![NameIdPair { id, name }])
                .or_else(|| {
                    media
                        .external_ids
                        .artist_name
                        .as_ref()
                        .map(|name| {
                            vec![NameIdPair {
                                id: uuid::Uuid::nil(),
                                name: name.clone(),
                            }]
                        })
                })
                .unwrap_or_default()
        } else {
            vec![]
        },
        artists: if matches!(media.kind, db::MediaKind::Track | db::MediaKind::Album) {
            media
                .grandparent
                .as_ref()
                .map(|gp| {
                    vec![
                        gp.title
                            .clone(),
                    ]
                })
                .or_else(|| {
                    media
                        .external_ids
                        .artist_name
                        .as_ref()
                        .map(|n| vec![n.clone()])
                })
                .unwrap_or_default()
        } else {
            vec![]
        },
        artist_items: if matches!(
            media.kind,
            db::MediaKind::Track | db::MediaKind::Album
        ) {
            media
                .grandparent_id
                .zip(
                    media
                        .grandparent
                        .as_ref()
                        .map(|gp| {
                            gp.title
                                .clone()
                        }),
                )
                .map(|(id, name)| vec![NameIdPair { id, name }])
                .or_else(|| {
                    media
                        .external_ids
                        .artist_name
                        .as_ref()
                        .map(|name| {
                            vec![NameIdPair {
                                id: uuid::Uuid::nil(),
                                name: name.clone(),
                            }]
                        })
                })
                .unwrap_or_default()
        } else {
            vec![]
        },
        tags: media
            .tags
            .iter()
            .filter(|tag| {
                !tag.starts_with(crate::iptv::GENRE_TAG)
                    && !tag.starts_with(crate::iptv::SUB_TITLE_TAG)
            })
            .cloned()
            .collect(),
        status: media
            .status
            .as_ref()
            .map(|s| match s {
                db::MediaStatus::Continuing => Status::Continuing,
                db::MediaStatus::Ended => Status::Ended,
                db::MediaStatus::Unreleased => Status::Unreleased,
                db::MediaStatus::Released | db::MediaStatus::Other => Status::Released,
            }),
        sort_name: Some(
            media
                .title
                .to_ascii_lowercase(),
        ),
        primary_image_aspect_ratio: Some(
            media
                .images
                .get(db::ImageKind::Primary)
                .and_then(|i| {
                    let (w, h) = (i.width?, i.height?);
                    if h == 0 {
                        return None;
                    }
                    Some(w as f32 / h as f32)
                })
                .unwrap_or_else(|| match media.kind {
                    db::MediaKind::Episode
                    | db::MediaKind::TvChannel
                    | db::MediaKind::TvProgram
                    | db::MediaKind::Collection
                    | db::MediaKind::Folder => 16.0 / 9.0,
                    _ => 0.6,
                }),
        ),
        remux: Some(RemuxInfo {
            watchlist: Some(
                media
                    .user_state
                    .as_ref()
                    .is_some_and(|s| s.watchlist),
            ),
            ignored: Some(
                media
                    .user_state
                    .as_ref()
                    .is_some_and(|s| s.ignored),
            ),
            collection_kind: media
                .collection_kind
                .as_ref()
                .and_then(|k| {
                    k.to_string()
                        .parse()
                        .ok()
                }),
            collection_media_kind: media
                .collection_media_kind
                .as_ref()
                .and_then(|k| {
                    k.to_string()
                        .parse()
                        .ok()
                }),
            collection_max_items: media.collection_max_items,
            smart_filter: media
                .parse_smart_filter()
                .cloned(),
            promoted: Some(media.promoted),
            digital_release_date: media
                .digital_released_at
                .map(|d| d.and_utc()),
            latest_auto_unplayed: media.collection_latest_auto_unplayed,
            latest_sort_digital: media.collection_latest_sort_digital,
            latest_shuffle: media.collection_latest_shuffle,
            collection_default_sort: media
                .collection_default_sort
                .clone(),
            collection_default_sort_order: media
                .collection_default_sort_order
                .clone(),
            image_config: media
                .collection_image_config
                .clone(),
            collection_cover: crate::services::image::existing_cover(&media).map(
                |cover| match cover {
                    crate::services::image::ExistingCover::Source(_) => {
                        CollectionCover::Uploaded
                    }
                    crate::services::image::ExistingCover::Gif => CollectionCover::Gif,
                },
            ),
            sort_order: media.sort_order,
            stremio_id: media
                .external_ids
                .custom_stremio_id
                .clone(),
            // Only a single item has them (`item_for_user`).
            ratings: None,
        }),
        enable_media_source_display: Some(true),
        date_created: Some(
            media
                .created_at
                .and_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ),
        original_language: media
            .original_language
            .clone(),
        production_locations: {
            let from_relations: Vec<String> = media
                .relations
                .as_ref()
                .map(|rels| {
                    rels.iter()
                        .filter(|(_, m)| m.kind == db::MediaKind::Country)
                        .map(|(_, m)| {
                            m.title
                                .clone()
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !from_relations.is_empty() {
                Some(from_relations)
            } else {
                (media.kind == db::MediaKind::Person)
                    .then(|| {
                        media
                            .country
                            .clone()
                            .map(|c| vec![c])
                    })
                    .flatten()
            }
        },
        ..Default::default()
    };

    // For Season items, season_id should be the season's own ID (not the parent series ID)
    if media.kind == db::MediaKind::Season {
        item.season_id = Some(item.id);
    }

    if matches!(media.kind, db::MediaKind::Episode | db::MediaKind::Season) {
        item.series_name = media
            .grandparent
            .as_ref()
            .map(|gp| {
                gp.title
                    .clone()
            });
        item.series_primary_image_tag = parent_image_tag(
            media
                .grandparent
                .as_deref(),
            db::ImageKind::Primary,
        );
        // The series item is where backdrop and logo images live.
        let series_uuid = if media.kind == db::MediaKind::Episode {
            media
                .grandparent_id
                .or(media.parent_id)
        } else {
            media.parent_id // season's parent is the series
        };
        let series_media = media
            .grandparent
            .as_deref()
            .or_else(|| {
                (media.kind == db::MediaKind::Season)
                    .then(|| {
                        media
                            .parent
                            .as_deref()
                    })
                    .flatten()
            });
        item.parent_backdrop_item_id = series_uuid;
        item.parent_backdrop_image_tags =
            parent_image_tag(series_media, db::ImageKind::Backdrop).map(|b| vec![b]);

        if let Some(logo_tag) = parent_image_tag(series_media, db::ImageKind::Logo) {
            item.parent_logo_item_id = series_uuid;
            item.parent_logo_image_tag = Some(logo_tag);
        }

        let season_primary = (media.kind == db::MediaKind::Episode)
            .then(|| {
                parent_image_tag(
                    media
                        .parent
                        .as_deref(),
                    db::ImageKind::Primary,
                )
            })
            .flatten();
        if let Some(tag) = season_primary {
            item.parent_primary_image_item_id = media.parent_id;
            item.parent_primary_image_tag = Some(tag);
        } else if let Some(tag) = parent_image_tag(series_media, db::ImageKind::Primary)
        {
            item.parent_primary_image_item_id = series_uuid;
            item.parent_primary_image_tag = Some(tag);
        }

        // Thumb: prefer season (direct parent) when it has a thumb image;
        // fall back to series thumb/backdrop so the field is never empty.
        let season_thumb = (media.kind == db::MediaKind::Episode)
            .then(|| {
                parent_image_tag(
                    media
                        .parent
                        .as_deref(),
                    db::ImageKind::Thumb,
                )
            })
            .flatten();
        if season_thumb.is_some() {
            item.parent_thumb_item_id = media.parent_id;
            item.parent_thumb_image_tag = season_thumb;
        } else {
            item.parent_thumb_item_id = series_uuid;
            item.parent_thumb_image_tag = parent_image_tag(
                media
                    .grandparent
                    .as_deref(),
                db::ImageKind::Thumb,
            )
            .or_else(|| {
                parent_image_tag(
                    media
                        .grandparent
                        .as_deref(),
                    db::ImageKind::Backdrop,
                )
            });
        }
        if media.kind == db::MediaKind::Episode {
            item.season_name = media
                .parent
                .as_ref()
                .map(|p| {
                    p.title
                        .clone()
                });
        }
    }

    // Build external URLs from provider IDs
    let mut external_urls = Vec::new();
    if let Some(ref imdb_id) = media
        .external_ids
        .imdb
    {
        external_urls.push(ExternalUrl {
            name: Some("IMDb".to_string()),
            url: Some(format!("https://www.imdb.com/title/{imdb_id}")),
        });
    }
    item.external_urls = external_urls;

    // several dlients require at least one stream. `Stream` is here because
    // Android TV refetches an item by MediaSource id when a version is picked
    // and reads `MediaSources` off that response without a PlaybackInfo call.
    // A trailer plays its own URL, like a stream, and a recording or an intro its
    // file. Wholphin skips an intro without a source.
    if !hide_sources
        && (media.kind == db::MediaKind::Movie
            || media.kind == db::MediaKind::Episode
            || media.kind == db::MediaKind::Track
            || media.kind == db::MediaKind::Stream
            || media.kind == db::MediaKind::Trailer
            || media.kind == db::MediaKind::Recording
            || media.kind == db::MediaKind::Intro)
    {
        item.can_download = Some(true);
        if media.kind != db::MediaKind::Track {
            item.video_type = Some(VideoType::VideoFile);
        }
        if include_sources {
            item.media_sources = match media
                .sources
                .clone()
            {
                Some(sources) if sources.is_empty() => Some(stub_sources(&media)),
                Some(sources) => {
                    let mut infos: Vec<MediaSourceInfo> = sources
                        .into_iter()
                        .map(MediaSourceInfo::from)
                        .collect();
                    // Clients expect the first source's ID to equal the parent item's ID.
                    if !infos.is_empty() {
                        infos[0].id = media.id;
                        infos[0].e_tag = media.id;
                    }
                    Some(infos)
                }
                // A recording or an intro is its own only version, loaded or not.
                None if matches!(
                    media.kind,
                    db::MediaKind::Recording | db::MediaKind::Intro
                ) =>
                {
                    Some(vec![
                        media
                            .clone()
                            .into(),
                    ])
                }
                None => Some(stub_sources(&media)),
            };
            item.path = item
                .media_sources
                .as_ref()
                .and_then(|s| s.first())
                .and_then(|s| {
                    s.path
                        .as_deref()
                })
                .map(|p| format!("{}.strm", p));
            item.bitrate = item
                .media_sources
                .as_ref()
                .and_then(|s| s.first())
                .and_then(|s| s.bitrate);
        }
    }

    if media.kind == db::MediaKind::Recording {
        item.type_ = media.recording_type();
    }

    if media.kind == db::MediaKind::TvProgram {
        item.channel_id = media.parent_id;
        item.channel_name = media
            .parent
            .as_ref()
            .map(|p| {
                p.title
                    .clone()
            });
        item.channel_primary_image_tag = parent_image_tag(
            media
                .parent
                .as_deref(),
            db::ImageKind::Primary,
        );
        item.location_type = LocationType::Remote;
        item.can_delete = Some(false);
        item.can_download = Some(false);
        item.lock_data = Some(false);
    }

    if media.kind == db::MediaKind::TvChannel {
        item.location_type = LocationType::Remote;
        item.can_delete = Some(false);
        item.can_download = Some(false);
        item.lock_data = Some(false);
        item.is_place_holder = Some(false);
        // Expose the IPTV group (M3U group-title / Xtream category) as a
        // tag, so clients can group and filter channels by it. The tag
        // filters and the parental tag policy match it in SQL the same way
        // (`push_has_any_tag` in db/media.rs).
        if let Some(group) = media
            .external_ids
            .iptv_group
            .as_ref()
            .filter(|g| !g.is_empty())
            && !item
                .tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(group))
        {
            item.tags
                .push(group.clone());
        }
        if include_sources {
            // Channels use direct-play passthrough — no GStreamer probe needed.
            item.media_sources = Some(vec![MediaSourceInfo {
                id: media.id,
                e_tag: media.id,
                name: Some(
                    media
                        .title
                        .clone(),
                ),
                path: media
                    .stream_info
                    .as_ref()
                    .and_then(|si| {
                        si.descriptor
                            .as_http_url()
                            .map(str::to_owned)
                    }),
                protocol: MediaProtocol::Http,
                is_remote: true,
                is_infinite_stream: true,
                supports_direct_play: true,
                supports_direct_stream: true,
                supports_transcoding: true,
                type_: MediaSourceType::Placeholder,
                video_type: VideoType::VideoFile,
                ..Default::default()
            }]);
        }
    }

    if media.kind == db::MediaKind::Collection {
        item.collection_type = media
            .collection_media_kind
            .clone()
            .and_then(db_media_kind_to_collection_type);
        if media.promoted || media.is_group_container() {
            item.type_ = MediaType::CollectionFolder;
            item.display_preferences_id = Some(
                item.id
                    .to_string(),
            );
        } else {
            item.type_ = MediaType::BoxSet;
        }
    }

    if media.kind == db::MediaKind::Folder {
        item.collection_type = Some(CollectionType::Boxsets);
        item.type_ = MediaType::CollectionFolder;
        item.display_preferences_id = Some(
            item.id
                .to_string(),
        );
    }

    item.etag = Some(item_etag(&media, &item));
    item
}

/// Changes when the item's metadata or one of its images does, as Jellyfin's,
/// which is made of the time it was last saved. Images and text in the reader's
/// language are stored apart from the item, so they are looked at themselves.
/// What the user did with it (watched, favorite) doesn't count, as in Jellyfin.
fn item_etag(media: &db::Media, item: &BaseItemDto) -> uuid::Uuid {
    // Live TV rows are stamped at every guide refresh, changed or not.
    let saved_at = (!media
        .kind
        .is_live_tv())
    .then_some(media.updated_at);
    let content = format!(
        "{:?}",
        (
            saved_at,
            &item.name,
            &item.overview,
            &item.start_date,
            &item.end_date,
            &item.image_tags,
        )
    );
    uuid::Uuid::new_v5(&media.id, content.as_bytes())
}

#[remux_macros::query]
#[derive(Debug, Clone, Default)]
pub struct ItemLookupInfo {
    pub name: Option<String>,
    pub year: Option<i64>,
    pub provider_ids: Option<std::collections::HashMap<String, String>>,
}

#[remux_macros::query]
#[derive(Debug, Clone, Default)]
pub struct RemoteSearchQuery {
    pub search_info: Option<ItemLookupInfo>,
    pub item_id: Option<uuid::Uuid>,
    pub search_provider_name: Option<String>,
    pub include_disabled_providers: Option<bool>,
}

#[remux_macros::query]
#[derive(Debug, Clone, Default)]
pub struct ApplySearchResultRequest {
    pub name: Option<String>,
    pub provider_ids: Option<std::collections::HashMap<String, String>>,
    pub production_year: Option<i64>,
}

#[dto]
pub struct RemoteSearchResult {
    pub name: Option<String>,
    pub production_year: Option<i64>,
    pub image_url: Option<String>,
    pub search_provider_name: Option<String>,
    pub provider_ids: std::collections::HashMap<String, String>,
    pub overview: Option<String>,
    pub premiere_date: Option<String>,
}

#[dto]
pub struct RemoteSubtitleInfo {
    pub id: String,
    pub name: Option<String>,
    pub provider_name: Option<String>,
    #[serde(rename = "ThreeLetterISOLanguageName")]
    pub three_letter_iso_language_name: Option<String>,
    pub format: Option<String>,
    pub is_hash_match: Option<bool>,
    pub ai_translated: Option<bool>,
    pub machine_translated: Option<bool>,
    pub forced: Option<bool>,
    pub hearing_impaired: Option<bool>,
}

#[cfg(test)]
mod community_rating_tests {
    use super::*;

    fn media(
        kind: db::MediaKind,
        weighted: f64,
        tmdb: Option<(f64, u32)>,
    ) -> db::Media {
        db::Media {
            kind,
            rating_audience: Some(weighted),
            external_ratings: tmdb.map(|(score, votes)| db::ExternalRatings {
                tmdb: Some(db::Rating {
                    score,
                    vote_count: Some(votes),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn episodes_show_the_provider_score() {
        let episode = media(db::MediaKind::Episode, 6.57, Some((8.25, 22)));
        assert_eq!(community_rating(&episode), Some(8.25));
        assert_eq!(
            db_media_to_item(episode, false, &db::Translations::none())
                .community_rating,
            Some(8.3)
        );
    }

    #[test]
    fn other_kinds_keep_the_stored_rating() {
        let movie = media(db::MediaKind::Movie, 7.1, Some((8.0, 5)));
        assert_eq!(community_rating(&movie), Some(7.1));
    }

    #[test]
    fn episodes_without_a_provider_rating_keep_the_stored_one() {
        let episode = media(db::MediaKind::Episode, 7.0, None);
        assert_eq!(community_rating(&episode), Some(7.0));
    }

    #[test]
    fn unvoted_episodes_have_no_rating() {
        let episode = media(db::MediaKind::Episode, 6.5, Some((0.0, 0)));
        assert_eq!(community_rating(&episode), None);
    }
}

#[cfg(test)]
mod stream_row_tests {
    use super::*;

    /// Android TV fetches `GET /Items/{mediaSourceId}` when a version is
    /// picked and plays the source whose id equals the item's id. Without
    /// `MediaSources` on that response the external player shows "No playable
    /// items" and the built-in one has nothing to read.
    #[test]
    fn a_stream_row_carries_itself_as_its_only_media_source() {
        let row = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Stream,
            title: "1080p WEB-DL".into(),
            ..Default::default()
        };
        let mut media = row.clone();
        media.sources = Some(vec![row.clone()]);

        let item = db_media_to_item(media, false, &db::Translations::none());

        let sources = item
            .media_sources
            .expect("a Stream row must carry MediaSources");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, row.id);
    }

    #[test]
    fn hidden_sources_stay_hidden_for_a_stream_row() {
        let row = db::Media {
            kind: db::MediaKind::Stream,
            ..Default::default()
        };
        let mut media = row.clone();
        media.sources = Some(vec![row]);

        assert!(
            db_media_to_item(media, true, &db::Translations::none())
                .media_sources
                .is_none()
        );
    }
}

#[cfg(test)]
mod program_length_tests {
    use super::*;

    /// Some guides list programmes that end when they start.
    #[test]
    fn a_programme_that_ends_when_it_starts_has_length_0() {
        let start = chrono::NaiveDate::from_ymd_opt(2026, 12, 29)
            .unwrap()
            .and_hms_opt(20, 0, 0)
            .unwrap();
        for (minutes, ticks) in [(30, 18_000_000_000), (0, 0), (-5, 0)] {
            let media = db::Media {
                kind: db::MediaKind::TvProgram,
                live_start: Some(start),
                live_end: Some(start + chrono::Duration::minutes(minutes)),
                ..Default::default()
            };
            let item = db_media_to_item(media, false, &db::Translations::none());
            assert_eq!(item.run_time_ticks, Some(ticks), "{minutes} minutes");
        }
    }
}

#[cfg(test)]
mod program_genre_tests {
    use super::*;

    #[test]
    fn a_programmes_guide_categories_are_its_genres_not_its_tags() {
        let media = db::Media {
            kind: db::MediaKind::TvProgram,
            title: "Runar - Kolstad".into(),
            tags: vec![
                "Live".into(),
                format!("{}Handball", crate::iptv::GENRE_TAG),
                format!("{}Sports", crate::iptv::GENRE_TAG),
                format!("{}Matchday 1", crate::iptv::SUB_TITLE_TAG),
            ],
            ..Default::default()
        };
        let item = db_media_to_item(media, false, &db::Translations::none());
        assert_eq!(item.genres, vec!["Handball", "Sports"]);
        assert_eq!(item.tags, vec!["Live"]);
        assert_eq!(
            item.episode_title
                .as_deref(),
            Some("Matchday 1")
        );
        assert_eq!(item.is_live, Some(true));
    }
}

#[cfg(test)]
mod channel_tag_tests {
    use super::*;

    #[test]
    fn an_items_etag_changes_with_its_metadata_and_images_only() {
        let etag = |media: &db::Media| {
            db_media_to_item(media.clone(), false, &db::Translations::none())
                .etag
                .unwrap()
        };
        let now = chrono::Utc::now().naive_utc();
        let mut movie = db::Media {
            title: "Heat".into(),
            kind: db::MediaKind::Movie,
            updated_at: now,
            ..Default::default()
        };
        movie.set_image(
            db::ImageKind::Primary,
            "https://example.com/poster.jpg".into(),
        );
        let first = etag(&movie);
        assert_eq!(etag(&movie), first);
        let mut watched = movie.clone();
        watched.user_state = Some(db::UserMediaState {
            play_count: 1,
            ..Default::default()
        });
        assert_eq!(etag(&watched), first);

        let changes: [fn(&mut db::Media); 4] = [
            |m| m.updated_at += chrono::TimeDelta::seconds(1),
            |m| m.title = "Hitte".into(),
            |m| {
                m.images
                    .primary[0]
                    .id = uuid::Uuid::new_v4()
            },
            // The picture can be another one from now on, see `MediaImage::tag`.
            |m| {
                m.images
                    .primary[0]
                    .valid_days = Some(1)
            },
        ];
        for (n, change) in changes
            .iter()
            .enumerate()
        {
            let mut changed = movie.clone();
            change(&mut changed);
            assert_ne!(etag(&changed), first, "change {n}");
        }

        let mut channel = db::Media {
            title: "News".into(),
            kind: db::MediaKind::TvChannel,
            updated_at: now,
            ..Default::default()
        };
        let first = etag(&channel);
        channel.updated_at += chrono::TimeDelta::hours(1);
        assert_eq!(etag(&channel), first, "a guide refresh");
    }

    fn channel(group: Option<&str>, tags: &[&str]) -> db::Media {
        db::Media {
            kind: db::MediaKind::TvChannel,
            title: "News 24".into(),
            tags: tags
                .iter()
                .map(|t| t.to_string())
                .collect(),
            external_ids: db::ExternalIds {
                iptv_group: group.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn tags(media: db::Media) -> Vec<String> {
        db_media_to_item(media, false, &db::Translations::none()).tags
    }

    #[test]
    fn a_channel_carries_its_iptv_group_as_a_tag() {
        assert_eq!(tags(channel(Some("News"), &[])), vec!["News"]);
    }

    #[test]
    fn the_group_is_added_once_next_to_existing_tags() {
        assert_eq!(tags(channel(Some("News"), &["HD"])), vec!["HD", "News"]);
        assert_eq!(tags(channel(Some("News"), &["News"])), vec!["News"]);
        assert_eq!(tags(channel(Some("News"), &["news"])), vec!["news"]);
    }

    #[test]
    fn a_channel_without_a_group_gets_no_tag() {
        assert!(tags(channel(None, &[])).is_empty());
        assert!(tags(channel(Some(""), &[])).is_empty());
    }

    #[test]
    fn other_kinds_do_not_get_the_group_tag() {
        let mut movie = channel(Some("News"), &[]);
        movie.kind = db::MediaKind::Movie;
        assert!(tags(movie).is_empty());
    }
}

#[cfg(test)]
mod programme_mark_tests {
    use super::*;

    fn programme(tags: &[&str]) -> BaseItemDto {
        let media = db::Media {
            kind: db::MediaKind::TvProgram,
            title: "Home - Away".into(),
            tags: tags
                .iter()
                .map(|t| t.to_string())
                .collect(),
            ..Default::default()
        };
        db_media_to_item(media, false, &db::Translations::none())
    }

    #[test]
    fn a_programme_sends_its_guides_marks_as_jellyfin_does() {
        let replay = programme(&["Repeat"]);
        assert_eq!(
            (replay.is_repeat, replay.is_live, replay.is_premiere),
            (Some(true), None, None)
        );
        let live = programme(&["Live", "Premiere"]);
        assert_eq!(
            (live.is_repeat, live.is_live, live.is_premiere),
            (None, Some(true), Some(true))
        );
        let unmarked = programme(&[]);
        assert_eq!(
            (unmarked.is_repeat, unmarked.is_live, unmarked.is_premiere),
            (None, None, None)
        );
    }

    #[test]
    fn a_film_tagged_live_is_no_live_programme() {
        let media = db::Media {
            kind: db::MediaKind::Movie,
            title: "Live".into(),
            tags: vec!["Live".into()],
            ..Default::default()
        };
        let item = db_media_to_item(media, false, &db::Translations::none());
        assert_eq!(item.is_live, None);
    }

    #[test]
    fn a_programme_with_an_episode_number_is_a_series() {
        let media = db::Media {
            kind: db::MediaKind::TvProgram,
            title: "A Drama".into(),
            parent_idx: Some(2),
            idx: Some(5),
            ..Default::default()
        };
        let item = db_media_to_item(media, false, &db::Translations::none());
        assert_eq!(
            (item.parent_index_number, item.index_number, item.is_series),
            (Some(2), Some(5), Some(true))
        );
        assert_eq!(programme(&[]).is_series, None);
    }

    /// An episode title makes a programme a series, except a movie, which
    /// gets neither.
    #[test]
    fn a_programme_with_a_sub_title_is_a_series() {
        for (program_kind, title, is_series) in [
            (None, Some("Everton - Manchester City"), Some(true)),
            (Some(db::ProgramKind::Movie), None, None),
        ] {
            let media = db::Media {
                kind: db::MediaKind::TvProgram,
                title: "Premier League".into(),
                program_kind,
                tags: vec![format!(
                    "{}Everton - Manchester City",
                    crate::iptv::SUB_TITLE_TAG
                )],
                ..Default::default()
            };
            let item = db_media_to_item(media, false, &db::Translations::none());
            assert_eq!(
                (
                    item.episode_title
                        .as_deref(),
                    item.is_series
                ),
                (title, is_series)
            );
        }
    }
}

#[cfg(test)]
mod stremio_release_info_year_tests {
    use super::*;

    #[test]
    fn stremio_release_info_year_sets_production_year_without_fake_premiere_date() {
        let meta: remux_sdks::stremio::Meta =
            serde_json::from_value(serde_json::json!({
                "id": "tt1234567",
                "type": "movie",
                "name": "Year Only Film",
                "releaseInfo": "2022"
            }))
            .unwrap();
        let media = db::Media::try_from(meta).unwrap();
        let item = db_media_to_item(media, false, &db::Translations::none());
        assert_eq!(item.production_year, Some(2022));
        assert_eq!(item.premiere_date, None);

        let junk_meta: remux_sdks::stremio::Meta =
            serde_json::from_value(serde_json::json!({
                "id": "tt7654321",
                "type": "movie",
                "name": "TBA Film",
                "releaseInfo": "TBA"
            }))
            .unwrap();
        let junk_media = db::Media::try_from(junk_meta).unwrap();
        let junk_item = db_media_to_item(junk_media, false, &db::Translations::none());
        assert_eq!(junk_item.production_year, None);
    }
}

#[cfg(test)]
mod api_parity_model_tests {
    use super::*;

    #[test]
    fn folder_played_true_when_unplayed_count_is_zero_without_row_user_state() {
        let season = db::Media {
            kind: db::MediaKind::Season,
            title: "Season 1".into(),
            unplayed_item_count: Some(0),
            played_percentage: Some(100.0),
            user_state: None,
            ..Default::default()
        };
        assert!(
            user_data_dto(&season).played,
            "Season with unplayed_item_count=0 and played_percentage=100.0 should report Played=true"
        );

        let series_with_zero_state = db::Media {
            kind: db::MediaKind::Series,
            title: "Series".into(),
            unplayed_item_count: Some(0),
            played_percentage: Some(100.0),
            user_state: Some(db::UserMediaState {
                play_count: 0,
                played_at: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            user_data_dto(&series_with_zero_state).played,
            "Series with unplayed_item_count=0 and played_percentage=100.0 should report Played=true even with unplayed row state"
        );
    }

    #[test]
    fn episode_populates_parent_logo_and_parent_primary_image_fields() {
        let series_id = uuid::Uuid::new_v4();
        let season_id = uuid::Uuid::new_v4();
        let logo_img_id = uuid::Uuid::new_v4();
        let series_primary_id = uuid::Uuid::new_v4();
        let season_primary_id = uuid::Uuid::new_v4();

        let mut series = db::Media {
            id: series_id,
            kind: db::MediaKind::Series,
            title: "Parent Show".into(),
            ..Default::default()
        };
        series
            .images
            .logo
            .push(db::MediaImage {
                id: logo_img_id,
                media_id: series_id,
                image_type: db::ImageKind::Logo.to_string(),
                image_index: 0,
                path: "logo.png".into(),
                width: None,
                height: None,
                ..Default::default()
            });
        series
            .images
            .primary
            .push(db::MediaImage {
                id: series_primary_id,
                media_id: series_id,
                image_type: db::ImageKind::Primary.to_string(),
                image_index: 0,
                path: "series-primary.png".into(),
                width: None,
                height: None,
                ..Default::default()
            });

        let mut season = db::Media {
            id: season_id,
            kind: db::MediaKind::Season,
            title: "Season 1".into(),
            parent_id: Some(series_id),
            grandparent_id: Some(series_id),
            ..Default::default()
        };
        season
            .images
            .primary
            .push(db::MediaImage {
                id: season_primary_id,
                media_id: season_id,
                image_type: db::ImageKind::Primary.to_string(),
                image_index: 0,
                path: "season-primary.png".into(),
                width: None,
                height: None,
                ..Default::default()
            });

        let episode = db::Media {
            kind: db::MediaKind::Episode,
            title: "Episode 1".into(),
            parent_id: Some(season_id),
            grandparent_id: Some(series_id),
            parent: Some(std::sync::Arc::new(season)),
            grandparent: Some(std::sync::Arc::new(series)),
            ..Default::default()
        };

        let item = db_media_to_item(episode, false, &db::Translations::none());
        assert_eq!(item.parent_logo_item_id, Some(series_id));
        assert_eq!(
            item.parent_logo_image_tag
                .as_deref(),
            Some(
                logo_img_id
                    .to_string()
                    .as_str()
            )
        );
        assert_eq!(item.parent_primary_image_item_id, Some(season_id));
        assert_eq!(
            item.parent_primary_image_tag
                .as_deref(),
            Some(
                season_primary_id
                    .to_string()
                    .as_str()
            )
        );
    }
}
