//! Keys of the shared in-memory store (`AppContext::store`), one function per
//! kind of entry, so a key is spelled the same where it's written and where
//! it's read, and two kinds of entry can't end up sharing a key.

use uuid::Uuid;

use crate::ids::{StreamGroupId, UserId};

/// A Quick Connect request, by its secret.
pub fn quick_connect(secret: &str) -> String {
    format!("qc:{secret}")
}

/// The secret a Quick Connect code belongs to.
pub fn quick_connect_code(code: &str) -> String {
    format!("qc:code:{code}")
}

/// The stream PlaybackInfo picked for an item on a device.
pub fn device_stream(item_id: Uuid, device_id: &str) -> String {
    format!("pstream:{item_id}:{device_id}")
}

/// The release PlaybackInfo last gave a device for an item, however the client
/// asked: by the item (auto-play), a stream group or a release.
pub fn device_release(item_id: Uuid, device_id: &str) -> String {
    format!("prelease:{item_id}:{device_id}")
}

/// The add-on binge group a user was last given an episode of a series from.
pub fn series_binge_group(user_id: Uuid, series_id: Uuid) -> String {
    format!("release:series:{user_id}:{series_id}")
}

/// The torrent info hash a user was last given an episode of a season from.
pub fn season_release(user_id: Uuid, season_id: Uuid) -> String {
    format!("release:season:{user_id}:{season_id}")
}

/// The audio and subtitle tracks a play session was advertised.
pub fn play_session_tracks(play_session_id: &str) -> String {
    format!("ptracks:{play_session_id}")
}

/// The item a user last saw a stream group under.
pub fn group_item(user_id: UserId, group_id: StreamGroupId) -> String {
    format!("gitem:{user_id}:{group_id}")
}

/// The downloaded subtitles a device was last shown, by index. `shown_id` is
/// the id the app knows the item or source by.
pub fn listed_downloads(device_id: &str, shown_id: Uuid) -> String {
    format!("dlsubs:{device_id}:{shown_id}")
}

/// The stream a device's last PlaybackInfo for a title offered first, whether
/// the user picked it or not.
pub fn last_offered_stream(device_id: &str, title: Uuid) -> String {
    format!("lastoffer:{device_id}:{title}")
}

/// The downloaded subtitles a device's last PlaybackInfo listed on a source, in
/// order: what the indexes after them were counted with.
pub fn advertised_downloads(device_id: &str, item_id: Uuid, source_id: Uuid) -> String {
    format!("dladv:{device_id}:{item_id}:{source_id}")
}

/// A subtitle found through remote search, by its id.
pub fn remote_subtitle(id: &str) -> String {
    format!("subtitle:{id}")
}

/// The stream a device was given for one of an item's sources, when the
/// client sends no PlaySessionId.
pub fn device_selected_stream(
    device_id: &str,
    item_id: Uuid,
    source_id: Uuid,
) -> String {
    format!("pstream:device:{device_id}:{item_id}:{source_id}")
}

/// The stream a play session was given for one of its sources.
pub fn session_selected_stream(play_session_id: &str, source_id: Uuid) -> String {
    format!("pstream:psid:{play_session_id}:{source_id}")
}

/// The release a request without PlaybackInfo was given for an item, keyed by
/// the release first in line.
pub fn walked_stream(item_id: Uuid, head_id: Uuid) -> String {
    format!("pstream:walk:{item_id}:{head_id}")
}
