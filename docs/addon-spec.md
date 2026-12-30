# Remux addons

An addon is a small web service that Remux talks to. Remux supports two existing specs and
adds one thing of its own:

- **Video**: [Stremio addons](https://github.com/Stremio/stremio-addon-sdk/blob/master/docs/protocol.md)
- **Music**: [Eclipse addons](https://eclipsemusic.app/docs)
- **Custom endpoints**: an addon can add its own API to Remux (section 3)

[examples/addon](../examples/addon) has a small addon to test with and to start from.

An addon for Remux is still a normal Stremio or Eclipse addon and works in other apps too.
Remux ignores fields it doesn't know, and addons should do the same.

## 1. Stremio

### Resources

| Resource | Supported | Notes |
|---|---|---|
| `catalog` | Yes | With `skip` for more pages, `search`, and `date` for a TV guide. `genre` isn't used |
| `meta` | Yes | Films, series and their episodes |
| `stream` | Yes | See below |
| `subtitles` | Yes | With `videoHash`, `videoSize` and `filename` |
| `player` | Yes | Off until switched on. A seek isn't sent |
| `library` | Yes | Off until switched on. The library is the user's watchlist |
| `addon_catalog` | No | |

Types: `movie`, `series`, `tv`, and an addon's own types such as `anime`. `idPrefixes` are
followed.

### Streams

| Field | Supported | Notes |
|---|---|---|
| `url` | Yes | |
| `infoHash`, `fileIdx`, `sources` | Yes | |
| `ytId`, `externalUrl`, `nzbUrl` | No | A stream with only one of these is left out |
| `behaviorHints.bingeGroup` | Yes | |
| `behaviorHints.filename`, `videoSize`, `videoHash` | Yes | |
| `behaviorHints.proxyHeaders` | Yes | |
| `behaviorHints.notWebReady` | Yes | |

Remux also reads these, which aren't in Stremio's spec:

- `streamData` from AIOStreams: service, cached or not, languages, indexer and size
- `behaviorHints.cached`, for other addons that know whether a stream is cached
- `behaviorHints.epgProvider` in the manifest, for addons with a TV guide

### Manifest

`configurable`, `configurationRequired` and `config` aren't used. An addon's settings go in its
address, and the button next to that address opens the addon's own `/configure` page.

## 2. Eclipse

| | Supported | Notes |
|---|---|---|
| `search` | Yes | To find the song that is played |
| `stream` | Yes | `url` and `quality` |
| `isrc`, `resolve` | No | |
| `catalog`, albums, artists, playlists | No | |
| `settings`, `notifications` | No | |

## 3. Custom endpoints

An addon can add its own endpoints to Remux. Remux passes the requests on and tells the addon
who is calling. It doesn't need to know what the endpoints do.

### Manifest

```json
{
  "id": "com.example.demo",
  "name": "Demo",
  "version": "1.0.0",
  "resources": [],
  "types": [],
  "catalogs": [],
  "remux": { "api": true }
}
```

This works in a Stremio and in an Eclipse manifest. Custom endpoints are off until an admin
switches them on for the addon.

### Address

```
/remux/addons/{manifest id}/{path}   →   {addon address}/api/{path}
```

- The manifest id is the `id` in the manifest. It is the same on every server, so an addon
  shouldn't change it.
- The addon address is the manifest's address without `/manifest.json`.
- `GET`, `POST`, `PUT`, `PATCH` and `DELETE` work. The path is passed on as it was sent,
  without a `/` at the end.
- A user reaches the addons they have. If two of those have the same id, the first one on the
  Addons page answers. Without a sign-in, global addons come first.

### Who is calling

| Who calls | What the addon gets |
|---|---|
| A user | `userId` with their id, and their sign-in |
| A user, with someone else's `userId` | Nothing: Remux answers 403 |
| An admin or API key, with any user's `userId` | That `userId`, and the caller's own sign-in |
| Nobody signed in | No `userId` and no sign-in |
| Someone whose sign-in has ended | Nothing: Remux answers 401 |

**Without a sign-in, the addon decides.** It has to answer 401 or 403 itself for anything that
isn't meant for everyone.

The sign-in is always in this header, however the app sent it:

```
Authorization: MediaBrowser Client="Wholphin", Device="Living%20room", DeviceId="…", Version="1.0", Token="…"
```

The addon can use that header as it is to call Remux as that user, playback included. **It can do
everything that user can, so treat it like a password**: don't store it, and don't log it.

`userId`, `user_id`, `api_key` and `ApiKey` in the query are for Remux, so an addon can't use
those names for something else. An `Authorization` header of another kind, such as `Bearer`, is
passed on when nobody is signed in to Remux.

### Only Remux should reach the addon

Remux doesn't sign its requests. Anyone who can reach the addon directly can send any `userId`,
so keeping others out is up to the addon:

- put a long, random part in its address, such as `https://my-addon.com/k3J9xQ…/manifest.json`,
  and refuse requests without it, or
- don't be reachable from outside, for example in the same Docker network as Remux.

Remux shows the address only to admins and keeps it out of errors. A redirect to the addon's own
endpoints goes through Remux. A redirect to anything else at its address gives an error.

### Limits

An answer can take 30 seconds. A request and an answer can each be 10 MB. WebSockets aren't
supported.

## 4. Calling Remux from an addon

With the sign-in of a request, an addon can call Remux as the user who is calling. For anything
else, such as work in the background, it needs a key from the API Keys page:

- **An API key can do everything an admin can.** Only give one to an addon you trust.
- Many endpoints take a `userId` to work with another user's data, such as lists, Next Up,
  favourites and watched marks.
- Playback started or reported with a key counts for an admin account, whatever the `userId`.

Pass `X-Forwarded-For` on when calling Remux as a user. Otherwise the user's device gets the
addon's IP address in the dashboard.

## 5. Later

- Lyrics and skip segments from addons
- Keys with limited rights
- A place for buttons on the login pages, for addons that sign users in
- Addons that Remux runs itself, without a separate server
