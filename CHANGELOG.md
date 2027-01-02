# [0.46.0](https://github.com/lostb1t/remux/compare/v0.45.0...v0.46.0) (2027-01-02)


### Bug Fixes

* **api:** accept comma-separated and unknown Filters values in item lists (fixes [#1057](https://github.com/lostb1t/remux/issues/1057)) ([9436366](https://github.com/lostb1t/remux/commit/94363669d1d9ee95d8bb08400c91e564b1869f05))
* **api:** let an item's Etag change with its metadata and images ([#1110](https://github.com/lostb1t/remux/issues/1110)) ([bd581a4](https://github.com/lostb1t/remux/commit/bd581a4f7f7435c531799c6ce2b595f3e31e1453))
* **api:** send session and activity log user ids without dashes ([#1090](https://github.com/lostb1t/remux/issues/1090)) ([e065749](https://github.com/lostb1t/remux/commit/e065749dc205df2cbbacd701588bb7eaa1b5569b))
* **collections:** keep the order of manual and catalog collections in every app ([#1046](https://github.com/lostb1t/remux/issues/1046)) ([236c0c3](https://github.com/lostb1t/remux/commit/236c0c34a720e8d1b37dc0bc547f23471e78af85))
* **collections:** match cover to collection sort ([#1047](https://github.com/lostb1t/remux/issues/1047)) ([18415fc](https://github.com/lostb1t/remux/commit/18415fc1fb465dd12fe196c637d3100b1a9ad90c))
* **collections:** show a catalog's collection in the catalog's order on the home page ([a82fad8](https://github.com/lostb1t/remux/commit/a82fad82d9cd14193fe1938a4d27e593a8241bbd))
* **devices:** show the IP of clients that connect without a proxy ([862bf8b](https://github.com/lostb1t/remux/commit/862bf8bc50ec7280d75b3e6daf8b6314fda5cd7d))
* **eclipse:** play the right song, and don't fail on incomplete search results ([050dc94](https://github.com/lostb1t/remux/commit/050dc942de46b1f9b2997ad4e07aecbdc833fc01))
* **images:** ask TMDB for the PNG of an SVG logo from any addon ([#1098](https://github.com/lostb1t/remux/issues/1098)) ([b757281](https://github.com/lostb1t/remux/commit/b757281ccfb465c49af5ec47396abba5aa078240)), closes [#719](https://github.com/lostb1t/remux/issues/719) [#719](https://github.com/lostb1t/remux/issues/719)
* **images:** let apps load a poster again when its provider changes it ([#1109](https://github.com/lostb1t/remux/issues/1109)) ([c65ebef](https://github.com/lostb1t/remux/commit/c65ebef2f1e3dafd98b9fcddccd42da38c832003))
* **intro:** send the media source of an intro ([#1053](https://github.com/lostb1t/remux/issues/1053)) ([abda035](https://github.com/lostb1t/remux/commit/abda035702522bd86640c61f31b0711fa97dd977))
* **iptv:** keep channel favourites when the provider changes its stream links ([#1054](https://github.com/lostb1t/remux/issues/1054)) ([09b0833](https://github.com/lostb1t/remux/commit/09b0833cf4b99461aefe57cfdc9ea00ce319797b)), closes [#1034](https://github.com/lostb1t/remux/issues/1034)
* **iptv:** read series lists with two date names ([#1086](https://github.com/lostb1t/remux/issues/1086)) ([16a242c](https://github.com/lostb1t/remux/commit/16a242c56e3d471c91085d7c0b4e877d87906604))
* **jellyfin:** keep importing watch history after a short page (fixes [#1069](https://github.com/lostb1t/remux/issues/1069)) ([b374f85](https://github.com/lostb1t/remux/commit/b374f85ee15b338b6598d6f1cc1527d05705ef0b))
* **livetv:** name recordings by the guide's second line ([27ede91](https://github.com/lostb1t/remux/commit/27ede91d61e4dab7b14dc62196291936f9d6917d))
* **livetv:** send length 0 for an empty guide slot ([#1081](https://github.com/lostb1t/remux/issues/1081)) ([a45ff6d](https://github.com/lostb1t/remux/commit/a45ff6d77ed2f7c1a588bd09ee0a8bf5ac58d6b9))
* **metadata:** merge duplicate titles that share cast, watch state or seasons (fixes [#1067](https://github.com/lostb1t/remux/issues/1067)) ([b141bf9](https://github.com/lostb1t/remux/commit/b141bf9f996f4b7b07c73d0b8e0edf800915bea2))
* **metadata:** stop listing an episode twice when addons number it differently ([#1091](https://github.com/lostb1t/remux/issues/1091)) ([71f7867](https://github.com/lostb1t/remux/commit/71f7867fd2ea49c11cd8c2e785d0d1b3ce00e9d1))
* **opendal:** read a song's title, track and disc from its whole path ([#1078](https://github.com/lostb1t/remux/issues/1078)) ([a3c4f30](https://github.com/lostb1t/remux/commit/a3c4f30eabf1f5d4952cc3f347f4473496f344f2)), closes [#1070](https://github.com/lostb1t/remux/issues/1070) [#1070](https://github.com/lostb1t/remux/issues/1070)
* **opendal:** read what a file name leaves out from its folders ([#1049](https://github.com/lostb1t/remux/issues/1049)) ([f085f54](https://github.com/lostb1t/remux/commit/f085f5434e4b6d7ff7ddfaf37d422a22ec0db845))
* **opendal:** update hunch to 2.12.0 and leave out trailers ([#1061](https://github.com/lostb1t/remux/issues/1061)) ([bc4430d](https://github.com/lostb1t/remux/commit/bc4430d0c408a33bc804188792bc435a5afc6a44))
* **opendal:** update hunch to 2.16.1 and pass it the kind of file ([#1064](https://github.com/lostb1t/remux/issues/1064)) ([e62af07](https://github.com/lostb1t/remux/commit/e62af073340ac07cac800c3d3d716e7a55587d68)), closes [#1052](https://github.com/lostb1t/remux/issues/1052) [#1070](https://github.com/lostb1t/remux/issues/1070)
* **playback:** end the session a switch replaces ([#1087](https://github.com/lostb1t/remux/issues/1087)) ([7530e40](https://github.com/lostb1t/remux/commit/7530e403031cc894052f787cb2561d9708db8184))
* **playback:** follow a progress report of a session Remux doesn't know ([8f59c3a](https://github.com/lostb1t/remux/commit/8f59c3a37b7fd6d991acb9e4206ceac0910913d7))
* **playback:** group only films and episodes ([#1084](https://github.com/lostb1t/remux/issues/1084)) ([558f428](https://github.com/lostb1t/remux/commit/558f42878424fcb2e86d6ac8822279597826fb3c))
* **playback:** play the listed version in apps that request the stream without a token ([#1059](https://github.com/lostb1t/remux/issues/1059)) ([a726c42](https://github.com/lostb1t/remux/commit/a726c42a5837831a09f3b3b59d003f38277a4bd2)), closes [#1058](https://github.com/lostb1t/remux/issues/1058)
* **playlists:** show what you have watched and hide what your account may not see ([#1114](https://github.com/lostb1t/remux/issues/1114)) ([517fbfb](https://github.com/lostb1t/remux/commit/517fbfbbde7e61a13ee3beaa4896f72972ecd8df)), closes [#1112](https://github.com/lostb1t/remux/issues/1112)
* **sdk:** keep the library list readable when a server has a library type the app doesn't know ([#1060](https://github.com/lostb1t/remux/issues/1060)) ([9b143ca](https://github.com/lostb1t/remux/commit/9b143cae0b632ad2e7615ad0fb67a28cf4c4cb6c))
* **segments:** ignore IntroDb marks from a shorter cut (fixes [#1071](https://github.com/lostb1t/remux/issues/1071)) ([#1072](https://github.com/lostb1t/remux/issues/1072)) ([e0bce62](https://github.com/lostb1t/remux/commit/e0bce62960295e47c394a1f4dfb578240d59988e))
* **sessions:** leave empty fields out, as Jellyfin does ([#1097](https://github.com/lostb1t/remux/issues/1097)) ([d0b040a](https://github.com/lostb1t/remux/commit/d0b040a2cded2d2de18ec9a77b2edc3676e85cbc))
* **stream-groups:** give each group its own editions, named after the group ([9af24cd](https://github.com/lostb1t/remux/commit/9af24cd2f03fa3d218ec82681ce4da9948bebb08))
* **stream-groups:** keep a group in place when it only matches another cut ([#1111](https://github.com/lostb1t/remux/issues/1111)) ([a3243a2](https://github.com/lostb1t/remux/commit/a3243a25fc95d982044efbc16d891e388fa7d02d)), closes [#1104](https://github.com/lostb1t/remux/issues/1104)
* **stream-groups:** keep other cuts in place when no group matches them (fixes [#1104](https://github.com/lostb1t/remux/issues/1104)) ([8bcd0d5](https://github.com/lostb1t/remux/commit/8bcd0d559dcc235906796740718d141ac011088e))
* **stream-groups:** use groups only for movies and episodes ([05e6b41](https://github.com/lostb1t/remux/commit/05e6b41836625f5eef7452e8e48c64474d50b218))
* **stream:** mirror origin range support and bound the self-served fallback ([#1040](https://github.com/lostb1t/remux/issues/1040)) ([938e2c7](https://github.com/lostb1t/remux/commit/938e2c717816c438ab6c490fe8ea07d82b2a05fd)), closes [#655](https://github.com/lostb1t/remux/issues/655) [#655](https://github.com/lostb1t/remux/issues/655) [#655](https://github.com/lostb1t/remux/issues/655) [#1039](https://github.com/lostb1t/remux/issues/1039)
* **streams:** stop waiting for a slow addon before apps give up ([13592f2](https://github.com/lostb1t/remux/commit/13592f2b100c1a9b87e6b31516eb707c980c8d09))
* **subtitles:** keep downloaded subtitles so they load reliably on every play ([43d3a8a](https://github.com/lostb1t/remux/commit/43d3a8a32761f8e4b2cbbacad05be63c87079e03))
* **subtitles:** save picked subtitles ([#1065](https://github.com/lostb1t/remux/issues/1065)) ([1538cf2](https://github.com/lostb1t/remux/commit/1538cf21d9974918e67b120d8d60de249be1cd9d))
* **subtitles:** show external SRT subtitles in players that go by the announced format (fixes [#1030](https://github.com/lostb1t/remux/issues/1030)) ([#1055](https://github.com/lostb1t/remux/issues/1055)) ([4687429](https://github.com/lostb1t/remux/commit/468742963ac97be9e78453680476116ac27d87b7))
* **tmdb:** don't take a placeholder title's Stremio id from another season ([#1066](https://github.com/lostb1t/remux/issues/1066)) ([824650a](https://github.com/lostb1t/remux/commit/824650ad8f3a064d47c451dd6e7c3f9cc9f72101)), closes [#720](https://github.com/lostb1t/remux/issues/720) [#708](https://github.com/lostb1t/remux/issues/708)
* **torrent:** play an episode whose release has a sample ([de9bfbd](https://github.com/lostb1t/remux/commit/de9bfbd9d754f5ba635bb87c7e821e059ef1469e))
* **torrent:** search by series title and select episodes from season packs ([#1080](https://github.com/lostb1t/remux/issues/1080)) ([f2a2867](https://github.com/lostb1t/remux/commit/f2a2867b7d024a9e28dbae4504e4e9f21f6a1a0f)), closes [#367](https://github.com/lostb1t/remux/issues/367) [/github.com/lostb1t/remux/pull/367#issuecomment-7341666468](https://github.com//github.com/lostb1t/remux/pull/367/issues/issuecomment-7341666468) [#367](https://github.com/lostb1t/remux/issues/367)
* **torrent:** stop macOS freezing when a torrent starts playing (fixes [#1089](https://github.com/lostb1t/remux/issues/1089)) ([f6835c4](https://github.com/lostb1t/remux/commit/f6835c43f13e54f442723d5f0e904377c02c88ec))
* **trakt:** page watched movies and shows on import ([#1063](https://github.com/lostb1t/remux/issues/1063)) ([3a51de3](https://github.com/lostb1t/remux/commit/3a51de313a922ccc7e5f4b90e012089e1549705d))
* update hunch to 2.11.0 ([#1051](https://github.com/lostb1t/remux/issues/1051)) ([ae7e6c9](https://github.com/lostb1t/remux/commit/ae7e6c90ae89086d1ed295f73868db82d5839f6d))
* **users:** keep an administrator and a user's filters when permissions are saved ([#1101](https://github.com/lostb1t/remux/issues/1101)) ([147008c](https://github.com/lostb1t/remux/commit/147008c912abb1092b0414e462815fc767dd3033))
* **users:** refuse downloads for users who are not allowed to download ([#1056](https://github.com/lostb1t/remux/issues/1056)) ([a8be423](https://github.com/lostb1t/remux/commit/a8be423782411954e6424dbe265479295024a533))
* **watched:** keep a series' watched mark right, without counting specials ([#1074](https://github.com/lostb1t/remux/issues/1074)) ([65506af](https://github.com/lostb1t/remux/commit/65506afa7ac1a1e87951798143f172d3d97681ab)), closes [#1038](https://github.com/lostb1t/remux/issues/1038)
* **web:** let the Jellyfin Android app open Remux Web ([1bdcd72](https://github.com/lostb1t/remux/commit/1bdcd725f732fc0200c4fbec004721cb73438329))


### Features

* **addons:** tell Stremio addons what users watch (player and library) ([2594678](https://github.com/lostb1t/remux/commit/2594678f68c9778b3d821d8f07c01b113a1950bd))
* **api:** publish an OpenAPI description of the API ([#997](https://github.com/lostb1t/remux/issues/997)) ([ea03e67](https://github.com/lostb1t/remux/commit/ea03e67478b96aa94d7e7605abeb8274d3979806))
* **collections:** shuffle the first items of a collection's home row ([#1048](https://github.com/lostb1t/remux/issues/1048)) ([809b949](https://github.com/lostb1t/remux/commit/809b949b7f609122c5b52f334d24a54d142ecca9))
* **dashboard:** sortable devices, bulk actions and a fuller activity log (fixes [#1076](https://github.com/lostb1t/remux/issues/1076)) ([47c5857](https://github.com/lostb1t/remux/commit/47c58576e163c5065d2dda1ef69fca92f8fd0705))
* **iptv:** let an addon have several guides ([#1083](https://github.com/lostb1t/remux/issues/1083)) ([4eb6ccb](https://github.com/lostb1t/remux/commit/4eb6ccb25adc9657069c0fa8634815f127e229f7))
* **iptv:** send a guide sub-title as EpisodeTitle ([#1082](https://github.com/lostb1t/remux/issues/1082)) ([25d3d56](https://github.com/lostb1t/remux/commit/25d3d5672573605e846cd2fcb047474be030f23e)), closes [#1022](https://github.com/lostb1t/remux/issues/1022) [#1022](https://github.com/lostb1t/remux/issues/1022)
* **items:** send each source's rating with a single item ([#1107](https://github.com/lostb1t/remux/issues/1107)) ([d43f743](https://github.com/lostb1t/remux/commit/d43f7436b92cc5908b6f7ec8a2c7bb7d265515af)), closes [#1096](https://github.com/lostb1t/remux/issues/1096)
* **livetv:** record live TV programs and series ([#1042](https://github.com/lostb1t/remux/issues/1042)) ([185c040](https://github.com/lostb1t/remux/commit/185c0404d83fa3dc5f079e00c752303b2714be01))
* **livetv:** show recordings in their own library ([#1044](https://github.com/lostb1t/remux/issues/1044)) ([b6d1226](https://github.com/lostb1t/remux/commit/b6d1226ae31214a6bc69e54bad2b48426168385e))
* **opendal:** list unmatched local files with their Jellyfin NFO metadata ([#1041](https://github.com/lostb1t/remux/issues/1041)) ([7e7e338](https://github.com/lostb1t/remux/commit/7e7e33838188eff8120e8d5597ec3500775696a7)), closes [#1037](https://github.com/lostb1t/remux/issues/1037)
* **opendal:** log why a scan leaves a file out ([#1105](https://github.com/lostb1t/remux/issues/1105)) ([8e60138](https://github.com/lostb1t/remux/commit/8e60138683912f0c820f22102e80b9d06336dfe3)), closes [#1079](https://github.com/lostb1t/remux/issues/1079) [#1052](https://github.com/lostb1t/remux/issues/1052)
* **opendal:** read title, track and disc from a song's tags ([#1106](https://github.com/lostb1t/remux/issues/1106)) ([497f852](https://github.com/lostb1t/remux/commit/497f852df7aab0edab68532192b06554812ee540)), closes [#1070](https://github.com/lostb1t/remux/issues/1070) [#1078](https://github.com/lostb1t/remux/issues/1078)
* **segments:** add TheIntroDB ([#1068](https://github.com/lostb1t/remux/issues/1068)) ([61e7cf2](https://github.com/lostb1t/remux/commit/61e7cf247cadb8137847d0ef103e3ba3b5c9f5d1))
* show seek previews for films and episodes ([#1095](https://github.com/lostb1t/remux/issues/1095)) ([37d77ab](https://github.com/lostb1t/remux/commit/37d77ab8dc17758488e81c4609dbc2694a8f2839))
* **shows:** suggest the next episode of a rewatch in Next Up (fixes [#1075](https://github.com/lostb1t/remux/issues/1075)) ([2b27cb2](https://github.com/lostb1t/remux/commit/2b27cb2d3f8a53eb2e59404eca6d3131bd8b9a81))
* **stream-groups:** keep a film's cuts apart ([#1073](https://github.com/lostb1t/remux/issues/1073)) ([f86082e](https://github.com/lostb1t/remux/commit/f86082ebcb266c80289e1de31317e979c9d9b93b)), closes [#1021](https://github.com/lostb1t/remux/issues/1021) [#1045](https://github.com/lostb1t/remux/issues/1045)
* **subtitles:** forward videoHash and cache local OpenSubtitles hash ([#995](https://github.com/lostb1t/remux/issues/995)) ([a6d11f3](https://github.com/lostb1t/remux/commit/a6d11f3e017c2e600a6862a47d0779c1fb34ee87))
* **tmdb:** show long anime runs in the seasons they aired in ([#1027](https://github.com/lostb1t/remux/issues/1027)) ([c87cf92](https://github.com/lostb1t/remux/commit/c87cf9283332a0eb8af9b5ac5ad1ebda3b2dd262)), closes [#1026](https://github.com/lostb1t/remux/issues/1026) [#720](https://github.com/lostb1t/remux/issues/720) [#1026](https://github.com/lostb1t/remux/issues/1026) [#735](https://github.com/lostb1t/remux/issues/735) [#733](https://github.com/lostb1t/remux/issues/733) [#720](https://github.com/lostb1t/remux/issues/720) [#735](https://github.com/lostb1t/remux/issues/735)


### Performance Improvements

* **images:** keep channel logos on disk ([#1085](https://github.com/lostb1t/remux/issues/1085)) ([d6c0a42](https://github.com/lostb1t/remux/commit/d6c0a42510c3e051c1575b0874d1a4c8b911d2bc)), closes [#988](https://github.com/lostb1t/remux/issues/988)
* **playback:** warm up the next episode ([#1008](https://github.com/lostb1t/remux/issues/1008)) ([cb2bea4](https://github.com/lostb1t/remux/commit/cb2bea4938cd61b65f13c00cdd7899ee3fe82ee5)), closes [#949](https://github.com/lostb1t/remux/issues/949)
* **server:** compress listings and web pages ([#1093](https://github.com/lostb1t/remux/issues/1093)) ([5b48d7b](https://github.com/lostb1t/remux/commit/5b48d7b5503a436162f1acf38df1ff37cd976f64))
* **stream:** prefetch the Matroska Cues ([#1011](https://github.com/lostb1t/remux/issues/1011)) ([6fc7a39](https://github.com/lostb1t/remux/commit/6fc7a399803356227964741d1ac9e6bac5e1a2b9)), closes [#1006](https://github.com/lostb1t/remux/issues/1006) [#1006](https://github.com/lostb1t/remux/issues/1006) [#1005](https://github.com/lostb1t/remux/issues/1005) [#1005](https://github.com/lostb1t/remux/issues/1005) [#1006](https://github.com/lostb1t/remux/issues/1006)

# [0.45.0](https://github.com/lostb1t/remux/compare/v0.44.0...v0.45.0) (2026-12-21)


### Bug Fixes

* **addons:** don't reuse a failed stream fetch as if it were an answer ([#984](https://github.com/lostb1t/remux/issues/984)) ([a359006](https://github.com/lostb1t/remux/commit/a359006b788a7dbcb3a477e0d9f84dc43819ee06)), closes [#851](https://github.com/lostb1t/remux/issues/851) [#902](https://github.com/lostb1t/remux/issues/902)
* **api:** dedicated Jellyfin query structs for latest, resume, shows, and playlists (fixes [#188](https://github.com/lostb1t/remux/issues/188)) ([#989](https://github.com/lostb1t/remux/issues/989)) ([155c077](https://github.com/lostb1t/remux/commit/155c07723a54bacfa2746c68a1585ffbe6d3ba26))
* **api:** match Jellyfin IsAVC casing, parent image tags, and folder Played status ([#994](https://github.com/lostb1t/remux/issues/994)) ([54f0e49](https://github.com/lostb1t/remux/commit/54f0e4990d27d4723b94c0b97cb47563aa14126c))
* **api:** order TV /Items/Latest by DateLastContentAdded ([#1015](https://github.com/lostb1t/remux/issues/1015)) ([327619b](https://github.com/lostb1t/remux/commit/327619bba7bccb74b87fbcae95b7a5166f4fa7b3)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **auth:** return 403 Forbidden for authenticated non-admin requests to AdminSession routes ([#990](https://github.com/lostb1t/remux/issues/990)) ([07eb73e](https://github.com/lostb1t/remux/commit/07eb73e980728a6b0706d87f6144f30f3d1713cc))
* **auth:** return 403 Forbidden when a disabled user attempts to sign in ([#1014](https://github.com/lostb1t/remux/issues/1014)) ([b425e90](https://github.com/lostb1t/remux/commit/b425e9002a1379a4a59c2135ea2da46bc7c60d23)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **dashboard:** show links in field hints as links ([#1025](https://github.com/lostb1t/remux/issues/1025)) ([17849ec](https://github.com/lostb1t/remux/commit/17849ec7e9f96493719ba68358ac5d307afed5b5))
* **db:** order actors before crew when loading item People (refs [#952](https://github.com/lostb1t/remux/issues/952)) ([#1002](https://github.com/lostb1t/remux/issues/1002)) ([d97d57a](https://github.com/lostb1t/remux/commit/d97d57aae3ed87eb25a9a0b7cf515b504d65837c))
* **db:** restore the released latest-added migration and drop its unused indexes in a new one ([a89f2f0](https://github.com/lostb1t/remux/commit/a89f2f08125aa71509dcb20295e749cae18a66f0))
* **images:** rotate remote image IDs on explicit and full metadata refreshes (fixes [#455](https://github.com/lostb1t/remux/issues/455)) ([#988](https://github.com/lostb1t/remux/issues/988)) ([d999b2b](https://github.com/lostb1t/remux/commit/d999b2bc005f2fab541a85c8d159f9349fc35dfe))
* **iptv:** name the add-ons IPTV (M3U) and IPTV (Xtream) ([4ecb820](https://github.com/lostb1t/remux/commit/4ecb820c8ea9a02f4aa661db7c7e094c4623ac11))
* **iptv:** treat a refused playlist or channel list as an error ([efed749](https://github.com/lostb1t/remux/commit/efed74925904d1e311ef8819b2befc0a230a31ca))
* **playback:** bound GOP and flush packets on progressive MP4 transcodes ([#978](https://github.com/lostb1t/remux/issues/978)) ([a30fabe](https://github.com/lostb1t/remux/commit/a30fabe3448a64547102a520c17965e09cadc928))
* **playback:** fall back in the order the sources are ranked ([e34db6f](https://github.com/lostb1t/remux/commit/e34db6fdd4a2e1cc245a78ce43f2c3920cdc5d74))
* **playback:** handle uncached debrid streams without HTTP 500 (fixes [#647](https://github.com/lostb1t/remux/issues/647)) ([#986](https://github.com/lostb1t/remux/issues/986)) ([b6da702](https://github.com/lostb1t/remux/commit/b6da70253e36c89142d89645a8438b65510ae1fc))
* **playback:** keep the client's transcoding profile order ([#1028](https://github.com/lostb1t/remux/issues/1028)) ([48724bc](https://github.com/lostb1t/remux/commit/48724bcba9717ffe3da3530b4435d924529473d5))
* **playback:** mark item played when stopped in outro (fixes [#619](https://github.com/lostb1t/remux/issues/619)) ([#1012](https://github.com/lostb1t/remux/issues/1012)) ([22f5406](https://github.com/lostb1t/remux/commit/22f5406b4b1dc12a5c13d1fc4da9598c36bbef87)), closes [#1019](https://github.com/lostb1t/remux/issues/1019)
* **playback:** size a video transcode to the profile's Width and Height ([#980](https://github.com/lostb1t/remux/issues/980)) ([098145e](https://github.com/lostb1t/remux/commit/098145e0677c966106fe13b3e89da1b1943b1827))
* **probe:** rank a release whose probe just failed below the others ([#949](https://github.com/lostb1t/remux/issues/949)) ([a570569](https://github.com/lostb1t/remux/commit/a57056937859a76b0618a224843edaf1ea1c9801))
* **remuxdb:** ignore a probe of another file size ([#1004](https://github.com/lostb1t/remux/issues/1004)) ([e9964ff](https://github.com/lostb1t/remux/commit/e9964ffa2341c5bc37df41dc9d07d51104e467f8)), closes [#1005](https://github.com/lostb1t/remux/issues/1005) [#1006](https://github.com/lostb1t/remux/issues/1006) [#1007](https://github.com/lostb1t/remux/issues/1007) [#1008](https://github.com/lostb1t/remux/issues/1008) [#1009](https://github.com/lostb1t/remux/issues/1009)
* **resume:** honor ExcludeActiveSessions on /UserItems/Resume ([#1016](https://github.com/lostb1t/remux/issues/1016)) ([5c31fdb](https://github.com/lostb1t/remux/commit/5c31fdb462eae1464cc86b1d75dade8601b7444c)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **search:** don't date a remote result that isn't stored ([#971](https://github.com/lostb1t/remux/issues/971)) ([d3ff15e](https://github.com/lostb1t/remux/commit/d3ff15ecf287786090e2f70029f9738df072d94b))
* **search:** fall back to Stremio releaseInfo start year for dedup and ProductionYear (fixes [#957](https://github.com/lostb1t/remux/issues/957)) ([#979](https://github.com/lostb1t/remux/issues/979)) ([4322033](https://github.com/lostb1t/remux/commit/4322033fa7ff03b84507dd469f4e105f98528c7d))
* **search:** honor PersonTypes role filter on /Items person queries ([#993](https://github.com/lostb1t/remux/issues/993)) ([b7f4d7f](https://github.com/lostb1t/remux/commit/b7f4d7f94b8e12cfe26bc3958fee13ef3876b19d))
* **search:** use item's own id for thumb and backdrop SearchHint image item ids (refs [#952](https://github.com/lostb1t/remux/issues/952)) ([#1001](https://github.com/lostb1t/remux/issues/1001)) ([82ec84a](https://github.com/lostb1t/remux/commit/82ec84a436dc79d8d31d7e2c5e138c2d0389e1f7))
* **segments:** a film's skip marks come from the release being played ([#1019](https://github.com/lostb1t/remux/issues/1019)) ([218ec9d](https://github.com/lostb1t/remux/commit/218ec9db2080a500900de669e4c09f6f78019322))
* **sessions:** parse SupportedCommands as GeneralCommandType ([#1032](https://github.com/lostb1t/remux/issues/1032)) ([b25bd48](https://github.com/lostb1t/remux/commit/b25bd48cf9ad099008494adeccfe1b7cb4954d76))
* **shows:** skip Season 0 specials in /Shows/NextUp progression (refs [#952](https://github.com/lostb1t/remux/issues/952)) ([#1000](https://github.com/lostb1t/remux/issues/1000)) ([1f08388](https://github.com/lostb1t/remux/commit/1f0838854431803a2127abc211a78caface198f9))
* **subtitles:** fail over to backup HTTP external subtitles when deduplicated primary fails ([#996](https://github.com/lostb1t/remux/issues/996)) ([1fd5412](https://github.com/lostb1t/remux/commit/1fd5412d447d0f863101c67ef6dcb945d7434dca)), closes [#995](https://github.com/lostb1t/remux/issues/995)
* **subtitles:** format external subtitle DisplayTitle with language label, HI/Forced flags, and codec ([#991](https://github.com/lostb1t/remux/issues/991)) ([ff698ba](https://github.com/lostb1t/remux/commit/ff698baf1f7ed26185199c36ed0b62bd3e37e71c))
* **subtitles:** show the default subtitle when an embedded one is hidden (fixes [#1036](https://github.com/lostb1t/remux/issues/1036)) ([58b7980](https://github.com/lostb1t/remux/commit/58b7980c51a3ccf12337ca009a3a0c1c2028ffc7))


### Features

* **clients:** give jellyfin-web its own default sort ([#965](https://github.com/lostb1t/remux/issues/965)) ([29753b1](https://github.com/lostb1t/remux/commit/29753b10550d4be8190cbe1bcc5879d88ff3bca8)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **collections:** optional fill for a short title RecentSeed row ([#962](https://github.com/lostb1t/remux/issues/962)) ([8adc6f3](https://github.com/lostb1t/remux/commit/8adc6f38273487d685afc245ddcdc7f4e74dfc7f)), closes [#838](https://github.com/lostb1t/remux/issues/838) [#959](https://github.com/lostb1t/remux/issues/959) [#959](https://github.com/lostb1t/remux/issues/959) [#959](https://github.com/lostb1t/remux/issues/959) [#838](https://github.com/lostb1t/remux/issues/838) [#959](https://github.com/lostb1t/remux/issues/959)
* **collections:** optional genre fill for a short mixed For You row ([#959](https://github.com/lostb1t/remux/issues/959)) ([f86f06d](https://github.com/lostb1t/remux/commit/f86f06dffe93cc6ee2e9419023e944fb196c528d)), closes [#789](https://github.com/lostb1t/remux/issues/789) [#920](https://github.com/lostb1t/remux/issues/920) [#920](https://github.com/lostb1t/remux/issues/920) [#789](https://github.com/lostb1t/remux/issues/789) [#838](https://github.com/lostb1t/remux/issues/838) [#920](https://github.com/lostb1t/remux/issues/920)
* **collections:** take a RecentSeed attribute from one recent play ([#961](https://github.com/lostb1t/remux/issues/961)) ([95079ce](https://github.com/lostb1t/remux/commit/95079ce12aab1954c53c5eb942fabed0964989e7)), closes [#838](https://github.com/lostb1t/remux/issues/838)
* **desktop:** accept the server's command-line arguments ([a9ff216](https://github.com/lostb1t/remux/commit/a9ff2168524646e31953d8a9efd1b08aa435a0ac))
* **iptv:** read season and episode numbers from the guide ([#968](https://github.com/lostb1t/remux/issues/968)) ([5fb56aa](https://github.com/lostb1t/remux/commit/5fb56aa3ba9aa961dcdeea96b648f6644e77eab6)), closes [#964](https://github.com/lostb1t/remux/issues/964)
* **iptv:** read the guide's live, repeat and premiere marks ([#964](https://github.com/lostb1t/remux/issues/964)) ([9c7456e](https://github.com/lostb1t/remux/commit/9c7456ea8a413f6fb05af3703357ae966815e469))
* **iptv:** refresh channels and guides every day by default ([#967](https://github.com/lostb1t/remux/issues/967)) ([79ab0d3](https://github.com/lostb1t/remux/commit/79ab0d3a4dcbfcb55f1c06c3ca373bf89c601e21))
* **iptv:** send a guide programme's categories as its genres ([#1022](https://github.com/lostb1t/remux/issues/1022)) ([0fbed4e](https://github.com/lostb1t/remux/commit/0fbed4e2b7c1c02351528a9d458039daf9a4ea07)), closes [#964](https://github.com/lostb1t/remux/issues/964)
* **playback:** report live progressive FFmpeg progress on /Sessions and backfill MediaSourceInfo.size ([#977](https://github.com/lostb1t/remux/issues/977)) ([237c218](https://github.com/lostb1t/remux/commit/237c218dbfc284dbd297a90fae9240314628f224))
* **sdks:** read the anibridge anime mappings ([#926](https://github.com/lostb1t/remux/issues/926)) ([10e406d](https://github.com/lostb1t/remux/commit/10e406d83002a84d4f50be9e46fb6c9408424c89)), closes [#207](https://github.com/lostb1t/remux/issues/207) [#924](https://github.com/lostb1t/remux/issues/924) [#207](https://github.com/lostb1t/remux/issues/207)
* **trackers:** import an AniList anime list ([#1024](https://github.com/lostb1t/remux/issues/1024)) ([b692427](https://github.com/lostb1t/remux/commit/b69242763c9c59433921d9be84c4e2912284d24b)), closes [#926](https://github.com/lostb1t/remux/issues/926) [#207](https://github.com/lostb1t/remux/issues/207) [#924](https://github.com/lostb1t/remux/issues/924) [#926](https://github.com/lostb1t/remux/issues/926) [#921](https://github.com/lostb1t/remux/issues/921)
* **trackers:** send played anime back to AniList ([#1026](https://github.com/lostb1t/remux/issues/1026)) ([cdd243b](https://github.com/lostb1t/remux/commit/cdd243b6bae963d5ca2a8aa8a06d04621c96d964)), closes [#1024](https://github.com/lostb1t/remux/issues/1024) [#207](https://github.com/lostb1t/remux/issues/207) [#926](https://github.com/lostb1t/remux/issues/926)


### Performance Improvements

* **db:** keep only the newest-episode index for the latest-added sort ([3fb9561](https://github.com/lostb1t/remux/commit/3fb956136ec263fb8df316e068f11ad3ff79ae60))
* **hls:** default to 3 s segments for transcodes ([#1009](https://github.com/lostb1t/remux/issues/1009)) ([dbcae19](https://github.com/lostb1t/remux/commit/dbcae19fed2b5e063cb3c04e14c1f73f7f8ef6bc)), closes [#1004](https://github.com/lostb1t/remux/issues/1004) [#1005](https://github.com/lostb1t/remux/issues/1005) [#1006](https://github.com/lostb1t/remux/issues/1006) [#1007](https://github.com/lostb1t/remux/issues/1007) [#1008](https://github.com/lostb1t/remux/issues/1008)
* **hls:** serve a segment as soon as ffmpeg moves on ([#1010](https://github.com/lostb1t/remux/issues/1010)) ([5756989](https://github.com/lostb1t/remux/commit/57569896928fc0ec05d3b36e243346a471d71a02))
* **memory:** let jemalloc serve SQLite's allocations too on Linux ([#973](https://github.com/lostb1t/remux/issues/973)) ([d27d5e8](https://github.com/lostb1t/remux/commit/d27d5e8343cfa0faabbe5303a885e1eb92ed9b5e)), closes [#972](https://github.com/lostb1t/remux/issues/972)
* **opendal:** reuse one Hunch pipeline and cut lowercase allocations ([#974](https://github.com/lostb1t/remux/issues/974)) ([9d97bd3](https://github.com/lostb1t/remux/commit/9d97bd3a0e10902206d176099464193340e8f0be))
* **probe:** overlap torrent fallback probes ([#1007](https://github.com/lostb1t/remux/issues/1007)) ([76f4a9a](https://github.com/lostb1t/remux/commit/76f4a9a2f3ae4fc37c7f0066781531f1328efbc1)), closes [#1004](https://github.com/lostb1t/remux/issues/1004) [#1005](https://github.com/lostb1t/remux/issues/1005) [#1006](https://github.com/lostb1t/remux/issues/1006) [#1008](https://github.com/lostb1t/remux/issues/1008) [#1009](https://github.com/lostb1t/remux/issues/1009)
* share one Hunch pipeline across opendal and stream groups ([#999](https://github.com/lostb1t/remux/issues/999)) ([a473020](https://github.com/lostb1t/remux/commit/a4730204caf70afc818e8647a68a1ddefea93731)), closes [#974](https://github.com/lostb1t/remux/issues/974)
* **stream:** lean Matroska view for the transcoder ([#1006](https://github.com/lostb1t/remux/issues/1006)) ([ae390d0](https://github.com/lostb1t/remux/commit/ae390d0a2e41fae3eefdfb9cb9f9a9f1b6f8f1bb)), closes [#1004](https://github.com/lostb1t/remux/issues/1004) [#1005](https://github.com/lostb1t/remux/issues/1005) [#1007](https://github.com/lostb1t/remux/issues/1007) [#1008](https://github.com/lostb1t/remux/issues/1008) [#1009](https://github.com/lostb1t/remux/issues/1009)
* **transcode:** no input seek at position zero ([#1005](https://github.com/lostb1t/remux/issues/1005)) ([72a834e](https://github.com/lostb1t/remux/commit/72a834e87d78b955d2e7fc36c729203b9df003b3)), closes [#1004](https://github.com/lostb1t/remux/issues/1004) [#1006](https://github.com/lostb1t/remux/issues/1006) [#1007](https://github.com/lostb1t/remux/issues/1007) [#1008](https://github.com/lostb1t/remux/issues/1008) [#1009](https://github.com/lostb1t/remux/issues/1009)
* update hunch to 2.1.1 ([#1031](https://github.com/lostb1t/remux/issues/1031)) ([fcc3e32](https://github.com/lostb1t/remux/commit/fcc3e325596352e6fb04c91555b2d45a52f126a0)), closes [#316](https://github.com/lostb1t/remux/issues/316)

# [0.44.0](https://github.com/lostb1t/remux/compare/v0.43.1...v0.44.0) (2026-12-12)


### Bug Fixes

* **addons:** keep serving a failed stream addon's torrents from its last answer ([#902](https://github.com/lostb1t/remux/issues/902)) ([442084d](https://github.com/lostb1t/remux/commit/442084d34acf2d5b9b52119f2feee66f57f1ced8)), closes [#752](https://github.com/lostb1t/remux/issues/752) [#851](https://github.com/lostb1t/remux/issues/851)
* **addons:** list a WebDAV folder path even when the server stats it as a file ([#884](https://github.com/lostb1t/remux/issues/884)) ([c28be87](https://github.com/lostb1t/remux/commit/c28be872322cd983d85295d86f48df8a4807c0d4)), closes [#627](https://github.com/lostb1t/remux/issues/627)
* **auth:** match user names without regard to case ([#907](https://github.com/lostb1t/remux/issues/907)) ([60ea474](https://github.com/lostb1t/remux/commit/60ea47418a00b3d34e076b3829b58e5290d8933f)), closes [#904](https://github.com/lostb1t/remux/issues/904)
* **dashboard:** fit Active Devices on narrow screens ([#891](https://github.com/lostb1t/remux/issues/891)) ([fde6b29](https://github.com/lostb1t/remux/commit/fde6b29429425b93f30fd8e6a8de38de57e7002b))
* **db:** drop images of deleted items before migration 202611290002 ([#914](https://github.com/lostb1t/remux/issues/914)) ([f172a11](https://github.com/lostb1t/remux/commit/f172a111ad55b92226d9fa6024cbc7c1761e0928)), closes [#865](https://github.com/lostb1t/remux/issues/865)
* **docker:** include time zone data so TZ works ([f6d5e31](https://github.com/lostb1t/remux/commit/f6d5e317f22e3282466f0dcd63e15fb5ecb0ff11))
* download the version picked for playback instead of the top one (fixes [#449](https://github.com/lostb1t/remux/issues/449)) ([e3bea64](https://github.com/lostb1t/remux/commit/e3bea64246ae2159dbdfa5a7dbb60a8d35362ea0))
* fall back to the group's other streams when auto-play starts a stream group (fixes [#910](https://github.com/lostb1t/remux/issues/910)) ([#911](https://github.com/lostb1t/remux/issues/911)) ([d607fb2](https://github.com/lostb1t/remux/commit/d607fb2b4ceb511c13e4c22ee4e436d7d77ce6dd))
* give a Dolby Vision release the profile its name implies instead of always profile 5 (fixes [#604](https://github.com/lostb1t/remux/issues/604)) ([#912](https://github.com/lostb1t/remux/issues/912)) ([2180539](https://github.com/lostb1t/remux/commit/2180539ce4ec2a610af60e2d3a103ce766dcfb32))
* **hls:** size the default audio bitrate by channel count, as Jellyfin does ([#896](https://github.com/lostb1t/remux/issues/896)) ([6e136f4](https://github.com/lostb1t/remux/commit/6e136f43617636b5759e34c57f3b46711a35053a))
* **hls:** wait as long for init.mp4 as for a segment ([#916](https://github.com/lostb1t/remux/issues/916)) ([1c4a883](https://github.com/lostb1t/remux/commit/1c4a883cccb68173ce534ad391c1c7df805ad814)), closes [#915](https://github.com/lostb1t/remux/issues/915) [#917](https://github.com/lostb1t/remux/issues/917) [#915](https://github.com/lostb1t/remux/issues/915) [#915](https://github.com/lostb1t/remux/issues/915)
* **images:** give a movie or series without a poster a generated title card ([#958](https://github.com/lostb1t/remux/issues/958)) ([87f813a](https://github.com/lostb1t/remux/commit/87f813ab63f0c9e24f79562d6f6c868514a702db))
* **iptv:** keep a channel picture only when it is a web address ([#969](https://github.com/lostb1t/remux/issues/969)) ([3e6f722](https://github.com/lostb1t/remux/commit/3e6f722a5444bfe9a8557f9fc0b822aa1ff1b90f))
* **iptv:** send the IPTV User-Agent when downloading guides ([#908](https://github.com/lostb1t/remux/issues/908)) ([85e00d7](https://github.com/lostb1t/remux/commit/85e00d746722e9499fd12c0f53cb799650813c81)), closes [#905](https://github.com/lostb1t/remux/issues/905)
* **items:** accept all-lowercase query parameters like parentid ([24d7348](https://github.com/lostb1t/remux/commit/24d73485327452e2115030a05316c4e56a35d1b6))
* **items:** close the translated genre-name subquery ([#935](https://github.com/lostb1t/remux/issues/935)) ([52972c5](https://github.com/lostb1t/remux/commit/52972c5bcd124be37a8d753cce9d86337e4675a5)), closes [#934](https://github.com/lostb1t/remux/issues/934) [#573](https://github.com/lostb1t/remux/issues/573)
* **items:** filter /Items by SeriesStatus ([#963](https://github.com/lostb1t/remux/issues/963)) ([fcc3bfd](https://github.com/lostb1t/remux/commit/fcc3bfd49ed39a62974a1cd1ea7c7a840a0a4ad7)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **items:** page a person's TMDB titles when no total count is requested ([#946](https://github.com/lostb1t/remux/issues/946)) ([c1c30d2](https://github.com/lostb1t/remux/commit/c1c30d25109f0561fc0825f5f8955dfc3f244473)), closes [#945](https://github.com/lostb1t/remux/issues/945)
* **items:** read Similar's Fields as a comma-separated list ([#953](https://github.com/lostb1t/remux/issues/953)) ([326b04b](https://github.com/lostb1t/remux/commit/326b04bb07e1240c19256695a44ac9c8c7c85898)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **livetv:** keep HEVC channels from restarting by waiting for their next keyframe ([d67c8c9](https://github.com/lostb1t/remux/commit/d67c8c9402a301db360487adb9446cb5b6a09efb))
* **logs:** show dashboard log times in the server's time zone ([ee6dfd8](https://github.com/lostb1t/remux/commit/ee6dfd8ca3e5c39908b6cd9f08f8513e4d7919f1))
* **played:** clear the last played date when an item is marked unplayed ([#954](https://github.com/lostb1t/remux/issues/954)) ([afb4c32](https://github.com/lostb1t/remux/commit/afb4c327782989c35e0120e3addd6aae324ad2b2)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **playstate:** judge played against the length of the release that played ([#966](https://github.com/lostb1t/remux/issues/966)) ([f454176](https://github.com/lostb1t/remux/commit/f454176f0a2eaae2d0f527d8376a0ef30b847854)), closes [#952](https://github.com/lostb1t/remux/issues/952)
* **remuxdb:** don't match a torrent stream to another release's probe by size ([#932](https://github.com/lostb1t/remux/issues/932)) ([c087b4f](https://github.com/lostb1t/remux/commit/c087b4f180192f6dc1ecfddeb9e43b21688e55e9))
* **search:** leave disabled channels' programs out of item searches ([#909](https://github.com/lostb1t/remux/issues/909)) ([ce4fd57](https://github.com/lostb1t/remux/commit/ce4fd57447e303ca4da7bd35da9391e12bddd6ae)), closes [#906](https://github.com/lostb1t/remux/issues/906)
* show the named user's lists when an admin or API key asks for them ([#704](https://github.com/lostb1t/remux/issues/704)) ([ba4c44a](https://github.com/lostb1t/remux/commit/ba4c44aa9614d16f95f3a8dc9977ea501a78b05c))
* **streams:** keep stream groups above the listed streams when groups are sorted ([d81e4a1](https://github.com/lostb1t/remux/commit/d81e4a11bdd3e109f15c3e8ff82489ca61cf087d))
* **streams:** rank higher resolutions above SD when the audio or subtitle needs converting, and respect the remux and transcoding settings ([9b0b0f8](https://github.com/lostb1t/remux/commit/9b0b0f806ce4fe268b07d16a86653860442e331d))
* **streams:** serve a download without a selected source what PlaybackInfo would play first, or a 503 ([#885](https://github.com/lostb1t/remux/issues/885)) ([b7fb9f6](https://github.com/lostb1t/remux/commit/b7fb9f6e249875afc89a3dbd23d31d035e4d27c3)), closes [#699](https://github.com/lostb1t/remux/issues/699) [#449](https://github.com/lostb1t/remux/issues/449) [#699](https://github.com/lostb1t/remux/issues/699)
* **subtitles:** stop an on-demand extraction when playback stops ([#897](https://github.com/lostb1t/remux/issues/897)) ([a2680ab](https://github.com/lostb1t/remux/commit/a2680ab1e5ebc65fecc2d7b7cd859558267cd856))
* **tasks:** read media_images ids as uuids in the orphan image sweep ([#903](https://github.com/lostb1t/remux/issues/903)) ([9b41562](https://github.com/lostb1t/remux/commit/9b41562c8a9019abc29c3e05818c10e8b9d728ca)), closes [#865](https://github.com/lostb1t/remux/issues/865)
* **torrent:** drop torrents restored at startup ([#917](https://github.com/lostb1t/remux/issues/917)) ([09bb1dd](https://github.com/lostb1t/remux/commit/09bb1dd5b3ef056da1c4cffa0ff8250480175f79)), closes [#915](https://github.com/lostb1t/remux/issues/915) [#916](https://github.com/lostb1t/remux/issues/916) [#915](https://github.com/lostb1t/remux/issues/915) [#915](https://github.com/lostb1t/remux/issues/915)
* **trackers:** give an already played item with no play date the tracker's date ([#933](https://github.com/lostb1t/remux/issues/933)) ([e85ec28](https://github.com/lostb1t/remux/commit/e85ec280f17c9d5bb002b347f295227ac37e4674))
* **trackers:** retry a finished playback when the tracker is down ([#923](https://github.com/lostb1t/remux/issues/923)) ([846365d](https://github.com/lostb1t/remux/commit/846365d288292999e22396b27d30b84352c572ae))
* **trakt:** work with Trakt apps that have no client secret, and say why an import found nothing ([#929](https://github.com/lostb1t/remux/issues/929)) ([983c946](https://github.com/lostb1t/remux/commit/983c946024a26e65e4b3e4a05b9270807b79c34e)), closes [#927](https://github.com/lostb1t/remux/issues/927)
* **transcode:** convert audio the player can't play instead of copying it ([#944](https://github.com/lostb1t/remux/issues/944)) ([b695694](https://github.com/lostb1t/remux/commit/b6956943994090e1b80f6e22e11cfe1539125381)), closes [#943](https://github.com/lostb1t/remux/issues/943)
* **transcode:** play the audio track you picked instead of a subtitle track (fixes [#938](https://github.com/lostb1t/remux/issues/938)) ([#939](https://github.com/lostb1t/remux/issues/939)) ([6f2f15e](https://github.com/lostb1t/remux/commit/6f2f15e4c02fbbb67c297b6a9c39b4e64262a09b))
* **ws:** send UserDataChanged like Jellyfin, and ForceKeepAlive on connect ([#955](https://github.com/lostb1t/remux/issues/955)) ([bcd2571](https://github.com/lostb1t/remux/commit/bcd2571b7869fe51526e7a95657c36b6ffc439b6)), closes [#952](https://github.com/lostb1t/remux/issues/952)


### Features

* **addons:** log what an add-on sent when a stream reply has no usable streams ([#887](https://github.com/lostb1t/remux/issues/887)) ([f604912](https://github.com/lostb1t/remux/commit/f604912d17be86b115757497893614f602d17a71))
* **collections:** add a "For You" smart collection rule ([#789](https://github.com/lostb1t/remux/issues/789)) ([0d5be9c](https://github.com/lostb1t/remux/commit/0d5be9cbf26970b79ba567cdbd96e7f5525c05ea)), closes [#806](https://github.com/lostb1t/remux/issues/806)
* **collections:** add a "mixed" dimension to the For You rule ([#920](https://github.com/lostb1t/remux/issues/920)) ([d153b69](https://github.com/lostb1t/remux/commit/d153b69878aabe7721f85d25f75b0da9c05569c6)), closes [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#838](https://github.com/lostb1t/remux/issues/838)
* **collections:** add per-seed "Because you watched" rows ([#838](https://github.com/lostb1t/remux/issues/838)) ([27f3333](https://github.com/lostb1t/remux/commit/27f33330d744f4e6c5fb8e63bd058c79a773b037)), closes [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789) [#789](https://github.com/lostb1t/remux/issues/789)
* **dashboard:** add custom catalogs and seasons in the catalog table ([61095a3](https://github.com/lostb1t/remux/commit/61095a3fcb0bd041c7f89a4fabedaf94bb108725))
* **dashboard:** connect a user's trackers from the user form ([#922](https://github.com/lostb1t/remux/issues/922)) ([f58fbe8](https://github.com/lostb1t/remux/commit/f58fbe824afb5965648de53bf9c058610b900356))
* **dashboard:** show which version each active session plays ([#890](https://github.com/lostb1t/remux/issues/890)) ([e15eb95](https://github.com/lostb1t/remux/commit/e15eb959033dd2765f2c2826dc9cbad7381fe32e)), closes [#785](https://github.com/lostb1t/remux/issues/785)
* **iptv:** leave a full Xtream account's versions out while its connections are in use ([#868](https://github.com/lostb1t/remux/issues/868)) ([4f86d24](https://github.com/lostb1t/remux/commit/4f86d24be10b04c17e5519933be0a445c949aa06)), closes [#792](https://github.com/lostb1t/remux/issues/792) [#803](https://github.com/lostb1t/remux/issues/803) [#847](https://github.com/lostb1t/remux/issues/847)
* **items:** delete several items with DELETE /Items?ids= ([#936](https://github.com/lostb1t/remux/issues/936)) ([b1e9a35](https://github.com/lostb1t/remux/commit/b1e9a35f7b27204ae115bb358b5c5e0dd913aa1c)), closes [#867](https://github.com/lostb1t/remux/issues/867)
* **metrics:** count active playbacks by play method over OTLP, and allow sending metrics without traces ([318fe24](https://github.com/lostb1t/remux/commit/318fe24587c620c06d3fcc7d0807daf2171b4353))
* **metrics:** export jemalloc allocated/resident/retained as OTLP gauges ([#819](https://github.com/lostb1t/remux/issues/819)) ([f66f97d](https://github.com/lostb1t/remux/commit/f66f97d9c3ff60437a557baf9294ce45a3ecac5f))
* **metrics:** send OTLP over HTTP as well as gRPC, for VictoriaMetrics ([a2443c5](https://github.com/lostb1t/remux/commit/a2443c55f7561de5795b4b9dbe271555d8335bdd))
* **playback:** honour the user's bitrate limit when picking a version ([#900](https://github.com/lostb1t/remux/issues/900)) ([01f5393](https://github.com/lostb1t/remux/commit/01f53936e8db12d7c52fdc1e424e2c188ee32922)), closes [#681](https://github.com/lostb1t/remux/issues/681) [#885](https://github.com/lostb1t/remux/issues/885)
* **playlists:** a Watchlist playlist that edits each user's watchlist ([#928](https://github.com/lostb1t/remux/issues/928)) ([d9327f8](https://github.com/lostb1t/remux/commit/d9327f8b5db9963ff12d62dce52a65c60c07f9c5)), closes [#925](https://github.com/lostb1t/remux/issues/925) [#925](https://github.com/lostb1t/remux/issues/925)
* **sdks:** add an AniList GraphQL client ([#924](https://github.com/lostb1t/remux/issues/924)) ([74df403](https://github.com/lostb1t/remux/commit/74df40383f82dca65b40cdc51c17e352a83c3d13)), closes [#207](https://github.com/lostb1t/remux/issues/207) [#207](https://github.com/lostb1t/remux/issues/207)
* **streams:** judge a stream group's audio language rule on the add-on's reported languages when a release is not probed ([#888](https://github.com/lostb1t/remux/issues/888)) ([accee4e](https://github.com/lostb1t/remux/commit/accee4eff470328357df06b5028364296a9413cd)), closes [#145](https://github.com/lostb1t/remux/issues/145) [#600](https://github.com/lostb1t/remux/issues/600) [#508](https://github.com/lostb1t/remux/issues/508)
* **streams:** keep a show on one release when ranking an episode's sources ([#901](https://github.com/lostb1t/remux/issues/901)) ([f58f698](https://github.com/lostb1t/remux/commit/f58f698a6a93c5159c0b429b78cca73b5f8cff4c))
* **streams:** optionally list grouped streams below the groups too ([#889](https://github.com/lostb1t/remux/issues/889)) ([9d16a24](https://github.com/lostb1t/remux/commit/9d16a24b2f2b8a17fa98fc056c8116a12852c64f))
* **tasks:** add a Backup Database task ([#862](https://github.com/lostb1t/remux/issues/862)) ([30dffe0](https://github.com/lostb1t/remux/commit/30dffe05a37881a18be4576d244a79e872d4811b))
* **tmdb:** credit episodes with their directors and writers ([#899](https://github.com/lostb1t/remux/issues/899)) ([96cd1c6](https://github.com/lostb1t/remux/commit/96cd1c63a3cc54bd4e8c767cdf436a23bd32f552))
* **tmdb:** define catalogs as TMDB discover queries, with a yearly window ([#827](https://github.com/lostb1t/remux/issues/827)) ([7636936](https://github.com/lostb1t/remux/commit/763693621002256ab3aaf78fe0c6ba9fcc6b9c96))
* **trackers:** connect a token tracker through the API ([#921](https://github.com/lostb1t/remux/issues/921)) ([be8de8e](https://github.com/lostb1t/remux/commit/be8de8e575f7123263f6992d39bc42726085fe8a)), closes [#207](https://github.com/lostb1t/remux/issues/207)


### Performance Improvements

* **collections:** check the policy per ranked title instead of listing every allowed id ([#931](https://github.com/lostb1t/remux/issues/931)) ([0a11dfb](https://github.com/lostb1t/remux/commit/0a11dfb9b9ae6477337e0ae7b6daa156fe84e6f7))
* **db:** build the bundled SQLite without memory statistics ([#930](https://github.com/lostb1t/remux/issues/930)) ([36baada](https://github.com/lostb1t/remux/commit/36baada031e44b9127d03f273ed6b29757be86f1)), closes [#808](https://github.com/lostb1t/remux/issues/808)
* **torrent:** look a torrent up before adding it again ([#915](https://github.com/lostb1t/remux/issues/915)) ([b9e2fd1](https://github.com/lostb1t/remux/commit/b9e2fd177d3ca8232c82c50684d48d1e35baa0a3)), closes [#916](https://github.com/lostb1t/remux/issues/916) [#917](https://github.com/lostb1t/remux/issues/917) [#916](https://github.com/lostb1t/remux/issues/916) [#917](https://github.com/lostb1t/remux/issues/917)

## [0.43.1](https://github.com/lostb1t/remux/compare/v0.43.0...v0.43.1) (2026-12-05)


### Bug Fixes

* **addons:** leave the other kind's videos out when a movie and a series WebDAV addon share a root ([#883](https://github.com/lostb1t/remux/issues/883)) ([ee6d2c6](https://github.com/lostb1t/remux/commit/ee6d2c601894453b2297a0088045fff142a6bf3b))
* **hls:** give a client the segment container it asks for, such as fMP4 ([#886](https://github.com/lostb1t/remux/issues/886)) ([b4780e0](https://github.com/lostb1t/remux/commit/b4780e0f919229d124f26f3f1bae86cfd041b552))
* **hls:** start a recorded transcode on its first segment request ([#832](https://github.com/lostb1t/remux/issues/832)) ([12b71eb](https://github.com/lostb1t/remux/commit/12b71ebb242a2a6045f5dc46211a5772845bc2fa)), closes [#848](https://github.com/lostb1t/remux/issues/848)
* let Jellyfin for Android start playback when no version is picked (fixes [#892](https://github.com/lostb1t/remux/issues/892), fixes [#893](https://github.com/lostb1t/remux/issues/893)) ([#894](https://github.com/lostb1t/remux/issues/894)) ([f09ebcb](https://github.com/lostb1t/remux/commit/f09ebcbb4ec823f9ad4e29cc0956f3ae1e2240ef))
* show a season without a date of its own once an episode is released ([#725](https://github.com/lostb1t/remux/issues/725)) ([267e2d6](https://github.com/lostb1t/remux/commit/267e2d670b49a59874ee1ad5d4c2a75af894e65b))

# [0.43.0](https://github.com/lostb1t/remux/compare/v0.42.0...v0.43.0) (2026-12-04)


### Bug Fixes

* a guessed 10-bit version no longer outranks one that plays directly ([#748](https://github.com/lostb1t/remux/issues/748)) ([83fe0ee](https://github.com/lostb1t/remux/commit/83fe0ee5700b8c1bbfd87d0e149b669ec89ca9d3))
* a replace-all refresh keeps season dates ([#743](https://github.com/lostb1t/remux/issues/743)) ([89846a3](https://github.com/lostb1t/remux/commit/89846a3b17db62cb77c34c7a96b1c61f8ea8b8ab)), closes [#732](https://github.com/lostb1t/remux/issues/732) [#732](https://github.com/lostb1t/remux/issues/732) [#725](https://github.com/lostb1t/remux/issues/725)
* a WebDAV folder that fails to list no longer aborts the whole scan ([#745](https://github.com/lostb1t/remux/issues/745)) ([28c5476](https://github.com/lostb1t/remux/commit/28c5476b6ed44dfa0ad74ed27cecafdfc49ccc0e))
* **activity:** apply the activity log retention in the daily cache cleanup ([#864](https://github.com/lostb1t/remux/issues/864)) ([fd93ffd](https://github.com/lostb1t/remux/commit/fd93ffd6b1071004fdfa6089127845bc7bb56977))
* **activity:** keep every activity log entry when the retention is 0 ([b848309](https://github.com/lostb1t/remux/commit/b8483095872f5505f1c55e63a802b7cf77ae23f3))
* **addons:** ask an addon again sooner after an empty stream answer ([#851](https://github.com/lostb1t/remux/issues/851)) ([7d3533b](https://github.com/lostb1t/remux/commit/7d3533b4aae29e6a12dd7b10b2684158a95f921a)), closes [#826](https://github.com/lostb1t/remux/issues/826) [#850](https://github.com/lostb1t/remux/issues/850) [#850](https://github.com/lostb1t/remux/issues/850) [#850](https://github.com/lostb1t/remux/issues/850) [#850](https://github.com/lostb1t/remux/issues/850)
* **addons:** keep every copy an addon lists when its streams carry no filename or size ([96ecb71](https://github.com/lostb1t/remux/commit/96ecb7123957c309b6bd7b22d8c89e45f5161184))
* **addons:** re-read addon manifests when catalogs are refreshed ([#755](https://github.com/lostb1t/remux/issues/755)) ([b5682a8](https://github.com/lostb1t/remux/commit/b5682a88507f522b9c452507099f6299b941b608))
* an unknown probe origin reads as Other instead of failing the whole source ([2368d2b](https://github.com/lostb1t/remux/commit/2368d2bb3e7a40ef828ad25fe4264d319bf47b43))
* **api:** log the request method and path for server errors ([#774](https://github.com/lostb1t/remux/issues/774)) ([d1a780b](https://github.com/lostb1t/remux/commit/d1a780b8231ec1bc33d4ef2f82d204e64e3aaa76))
* **auth:** give each sign-in its own devices row, so overlapping sign-ins keep their tokens ([#773](https://github.com/lostb1t/remux/issues/773)) ([7848be6](https://github.com/lostb1t/remux/commit/7848be68be011aaba960199602f5138c091a9711))
* **auth:** keep private playlists, account updates and play sessions to their own user (GHSA-xxxr-48pv-9cgm) ([3a380ee](https://github.com/lostb1t/remux/commit/3a380ee4a59d55c74c656be6307e4dfec8c806ac))
* **auth:** refuse sign-in and tokens of a disabled account (GHSA-3hq2-j55p-77pr) ([c577a6e](https://github.com/lostb1t/remux/commit/c577a6e268d59203cf1bcac1e6e963a100bcf2ab))
* **collections:** offer the image configurator for covers saved before it ([#793](https://github.com/lostb1t/remux/issues/793)) ([ea028db](https://github.com/lostb1t/remux/commit/ea028db848ec6c4cc27a72b7758ffe5df059d104)), closes [#437](https://github.com/lostb1t/remux/issues/437) [#405](https://github.com/lostb1t/remux/issues/405)
* **dashboard:** grey out a disabled addon's row instead of an unstyled label ([90cb61d](https://github.com/lostb1t/remux/commit/90cb61df84be308ce4ab910749ccec5f2c8cdba6))
* **dashboard:** keep active sessions' progress up to date and show a pause only once ([5b7a7c9](https://github.com/lostb1t/remux/commit/5b7a7c921bdea9a545371661ab782209c2f0558e))
* don't mark a metadata refresh as done when no addon answered ([#753](https://github.com/lostb1t/remux/issues/753)) ([0013965](https://github.com/lostb1t/remux/commit/0013965f8e3a5da18959e363232494719483b6af))
* fall back to the original-language overview for movies and series ([#757](https://github.com/lostb1t/remux/issues/757)) ([4fa1860](https://github.com/lostb1t/remux/commit/4fa1860bbfb6553d3aa8db9b830ef196f26c1166)), closes [#491](https://github.com/lostb1t/remux/issues/491) [#573](https://github.com/lostb1t/remux/issues/573)
* **hls:** answer a missing live segment instead of holding the request ([#870](https://github.com/lostb1t/remux/issues/870)) ([3a70460](https://github.com/lostb1t/remux/commit/3a70460628726a8e4f45d7afbd61b002f295d6ba))
* **hls:** answer a missing segment with 404 and keep copy a copy ([#848](https://github.com/lostb1t/remux/issues/848)) ([87d6ea9](https://github.com/lostb1t/remux/commit/87d6ea9ee1a17b1196b56a5256822945edfec927)), closes [#832](https://github.com/lostb1t/remux/issues/832)
* ignore stale partially watched episodes in Next Up ([#831](https://github.com/lostb1t/remux/issues/831)) ([ac78dbf](https://github.com/lostb1t/remux/commit/ac78dbfda2f5da15f3e6693f546bbbb118ae8d25))
* **images:** never fetch a URL passed as the image tag (GHSA-99xr-2pgf-5hp6) ([4157767](https://github.com/lostb1t/remux/commit/415776761b0e01131eebc6f6e729da9753450236))
* **iptv:** convert XMLTV programme times with a time-zone offset to UTC ([#881](https://github.com/lostb1t/remux/issues/881)) ([93f9e13](https://github.com/lostb1t/remux/commit/93f9e13f5d1ec65870aa398674039add84235c79))
* **iptv:** declare movie and series types when Xtream VOD is offered as streams ([#847](https://github.com/lostb1t/remux/issues/847)) ([eed6d1f](https://github.com/lostb1t/remux/commit/eed6d1f1ddf8c6ceff2cad1861ebe215b46bd7ea)), closes [#792](https://github.com/lostb1t/remux/issues/792) [#803](https://github.com/lostb1t/remux/issues/803) [#792](https://github.com/lostb1t/remux/issues/792) [#803](https://github.com/lostb1t/remux/issues/803) [#792](https://github.com/lostb1t/remux/issues/792) [#803](https://github.com/lostb1t/remux/issues/803)
* **iptv:** fill Xtream channel groups from the category list ([#769](https://github.com/lostb1t/remux/issues/769)) ([6db3a03](https://github.com/lostb1t/remux/commit/6db3a03b1fa380f2d7f2124a7a9c4de3f4653cb6))
* **iptv:** ignore quoted commas in M3U attributes ([#766](https://github.com/lostb1t/remux/issues/766)) ([5a91fdc](https://github.com/lostb1t/remux/commit/5a91fdcbab0bbdb72bf3abecdb83dd8eae235ba7)), closes [#548](https://github.com/lostb1t/remux/issues/548) [#548](https://github.com/lostb1t/remux/issues/548)
* **iptv:** name the Xtream VOD option "Offer VOD as media streams" ([68e9dca](https://github.com/lostb1t/remux/commit/68e9dca213279bbbd856fb7502805e2cd26e615b))
* **iptv:** play imported Xtream VOD movies from the /movie/ path ([#791](https://github.com/lostb1t/remux/issues/791)) ([4d728a2](https://github.com/lostb1t/remux/commit/4d728a25b85600bed30ad7922d5cf65f4057bd4c))
* **items:** drop a deleted item's relations with a trigger ([#860](https://github.com/lostb1t/remux/issues/860)) ([c0efab2](https://github.com/lostb1t/remux/commit/c0efab2eca701b0860fc401717fe3d87872f2096))
* **items:** keep a library's normal browse when other types are requested next to BoxSet ([dc3ada3](https://github.com/lostb1t/remux/commit/dc3ada360632982126e231406a1d15999240e74d))
* **items:** list only browsable kinds in the latest feed ([#866](https://github.com/lostb1t/remux/issues/866)) ([4e48dbb](https://github.com/lostb1t/remux/commit/4e48dbbb55d5b6da63466a4bc5d1cae8499331a1))
* **items:** list only movies, shows and albums in an unscoped latest feed ([9c02a3a](https://github.com/lostb1t/remux/commit/9c02a3a8104c0bfccba2b0a4c15329a90d31c1dc))
* **items:** return a single item's media sources whatever Fields asks for ([bc7c4ec](https://github.com/lostb1t/remux/commit/bc7c4ecfed8af016f7cdf6b9a2bc70b6db657556))
* **items:** weight shared genres by rarity in Similar ([#778](https://github.com/lostb1t/remux/issues/778)) ([b33ff17](https://github.com/lostb1t/remux/commit/b33ff17c1b30cb53946b44a77d9d07978f14169f))
* keep a channel's custom name when a channel update doesn't change it ([#754](https://github.com/lostb1t/remux/issues/754)) ([b3cb093](https://github.com/lostb1t/remux/commit/b3cb093a48e70eb6809e175fc18c5f767919f0fe))
* keep display preferences per user ([#741](https://github.com/lostb1t/remux/issues/741)) ([540ec0b](https://github.com/lostb1t/remux/commit/540ec0b37da37a2a4e922e71a091b61e19d9dd28))
* **library:** always send LibraryOptions.PathInfos in VirtualFolders (fixes [#840](https://github.com/lostb1t/remux/issues/840)) ([8960fbd](https://github.com/lostb1t/remux/commit/8960fbda7cc6bd9560e7df8930a7fb4d099cfb37))
* **livetv:** apply the user's policy to channels ([#804](https://github.com/lostb1t/remux/issues/804)) ([7c20980](https://github.com/lostb1t/remux/commit/7c20980f4a86623b59950854918a139908c85fa2)), closes [#770](https://github.com/lostb1t/remux/issues/770) [#802](https://github.com/lostb1t/remux/issues/802)
* **livetv:** keep a native guide when an addon ends its pages with a 404 ([e57a9b6](https://github.com/lostb1t/remux/commit/e57a9b6a0599b7d21948cc3df351c976ecc8a0e2))
* **livetv:** label a passthrough HLS source with the hls container, so Jellyfin Web plays it with hls.js ([be91337](https://github.com/lostb1t/remux/commit/be91337ee4b9ca1df6d0e3c5b6b976d495b491a9))
* **livetv:** play a live HLS channel the browser can't reach through Remux, so its segments load (fixes lostb1t/remux-client[#1](https://github.com/lostb1t/remux/issues/1)) ([b098364](https://github.com/lostb1t/remux/commit/b0983647d0fe4a999de4a5a742ce2116bcfb9aaa))
* **livetv:** play live HLS playlists ffmpeg refuses for an EXT-X-START in the client ([94ce99d](https://github.com/lostb1t/remux/commit/94ce99d594d6c5dd722b72dc04ea7bbd15252900))
* **logging:** keep ANSI escapes and repeated fields out of the file log ([#821](https://github.com/lostb1t/remux/issues/821)) ([96e3833](https://github.com/lostb1t/remux/commit/96e3833931fd35906e21dcba85bf516a068dbfb4))
* **people:** cap a person's TMDB titles per kind ([#853](https://github.com/lostb1t/remux/issues/853)) ([830597b](https://github.com/lostb1t/remux/commit/830597bbd39d80ba2f5bcae911e09ceb79d7b967)), closes [#786](https://github.com/lostb1t/remux/issues/786)
* **people:** list stored titles a person isn't linked to on their page ([#852](https://github.com/lostb1t/remux/issues/852)) ([cc6db2f](https://github.com/lostb1t/remux/commit/cc6db2f839a2afd871bd5fb6ed59d0c38d38a029)), closes [#786](https://github.com/lostb1t/remux/issues/786)
* **playback:** assume 5 Mbps when a transcode's source bitrate is unknown ([180542d](https://github.com/lostb1t/remux/commit/180542d684ea4c8f7e7df9aeb7cfabcc28b3c939))
* **playback:** default to the first audio track when no track is flagged ([811bef4](https://github.com/lostb1t/remux/commit/811bef42896a231b65f86f405393f82a12eaf144))
* **playback:** do not redirect a stream that needs request headers ([#799](https://github.com/lostb1t/remux/issues/799)) ([152ea61](https://github.com/lostb1t/remux/commit/152ea61f6ae580b268156a77636a9203636a8886)), closes [#801](https://github.com/lostb1t/remux/issues/801)
* **playback:** ignore a MediaSourceId that belongs to another item ([#707](https://github.com/lostb1t/remux/issues/707)) ([6d4511a](https://github.com/lostb1t/remux/commit/6d4511a1d0f66763fb0ec93b317374f280fba23d)), closes [#432](https://github.com/lostb1t/remux/issues/432)
* **playback:** keep a video bitrate when the source bitrate is unknown ([#764](https://github.com/lostb1t/remux/issues/764)) ([d84cc5b](https://github.com/lostb1t/remux/commit/d84cc5b7e0a07236a4bdee9a98e1ef8c9be5af79))
* **playback:** keep encoding on the GPU when it can't decode the source (fixes [#854](https://github.com/lostb1t/remux/issues/854)) ([#856](https://github.com/lostb1t/remux/issues/856)) ([44acc27](https://github.com/lostb1t/remux/commit/44acc273a7dd7f3374a0627b55028010aae056b3))
* **playback:** label a version whose video is copied as Direct Stream, even when its audio is converted ([aa81dff](https://github.com/lostb1t/remux/commit/aa81dff7ce20ba66663b769a81b4ffac7428d5bf))
* **playback:** recognise Dolby Vision in a file and name it as Jellyfin does, so it plays on devices that support it ([4d5c9ae](https://github.com/lostb1t/remux/commit/4d5c9ae915894d033dc04e6e816772954f182cc3))
* **playback:** show whether a version is Dolby Vision, HDR10, HDR10+ or HLG in its title ([5a95db7](https://github.com/lostb1t/remux/commit/5a95db7bf56c2b22f52e5f3f3744a1add7fc0258))
* **playlists:** only remove entries of the playlist being edited (GHSA-hr7w-cpcg-6jr5) ([547f8fe](https://github.com/lostb1t/remux/commit/547f8fe7fae1fe14b1957a1dd418ebacb04fd9fb))
* **probe:** send a stream's request headers to ffprobe ([#798](https://github.com/lostb1t/remux/issues/798)) ([25f3f23](https://github.com/lostb1t/remux/commit/25f3f23a728569e1d7cb695d37e1993ae56a8610))
* **probe:** treat a probe with no streams as a failure ([#849](https://github.com/lostb1t/remux/issues/849)) ([08703ab](https://github.com/lostb1t/remux/commit/08703ab5ca08e048c9c9fb81506696cf0b0ba239))
* **search:** a movie or series two addons find under different ids shows once, matched by title and year (fixes [#737](https://github.com/lostb1t/remux/issues/737)) ([474620f](https://github.com/lostb1t/remux/commit/474620f44358cbad484e7da2930dc170260acba8))
* **search:** include people in search hints unless IncludePeople=false ([#861](https://github.com/lostb1t/remux/issues/861)) ([b9028ef](https://github.com/lostb1t/remux/commit/b9028ef16b1f21d1cb2c6b8bcc99e7c5235d23bc))
* **search:** interleave each addon's search results so a lower-priority addon's best match isn't buried ([c0c2708](https://github.com/lostb1t/remux/commit/c0c27087e3ac92ed8348e15a8fb80298d27fbd56))
* **search:** rank remote search results by title match and interleave kinds ([#756](https://github.com/lostb1t/remux/issues/756)) ([5ef0613](https://github.com/lostb1t/remux/commit/5ef0613067e98bb922eb9d7ccf41e390105e59f5))
* **server:** escape NUL bytes in jemalloc tests ([2b3a010](https://github.com/lostb1t/remux/commit/2b3a0108b49cf039832f32fced2ec4f1b9cfa65f))
* store UTC when marking an item played ([#762](https://github.com/lostb1t/remux/issues/762)) ([949558b](https://github.com/lostb1t/remux/commit/949558b8a271f4251df5d53ebf7d8717c943b4fb))
* **stream:** preserve upstream Retry-After headers ([#767](https://github.com/lostb1t/remux/issues/767)) ([4a92787](https://github.com/lostb1t/remux/commit/4a927877ba7f0251ae3d6e7796ad11132641d292))
* **streams:** keep notWebReady streams on the relay ([#801](https://github.com/lostb1t/remux/issues/801)) ([01c7289](https://github.com/lostb1t/remux/commit/01c7289afad29f6238eb9df267c0802d7ca390ed))
* **stremio:** merge proxy headers regardless of header name case ([8d81cdb](https://github.com/lostb1t/remux/commit/8d81cdbeeee1c9307d8a9e2bd203e20d1e13e826))
* **subtitles:** a track titled forced or SDH is labelled and chosen as one, even when the file leaves its flag unset ([493a15c](https://github.com/lostb1t/remux/commit/493a15c941985e5e69dfd4937b821cde7b7ded28))
* **subtitles:** choose the default subtitle by the user's subtitle mode, best-matching release first ([#846](https://github.com/lostb1t/remux/issues/846)) ([d5a6dda](https://github.com/lostb1t/remux/commit/d5a6ddaa8480fe534c94da14b5d99b4fa93aac3f))
* support library-scoped BoxSet queries ([#616](https://github.com/lostb1t/remux/issues/616)) ([b175462](https://github.com/lostb1t/remux/commit/b1754626fd331f5c7514fff1abff3626a70018bb))
* **tasks:** match task history IDs case insensitively ([#768](https://github.com/lostb1t/remux/issues/768)) ([67805dc](https://github.com/lostb1t/remux/commit/67805dccf73ade6ec73314ce699080d24fe1ef57))
* **tasks:** serialize last run times as RFC 3339 UTC ([#845](https://github.com/lostb1t/remux/issues/845)) ([f613905](https://github.com/lostb1t/remux/commit/f6139056d984030652ed3932f35dd264b32b221f))
* the release-date filter no longer drops people from mixed-kind queries ([#863](https://github.com/lostb1t/remux/issues/863)) ([c8cdee6](https://github.com/lostb1t/remux/commit/c8cdee6a8c6cfcf0eed1a46ad173aa798f037b65)), closes [#861](https://github.com/lostb1t/remux/issues/861) [#825](https://github.com/lostb1t/remux/issues/825)
* **tmdb:** give series their full cast and episodes their guest stars ([#776](https://github.com/lostb1t/remux/issues/776)) ([fe160fd](https://github.com/lostb1t/remux/commit/fe160fde112bbb0e6e95b137eb607780da359083))
* **tmdb:** send the metadata language with movie and TV search requests ([#750](https://github.com/lostb1t/remux/issues/750)) ([bf9e742](https://github.com/lostb1t/remux/commit/bf9e7420bd76fd3acb8a0d04dd27ecdd6409b585)), closes [#573](https://github.com/lostb1t/remux/issues/573) [#729](https://github.com/lostb1t/remux/issues/729) [#491](https://github.com/lostb1t/remux/issues/491)
* **torznab:** preserve existing search URL queries ([#765](https://github.com/lostb1t/remux/issues/765)) ([aace382](https://github.com/lostb1t/remux/commit/aace3822a74cc4536c5d90232beca6365b9ebbbb)), closes [#528](https://github.com/lostb1t/remux/issues/528) [#528](https://github.com/lostb1t/remux/issues/528)
* track stream freshness per (item, addon) so users on different addons don't share lists ([#752](https://github.com/lostb1t/remux/issues/752)) ([6d8b61d](https://github.com/lostb1t/remux/commit/6d8b61d18a7d6fe4d2b16e9904f69f873e23566c))
* **trakt:** import episodes from history when watched shows have no seasons ([#855](https://github.com/lostb1t/remux/issues/855)) ([9a62806](https://github.com/lostb1t/remux/commit/9a62806aeb6e2050a8700f2ce43dd98c889a7b33))
* treat whitespace-only text as empty and prefer English over the original language for a missing overview ([87ae6fa](https://github.com/lostb1t/remux/commit/87ae6fa2ba41fa68ceb72c234716e571406200e1))
* **users:** only let a user or an admin change that user's avatar (GHSA-hm68-gmrm-vj3f) ([2386f47](https://github.com/lostb1t/remux/commit/2386f47fc1cb9ca05b5a48d9ac72b129b16d6b3a))
* **users:** only let a user or an admin use that user's display preferences (GHSA-9p6g-8rmx-244f) ([58c2cbf](https://github.com/lostb1t/remux/commit/58c2cbfb5091045a13f6ece13e33b2b1c2099402))
* **web:** give the Media info dialog the item's real sources ([#740](https://github.com/lostb1t/remux/issues/740)) ([eba2560](https://github.com/lostb1t/remux/commit/eba25601695804f40348cc97fb247f7c260cd275)), closes [#47](https://github.com/lostb1t/remux/issues/47) [#47](https://github.com/lostb1t/remux/issues/47)


### Features

* **activity:** log playback start and stop in the activity log ([#785](https://github.com/lostb1t/remux/issues/785)) ([0c38d2f](https://github.com/lostb1t/remux/commit/0c38d2f95546f90953f77b811186afc3b7320fdd)), closes [#761](https://github.com/lostb1t/remux/issues/761) [#761](https://github.com/lostb1t/remux/issues/761) [#761](https://github.com/lostb1t/remux/issues/761)
* add an "Addon order" stream sort mode that keeps the addons' own ranking ([#777](https://github.com/lostb1t/remux/issues/777)) ([96eb037](https://github.com/lostb1t/remux/commit/96eb03798c9650ca00b03a5d4b61e1fb1398522f))
* **addons:** keep a manual collection in sync with a catalog ([#788](https://github.com/lostb1t/remux/issues/788)) ([ff88f82](https://github.com/lostb1t/remux/commit/ff88f829bffe9769c38b6457cb1d6c807991691c)), closes [#250](https://github.com/lostb1t/remux/issues/250)
* **addons:** untick every content type, switch addons on and off in the dashboard, and only import catalogs with Catalog ticked ([cdffb45](https://github.com/lostb1t/remux/commit/cdffb45cc23b8a601adf906c8351e11bb2bec788))
* **collections:** add a Duotone generated-cover layout ([#829](https://github.com/lostb1t/remux/issues/829)) ([fa6215c](https://github.com/lostb1t/remux/commit/fa6215cc04f6d196b335fb77f1478ad6e2dd790a)), closes [#795](https://github.com/lostb1t/remux/issues/795) [#820](https://github.com/lostb1t/remux/issues/820) [#812](https://github.com/lostb1t/remux/issues/812)
* **collections:** add an in-progress smart collection rule ([#830](https://github.com/lostb1t/remux/issues/830)) ([9feebb0](https://github.com/lostb1t/remux/commit/9feebb0b1df4790caaa111f1b2210dc21d24f86d)), closes [#828](https://github.com/lostb1t/remux/issues/828)
* **collections:** add runtime, popularity, date added and series status rules ([#828](https://github.com/lostb1t/remux/issues/828)) ([a2db8af](https://github.com/lostb1t/remux/commit/a2db8af2e1de6e663eceef44596a6ec0b9575e0a)), closes [#830](https://github.com/lostb1t/remux/issues/830)
* **collections:** draw a generated cover's title in each translated language ([#795](https://github.com/lostb1t/remux/issues/795)) ([2b755cd](https://github.com/lostb1t/remux/commit/2b755cdcf52be0e45aac31b98bc0e927df40c7ac)), closes [#573](https://github.com/lostb1t/remux/issues/573) [#780](https://github.com/lostb1t/remux/issues/780) [#780](https://github.com/lostb1t/remux/issues/780)
* count watchlisted and favourite series as followed for upcoming episodes ([#749](https://github.com/lostb1t/remux/issues/749)) ([d590bf9](https://github.com/lostb1t/remux/commit/d590bf9f8ba2de8792fc9e1ea955c337ed1be944))
* **dashboard:** show how each active session is played ([#759](https://github.com/lostb1t/remux/issues/759)) ([96264c6](https://github.com/lostb1t/remux/commit/96264c6f5a4407beaa975bc575ad8b432130ae6f))
* import native Stremio Live TV programme guides ([#763](https://github.com/lostb1t/remux/issues/763)) ([56633ec](https://github.com/lostb1t/remux/commit/56633ec19e87b8022698876756158262ab3232ef))
* improve IPTV channel pagination, close [#746](https://github.com/lostb1t/remux/issues/746) ([#747](https://github.com/lostb1t/remux/issues/747)) ([0e70612](https://github.com/lostb1t/remux/commit/0e706126c203f02aa3cc6cef44f45a7f9e90fee4))
* **iptv:** add a per-add-on channel order option ([#876](https://github.com/lostb1t/remux/issues/876)) ([def7697](https://github.com/lostb1t/remux/commit/def76973ee011cb3a118a5d7dff7f837a9c0284f))
* **iptv:** confirm a title-and-year VOD match with get_vod_info ([#869](https://github.com/lostb1t/remux/issues/869)) ([dc67f97](https://github.com/lostb1t/remux/commit/dc67f978c7023e8f47209262ddd73be6be37a4a9)), closes [#792](https://github.com/lostb1t/remux/issues/792) [#874](https://github.com/lostb1t/remux/issues/874)
* **iptv:** let an Xtream add-on take its guide from an EPG URL ([#760](https://github.com/lostb1t/remux/issues/760)) ([e98ef6e](https://github.com/lostb1t/remux/commit/e98ef6e7a5b32961d75314bbf946fb85ded06b49))
* **iptv:** limit auto-enabled new channels to matching groups ([#794](https://github.com/lostb1t/remux/issues/794)) ([5f7a719](https://github.com/lostb1t/remux/commit/5f7a7195c010cc533ca80fd52f8bb25a4512fd01)), closes [#695](https://github.com/lostb1t/remux/issues/695) [#769](https://github.com/lostb1t/remux/issues/769) [#769](https://github.com/lostb1t/remux/issues/769)
* **iptv:** match guide channels by display name when the tvg-id is missing or unknown ([#771](https://github.com/lostb1t/remux/issues/771)) ([799ac50](https://github.com/lostb1t/remux/commit/799ac509859f82712dfe5fed374094a255e250da))
* **iptv:** match guide names across accents and past empty or placeholder guide channels ([#875](https://github.com/lostb1t/remux/issues/875)) ([37ed8f6](https://github.com/lostb1t/remux/commit/37ed8f696560e42222967c59d11586fffb933924)), closes [#771](https://github.com/lostb1t/remux/issues/771) [#772](https://github.com/lostb1t/remux/issues/772) [#771](https://github.com/lostb1t/remux/issues/771)
* **iptv:** offer Xtream series episodes as versions of library episodes ([#803](https://github.com/lostb1t/remux/issues/803)) ([22d5f0a](https://github.com/lostb1t/remux/commit/22d5f0a4a8124bde007aea166f68e7999b6a3631)), closes [#792](https://github.com/lostb1t/remux/issues/792)
* **iptv:** offer Xtream VOD movies as versions of library movies ([#792](https://github.com/lostb1t/remux/issues/792)) ([bc13810](https://github.com/lostb1t/remux/commit/bc13810e9eb9e809e79808e5e3e4e08479bb0fbb)), closes [#772](https://github.com/lostb1t/remux/issues/772) [#803](https://github.com/lostb1t/remux/issues/803)
* **iptv:** one index for IPTV movies and series, with episodes read on first play ([#874](https://github.com/lostb1t/remux/issues/874)) ([dbacf1c](https://github.com/lostb1t/remux/commit/dbacf1c234cc2bc57944beaf1a7f5c2299938d98))
* **iptv:** tidy Xtream VOD versions: clean labels, one per audio and resolution, ranked, cam copies hidden ([#871](https://github.com/lostb1t/remux/issues/871)) ([39e818c](https://github.com/lostb1t/remux/commit/39e818c54fc4b222cc3b37cf43d34340a77b4caf)), closes [#792](https://github.com/lostb1t/remux/issues/792) [#803](https://github.com/lostb1t/remux/issues/803) [#847](https://github.com/lostb1t/remux/issues/847)
* **livetv:** import up to a week of native Stremio guide ([5e3f6d0](https://github.com/lostb1t/remux/commit/5e3f6d07cd5fd7f894766b652165d570bf4fab13))
* **livetv:** let an admin pin a channel's guide id ([#772](https://github.com/lostb1t/remux/issues/772)) ([608672d](https://github.com/lostb1t/remux/commit/608672d628acef12adc5463b7fc4036f1e007b01)), closes [#754](https://github.com/lostb1t/remux/issues/754) [#771](https://github.com/lostb1t/remux/issues/771)
* **livetv:** return a channel's IPTV group in its Tags ([#770](https://github.com/lostb1t/remux/issues/770)) ([2961e9f](https://github.com/lostb1t/remux/commit/2961e9f6a02770c846587a3173090b4a530a6297))
* **livetv:** schedule addon listings from a start time or LIVE in releaseInfo ([54632a2](https://github.com/lostb1t/remux/commit/54632a286f881765b315c4409de654bafcc11d1e))
* **metadata:** let an admin set a title, overview and poster per language ([#780](https://github.com/lostb1t/remux/issues/780)) ([cd0c199](https://github.com/lostb1t/remux/commit/cd0c199647854fe862e0632f0a43443e07678d4e)), closes [#573](https://github.com/lostb1t/remux/issues/573) [#573](https://github.com/lostb1t/remux/issues/573)
* **metadata:** let each user read metadata in their own language ([#573](https://github.com/lostb1t/remux/issues/573)) ([e32b2b0](https://github.com/lostb1t/remux/commit/e32b2b0af4bdaeafb63e20114a84392bd3e20368)), closes [#491](https://github.com/lostb1t/remux/issues/491)
* **people:** list a person's other titles from TMDB on their page ([#786](https://github.com/lostb1t/remux/issues/786)) ([48877ee](https://github.com/lostb1t/remux/commit/48877ee299cb6b326e52c307f10a43df13b5a0b8))
* **sdks:** add Trakt device sign-in, watched history and playback endpoints ([#782](https://github.com/lostb1t/remux/issues/782)) ([b3ea72a](https://github.com/lostb1t/remux/commit/b3ea72a57b92fbd17ae9116d969225274eae6ea0)), closes [#207](https://github.com/lostb1t/remux/issues/207)
* **search:** retry without a leading article and match library titles with typos ([#825](https://github.com/lostb1t/remux/issues/825)) ([7f4aea8](https://github.com/lostb1t/remux/commit/7f4aea8e4d4a206fbfe8394ec2f63579e5f5adfb)), closes [#14](https://github.com/lostb1t/remux/issues/14) [#1](https://github.com/lostb1t/remux/issues/1) [#1](https://github.com/lostb1t/remux/issues/1) [#1](https://github.com/lostb1t/remux/issues/1) [#1](https://github.com/lostb1t/remux/issues/1) [#1](https://github.com/lostb1t/remux/issues/1)
* **server:** count live TV channels in the anonymous analytics ([19863b2](https://github.com/lostb1t/remux/commit/19863b2eb6b427a9fa8e05072b44a63109be7707))
* **server:** send anonymous analytics at startup and once a day ([c916603](https://github.com/lostb1t/remux/commit/c916603fe116572bc2ff5e188c5d2ad78ebb68a3))
* **streams:** make the stream list TTL a server setting ([#826](https://github.com/lostb1t/remux/issues/826)) ([20aa3db](https://github.com/lostb1t/remux/commit/20aa3dba5c4b1f458d569fb41c09a76be1aa5e89)), closes [#817](https://github.com/lostb1t/remux/issues/817) [#817](https://github.com/lostb1t/remux/issues/817) [#439](https://github.com/lostb1t/remux/issues/439)
* **streams:** prefetch stream lists for each user's Next Up and Continue Watching ([#835](https://github.com/lostb1t/remux/issues/835)) ([80321d9](https://github.com/lostb1t/remux/commit/80321d97480ba293ed013cb3732259e4bb434b4a)), closes [#826](https://github.com/lostb1t/remux/issues/826)
* **stremio:** honour behaviorHints.proxyHeaders ([#800](https://github.com/lostb1t/remux/issues/800)) ([1ff22fd](https://github.com/lostb1t/remux/commit/1ff22fd78dc3fd96f66e940d86d935e9c67505c4))
* **tasks:** add a Refresh Metadata task that runs only the metadata pass ([#836](https://github.com/lostb1t/remux/issues/836)) ([c4492ee](https://github.com/lostb1t/remux/commit/c4492eed05ceb3b0351c52256f3e028da8e71b71)), closes [#784](https://github.com/lostb1t/remux/issues/784) [#839](https://github.com/lostb1t/remux/issues/839)
* **tasks:** reset stream freshness in the Clear Cache task ([bcdd144](https://github.com/lostb1t/remux/commit/bcdd144acdd372fccf05206d7b6a135f5982df47))
* **tmdb:** make the series cast limit a server setting ([#834](https://github.com/lostb1t/remux/issues/834)) ([dd53961](https://github.com/lostb1t/remux/commit/dd5396187df92ce5fdb4880362934da522a4cd4c)), closes [#776](https://github.com/lostb1t/remux/issues/776)
* **trackers:** connect and disconnect trackers per user, and import their history on a schedule ([#787](https://github.com/lostb1t/remux/issues/787)) ([acdd5c3](https://github.com/lostb1t/remux/commit/acdd5c3ec846ad3944bccd38ecb79c085714d05b))
* **trackers:** optionally un-play items un-marked on the tracker since the last import ([#857](https://github.com/lostb1t/remux/issues/857)) ([bc9f595](https://github.com/lostb1t/remux/commit/bc9f595332de41ac9d60ae74dc7a26c9d799df80)), closes [#855](https://github.com/lostb1t/remux/issues/855) [#805](https://github.com/lostb1t/remux/issues/805)
* **trackers:** push playback and played state to Trakt, and skip unchanged users on import ([#805](https://github.com/lostb1t/remux/issues/805)) ([bb5caeb](https://github.com/lostb1t/remux/commit/bb5caeb4e36f3d2f3bd4216c1730b04d5d444ea4))
* **trackers:** Trakt provider (history + progress import) ([#783](https://github.com/lostb1t/remux/issues/783)) ([c89ea22](https://github.com/lostb1t/remux/commit/c89ea223bb4918b86c2e61f3b00c8950e88cf7b7))
* **users:** hide or show a user's collection rows by tag ([#781](https://github.com/lostb1t/remux/issues/781)) ([12ac8b9](https://github.com/lostb1t/remux/commit/12ac8b9c3fc0f2fa7e8147c01b1ee1ddc25244be)), closes [#589](https://github.com/lostb1t/remux/issues/589) [#589](https://github.com/lostb1t/remux/issues/589) [#589](https://github.com/lostb1t/remux/issues/589)
* **webhooks:** send a TaskCompleted event when a task finishes ([#790](https://github.com/lostb1t/remux/issues/790)) ([eeb5ce4](https://github.com/lostb1t/remux/commit/eeb5ce42a55672c564599ab4a424a5ebd76b8c1f))


### Performance Improvements

* **auth:** skip the per-request devices write when nothing changed ([#877](https://github.com/lostb1t/remux/issues/877)) ([e560b6c](https://github.com/lostb1t/remux/commit/e560b6c7494d3f25bb3433102238e7f9ce0844e6))
* **cache:** sweep orphaned image rows and image folders daily ([#865](https://github.com/lostb1t/remux/issues/865)) ([ba84368](https://github.com/lostb1t/remux/commit/ba843680da709b6e26b140192b3577046cec02c7))
* **db:** answer library counts and name-sorted pages from one index ([#843](https://github.com/lostb1t/remux/issues/843)) ([7e7fe59](https://github.com/lostb1t/remux/commit/7e7fe59da8edd452db12337ce8988e3720486106))
* **db:** cap the WAL file at 64 MiB with journal_size_limit ([#815](https://github.com/lostb1t/remux/issues/815)) ([d412ab6](https://github.com/lostb1t/remux/commit/d412ab66f08387189644fceb14c44e23a7d41ea7))
* **db:** drop two media indexes that composite indexes already cover ([#841](https://github.com/lostb1t/remux/issues/841)) ([021f478](https://github.com/lostb1t/remux/commit/021f478c9065162010dfccfe83d19ead292e8d81))
* **db:** make SQLite temp_store configurable with SQLITE_TEMP_STORE ([#811](https://github.com/lostb1t/remux/issues/811)) ([d982f84](https://github.com/lostb1t/remux/commit/d982f84b19ff6f2fb856b378f777c14d397e65a9))
* **db:** map the whole database file instead of the first 32 MB ([#808](https://github.com/lostb1t/remux/issues/808)) ([fc179e4](https://github.com/lostb1t/remux/commit/fc179e4414dd2f10bad6027a4ecd837532072938))
* **db:** serve date-added library pages from a (kind, date) index ([#844](https://github.com/lostb1t/remux/issues/844)) ([3f7dac8](https://github.com/lostb1t/remux/commit/3f7dac8dce68e33c853defbe39e5f228b408c137)), closes [#843](https://github.com/lostb1t/remux/issues/843) [#843](https://github.com/lostb1t/remux/issues/843)
* **db:** skip media upserts that change nothing ([#812](https://github.com/lostb1t/remux/issues/812)) ([3e90e23](https://github.com/lostb1t/remux/commit/3e90e234bf9d0801e59ef16f7937e1aaeeda65dd))
* **filters:** look tags up through the NOCASE index in the Tag rule ([#807](https://github.com/lostb1t/remux/issues/807)) ([6864516](https://github.com/lostb1t/remux/commit/6864516477ebcc373a8d01db5c871121f41e5964)), closes [#781](https://github.com/lostb1t/remux/issues/781)
* **images:** read upload dimensions from the header instead of decoding ([#820](https://github.com/lostb1t/remux/issues/820)) ([2536050](https://github.com/lostb1t/remux/commit/2536050dd07b2fc9b150e84756cce8e2984ba902))
* index catalog memberships so the catalog cleanup stops scanning every relation ([#744](https://github.com/lostb1t/remux/issues/744)) ([e73d6f4](https://github.com/lostb1t/remux/commit/e73d6f4339497e3d08166886200b038cbdb866b2))
* **items:** cache the genre counts behind Similar ([#806](https://github.com/lostb1t/remux/issues/806)) ([2fa10fa](https://github.com/lostb1t/remux/commit/2fa10fae426c86f1cea07d2fd8b133390238480e)), closes [#778](https://github.com/lostb1t/remux/issues/778)
* **items:** sort and page only ids when no SortBy is given ([#814](https://github.com/lostb1t/remux/issues/814)) ([6356009](https://github.com/lostb1t/remux/commit/6356009e283492851c111b48eb7d64761d4547ce))
* **refresh:** also refresh what TMDB says changed ([#784](https://github.com/lostb1t/remux/issues/784)) ([5ba12c7](https://github.com/lostb1t/remux/commit/5ba12c77f3ec7a74a0148342e4b429870d45302c))
* **refresh:** narrow the nightly air-date window and skip closed seasons in scheduled refreshes ([#878](https://github.com/lostb1t/remux/issues/878)) ([40119fc](https://github.com/lostb1t/remux/commit/40119fc034177a16c4bdb543f019508ddc703e15)), closes [#784](https://github.com/lostb1t/remux/issues/784)
* **sdks:** reuse the shared HTTP client for mediainfo submits and IPTV guides ([#809](https://github.com/lostb1t/remux/issues/809)) ([a297fd3](https://github.com/lostb1t/remux/commit/a297fd3029b1c5760dc777961792199016dd63a1))
* **server:** tune jemalloc arenas and purging with a built-in malloc_conf ([#810](https://github.com/lostb1t/remux/issues/810)) ([5dd74a4](https://github.com/lostb1t/remux/commit/5dd74a4ae9883919b29d9bee4ae11650f40f2d27))
* **streams:** prune stale stream rows for every item, not only the one being refreshed ([#842](https://github.com/lostb1t/remux/issues/842)) ([af63d99](https://github.com/lostb1t/remux/commit/af63d99d6c64a45f389737d00f235f9a3839d9d9)), closes [#812](https://github.com/lostb1t/remux/issues/812)
* **tasks:** send LibraryChanged only when a task changed the library ([#816](https://github.com/lostb1t/remux/issues/816)) ([864f6ae](https://github.com/lostb1t/remux/commit/864f6aeb2ca0e39800752e31f5d520533eee75f4))
* **tmdb:** fetch a series' details once per refresh ([#824](https://github.com/lostb1t/remux/issues/824)) ([61606b5](https://github.com/lostb1t/remux/commit/61606b54496f9ad2f70fb6ab8138727e51a1db16)), closes [#822](https://github.com/lostb1t/remux/issues/822) [#823](https://github.com/lostb1t/remux/issues/823) [#822](https://github.com/lostb1t/remux/issues/822) [#822](https://github.com/lostb1t/remux/issues/822) [#823](https://github.com/lostb1t/remux/issues/823) [#822](https://github.com/lostb1t/remux/issues/822) [#822](https://github.com/lostb1t/remux/issues/822)
* **tmdb:** hold each season for its episodes and fetch its ids with it ([#822](https://github.com/lostb1t/remux/issues/822)) ([713c06b](https://github.com/lostb1t/remux/commit/713c06bc8803eaa763692d81f9f7cc3c12847e0c)), closes [#823](https://github.com/lostb1t/remux/issues/823) [#776](https://github.com/lostb1t/remux/issues/776)
* **tmdb:** pace TMDB requests instead of bursting into 429s ([#823](https://github.com/lostb1t/remux/issues/823)) ([2d70288](https://github.com/lostb1t/remux/commit/2d7028865899baf05f87cd025425c1a1c4ba36ff)), closes [#822](https://github.com/lostb1t/remux/issues/822)


### Reverts

* prefetch stream lists for each user's Next Up and Continue Watching ([#835](https://github.com/lostb1t/remux/issues/835)) ([f182d34](https://github.com/lostb1t/remux/commit/f182d34453a79735a9e39ecbfbda1b6a5615279a))

# [0.42.0](https://github.com/lostb1t/remux/compare/v0.41.1...v0.42.0) (2026-11-22)


### Bug Fixes

* an empty description no longer overwrites a stored one ([#727](https://github.com/lostb1t/remux/issues/727)) ([bbd6ca3](https://github.com/lostb1t/remux/commit/bbd6ca3b9055e40522a4dded4d49737b8055986c))
* ask stream add-ons for episodes by the numbering they use ([#720](https://github.com/lostb1t/remux/issues/720)) ([0ecee02](https://github.com/lostb1t/remux/commit/0ecee02f7a190100b044f18e58b700319386d28d))
* **devices:** stop tracking 4K playback on a device marked as no 4K, and style the details button with a class ([6b9361d](https://github.com/lostb1t/remux/commit/6b9361d3a63b202399335f904a214b79c3d82fd1))
* episodes that moved to another number no longer show up twice ([#735](https://github.com/lostb1t/remux/issues/735)) ([028b473](https://github.com/lostb1t/remux/commit/028b473b3ea03e640672110caac791d8a29c3fc0)), closes [#733](https://github.com/lostb1t/remux/issues/733)
* file addons keep their subtitles, and subtitle files are reported as external (fixes [#734](https://github.com/lostb1t/remux/issues/734)) ([c3aac66](https://github.com/lostb1t/remux/commit/c3aac664ec98cf2528ff6cf6da8a853f1f8dbb1d))
* keep the IPTV guide when the EPG download fails or comes back empty ([#723](https://github.com/lostb1t/remux/issues/723)) ([a8d287a](https://github.com/lostb1t/remux/commit/a8d287afd45e5e6b7e5b69d127a90f49fcc4b16a))
* keep the RemuxDB audience rating when metadata is refreshed ([#717](https://github.com/lostb1t/remux/issues/717)) ([8d76628](https://github.com/lostb1t/remux/commit/8d766284ddaf850f1efba6814ee57b5713d6e851))
* let any signed-in user read the encoding configuration ([#711](https://github.com/lostb1t/remux/issues/711)) ([143bbe6](https://github.com/lostb1t/remux/commit/143bbe6c2f93313aaa815229a0970510b1405227))
* list subtitle files next to a video on the item, so external players get them ([#730](https://github.com/lostb1t/remux/issues/730)) ([62d0a76](https://github.com/lostb1t/remux/commit/62d0a768a8e84fe505da850bd853f9a787e45123)), closes [#728](https://github.com/lostb1t/remux/issues/728)
* **livetv:** report favourite channels in the Live TV channel routes ([#722](https://github.com/lostb1t/remux/issues/722)) ([05ec345](https://github.com/lostb1t/remux/commit/05ec3454f96559683a1489d8ccb9eb1be372ebfc))
* pin the addon video by a unique title when sources disagree on air dates ([#708](https://github.com/lostb1t/remux/issues/708)) ([20909f1](https://github.com/lostb1t/remux/commit/20909f104488d33727665d69639d57a39b31994b)), closes [#576](https://github.com/lostb1t/remux/issues/576)
* play add-on trailers that open by id, list their source and run under three minutes ([5437640](https://github.com/lostb1t/remux/commit/5437640bd78991f0988a1c27f86e498c1557c40f))
* **ratings:** keep the RemuxDB audience rating when TMDB sends nothing on refresh ([b751bf3](https://github.com/lostb1t/remux/commit/b751bf3a196cfcd9719fef58701409b476175bd5))
* replacing all metadata removes what no addon returns any more ([#732](https://github.com/lostb1t/remux/issues/732)) ([eff8904](https://github.com/lostb1t/remux/commit/eff8904f8ff9eb59203cc96dbef91d3b7f078ef7))
* send the series poster tag for every season and episode ([#718](https://github.com/lostb1t/remux/issues/718)) ([5f5ab67](https://github.com/lostb1t/remux/commit/5f5ab67c411bfe6d5c2bb6862145dfb454f0dbe8))
* **stremio:** an empty episode overview is no overview ([#724](https://github.com/lostb1t/remux/issues/724)) ([ada83db](https://github.com/lostb1t/remux/commit/ada83db737685a8bceae797a774f8e44f22b8fd7))
* **subtitles:** cache extracted PGS tracks instead of re-reading the file per request ([#712](https://github.com/lostb1t/remux/issues/712)) ([24c2e1f](https://github.com/lostb1t/remux/commit/24c2e1f7d1729a9927be6dfeb435b230deaf5b11)), closes [#561](https://github.com/lostb1t/remux/issues/561)
* **subtitles:** serve only font types from attachments and record when they were never read ([afec0cd](https://github.com/lostb1t/remux/commit/afec0cdb6a3b4c00df64d48df5716420b546fc66))
* **tmdb:** an episode without an overview takes the default-language name, so new episodes keep their real name ([298407f](https://github.com/lostb1t/remux/commit/298407f25a2312a59d5e3abf5153f0c2f26b0872))
* **tmdb:** ask for the PNG of an SVG logo ([#719](https://github.com/lostb1t/remux/issues/719)) ([dc8aaec](https://github.com/lostb1t/remux/commit/dc8aaece9dcf08940a9f5ff45a305949aad50ba0))
* **tmdb:** episode names and overviews in the metadata language ([#729](https://github.com/lostb1t/remux/issues/729)) ([8bae48d](https://github.com/lostb1t/remux/commit/8bae48d56b1d1d6b23c3064875ab99e19dd4b4ae))
* **tmdb:** fetch logos at 1280px so they stay sharp on 4K screens ([f80f22e](https://github.com/lostb1t/remux/commit/f80f22ec4865aa47bbe192dae0b21efbfdf64e99))


### Features

* **dashboard:** explain that Latest is usually a home row on the collection form ([c3383e8](https://github.com/lostb1t/remux/commit/c3383e8e3279cec895ec95d856654d20000a0b63))
* **devices:** let an admin set whether a device supports 4K ([#721](https://github.com/lostb1t/remux/issues/721)) ([fafb869](https://github.com/lostb1t/remux/commit/fafb8690d8bc978d44503d3912ad5f44d239ad45))
* play add-on trailers in every client, including Trailerio's ([#716](https://github.com/lostb1t/remux/issues/716)) ([93c0a5c](https://github.com/lostb1t/remux/commit/93c0a5c8c0be438d079df93dd5e5fdfb427b29eb))
* **subtitles:** serve embedded fonts as MediaAttachments ([#713](https://github.com/lostb1t/remux/issues/713)) ([7891672](https://github.com/lostb1t/remux/commit/78916723b36dd44facd43424a913faadc3571d48))
* **tasks:** clean the subtitle cache daily ([#714](https://github.com/lostb1t/remux/issues/714)) ([2bb1c2f](https://github.com/lostb1t/remux/commit/2bb1c2fa2ba9988d19ab19bf9781fdff8fbad751)), closes [#712](https://github.com/lostb1t/remux/issues/712) [#713](https://github.com/lostb1t/remux/issues/713)
* **tasks:** fold the cache tasks into Clean Cache Directory and Clear Cache ([af53760](https://github.com/lostb1t/remux/commit/af5376024d5ce1e88be47951c5706ca9fcab1f46))

## [0.41.1](https://github.com/lostb1t/remux/compare/v0.41.0...v0.41.1) (2026-11-15)


### Bug Fixes

* always send MediaStream.IsDefault and Type ([b628406](https://github.com/lostb1t/remux/commit/b628406963a8ff637b44d8cd6275e443168f7a1d))
* always send MediaStream.IsOriginal ([#710](https://github.com/lostb1t/remux/issues/710)) ([c6d3d01](https://github.com/lostb1t/remux/commit/c6d3d01998befb825b9bc74c3d91c97da19fe520))
* **hls:** size the playlist from the file's probed duration ([#705](https://github.com/lostb1t/remux/issues/705)) ([919bb6c](https://github.com/lostb1t/remux/commit/919bb6cef0dc05882cf1181d36820ed3377a9247))
* **ws:** send UserDataChanged's UserId without dashes ([#706](https://github.com/lostb1t/remux/issues/706)) ([fc6a331](https://github.com/lostb1t/remux/commit/fc6a331c4da180b6492c72a482fdca3ae3a31174))
* **ws:** send UserDeleted's user id without dashes ([46eddba](https://github.com/lostb1t/remux/commit/46eddbac44c012ea3f39d8e0f643416596926e27))

# [0.41.0](https://github.com/lostb1t/remux/compare/v0.40.0...v0.41.0) (2026-11-14)


### Bug Fixes

* honor Filters=Likes and Filters=Dislikes in item listings ([#685](https://github.com/lostb1t/remux/issues/685)) ([f6bd8ce](https://github.com/lostb1t/remux/commit/f6bd8ce83e71c4aa59e44ee853623125bc97d6c9))
* include Remux Web in the desktop builds ([59ded94](https://github.com/lostb1t/remux/commit/59ded94c416dbb41346875066fbfa878a3f881a2))
* keep a picked version tied to its own episode or movie after opening another one ([#698](https://github.com/lostb1t/remux/issues/698)) ([e541ec1](https://github.com/lostb1t/remux/commit/e541ec1afd9724483e57d292ad11d051410e1d65))
* let live TV be paused and rewound for 30 minutes (fixes [#146](https://github.com/lostb1t/remux/issues/146)) ([#692](https://github.com/lostb1t/remux/issues/692)) ([30a92ec](https://github.com/lostb1t/remux/commit/30a92ec0b37bb1609f214d02edc8e8bde2af9afb))
* lock down the internal stream link, fix saving library options and stop hiding compiler warnings ([#700](https://github.com/lostb1t/remux/issues/700)) ([4342a4f](https://github.com/lostb1t/remux/commit/4342a4f810b40258b78a50b79620e02372bf2381))
* log a meta addon 404 as debug instead of an error (fixes [#687](https://github.com/lostb1t/remux/issues/687)) ([cd837ba](https://github.com/lostb1t/remux/commit/cd837ba001fae2804deefd42fb44b838278745b6))
* only recall a remembered track index on the release it was picked on ([#689](https://github.com/lostb1t/remux/issues/689)) ([2ba07b3](https://github.com/lostb1t/remux/commit/2ba07b322053660b45d31ee05e9472fa0ad76f38))
* play the URL inside a .strm file instead of looking it up on the share ([d68e5b2](https://github.com/lostb1t/remux/commit/d68e5b2dd6a11be548d8379cfa34c2750a4e1fb3))
* play the version you picked on Android TV with an external player (fixes [#696](https://github.com/lostb1t/remux/issues/696)) ([#697](https://github.com/lostb1t/remux/issues/697)) ([e8d821e](https://github.com/lostb1t/remux/commit/e8d821ecec02accf2c4ac0b2650bf6ebe667ede5))
* **playback:** stop leaking ffmpeg transcodes from retried and stopped sessions ([#701](https://github.com/lostb1t/remux/issues/701)) ([fab51e7](https://github.com/lostb1t/remux/commit/fab51e7d85dd012adae70f01194304b78576f2b2)), closes [#613](https://github.com/lostb1t/remux/issues/613)
* refuse AIOStreams error clips on direct streams and item lookups ([#699](https://github.com/lostb1t/remux/issues/699)) ([d7ea6f6](https://github.com/lostb1t/remux/commit/d7ea6f676354f3ad0f9dec4cdf7a630330fbeaba)), closes [#622](https://github.com/lostb1t/remux/issues/622)
* report played percentage and episode counts for series and seasons ([#686](https://github.com/lostb1t/remux/issues/686)) ([216f2ca](https://github.com/lostb1t/remux/commit/216f2caa4cd013e19ea62d864b95518fae6ff710))
* serialize the user id without dashes and skip empty device profile fields ([abe0d9e](https://github.com/lostb1t/remux/commit/abe0d9e297f9d4483c6229e386e910316441e8e7))
* show subtitle files next to a video on a WebDAV share ([#688](https://github.com/lostb1t/remux/issues/688)) ([8203d0c](https://github.com/lostb1t/remux/commit/8203d0cc0e95636e13e2d94fd28f70636da3bed5))
* skip a release whose host never accepts the connection ([9a44fdc](https://github.com/lostb1t/remux/commit/9a44fdc2316c35c9bf474348a07bd3665d975cdd))
* stop a live TV channel from restarting on every playlist refresh (fixes [#690](https://github.com/lostb1t/remux/issues/690)) ([#691](https://github.com/lostb1t/remux/issues/691)) ([d14752f](https://github.com/lostb1t/remux/commit/d14752f45ab86a7ac8ddabb17ca5d8042f09d71e))
* write item query parameters with the names Jellyfin expects ([5f79d70](https://github.com/lostb1t/remux/commit/5f79d7078c1f7a731de949151904db80f5ebce52))


### Features

* add a setting to turn all stream groups on or off ([41dca97](https://github.com/lostb1t/remux/commit/41dca97b30543b0e57e57c1dc84e7c70421ac826))
* add a Watchlist library and a watchlist rule for collections ([#693](https://github.com/lostb1t/remux/issues/693)) ([1a9f802](https://github.com/lostb1t/remux/commit/1a9f8027da4b71aba550c0b60937d585f437150b))
* add an option to enable new IPTV channels automatically (fixes [#30](https://github.com/lostb1t/remux/issues/30)) ([#695](https://github.com/lostb1t/remux/issues/695)) ([47ccd78](https://github.com/lostb1t/remux/commit/47ccd7896c8d1d73dc5ed88b9df56bc1d23d51f2))
* pick a version that fits the device's bitrate limit ([#681](https://github.com/lostb1t/remux/issues/681)) ([975304b](https://github.com/lostb1t/remux/commit/975304b3496d170c5d5b56275071f16a729267d4))
* prefer 4K over low resolutions on screens that scale it down ([#684](https://github.com/lostb1t/remux/issues/684)) ([6ebc836](https://github.com/lostb1t/remux/commit/6ebc83643dddcb08f23b07684bc79583daa2f020))
* report Jellyfin 12.4 as the server version ([cdadca3](https://github.com/lostb1t/remux/commit/cdadca32b8bc79a6c926b56bb57078d64c0f731c))

# [0.40.0](https://github.com/lostb1t/remux/compare/v0.39.0...v0.40.0) (2026-11-07)


### Bug Fixes

* accept addon manifests that list resources we don't know ([6fabdc6](https://github.com/lostb1t/remux/commit/6fabdc64c6cf01e2d655242e5a1f8874fb64a098))
* don't let browsers reuse stale copies of patched web pages ([fc879f0](https://github.com/lostb1t/remux/commit/fc879f043d7553583f0b7d6d65764c8b3c27557c))
* don't map text subtitles into progressive transcodes that fail on them ([6aaba0d](https://github.com/lostb1t/remux/commit/6aaba0d13dcc65cb69a54ee99d24298e5ad0a78e))
* keep catalog items when a later catalog page fails to load ([#666](https://github.com/lostb1t/remux/issues/666)) ([8455bea](https://github.com/lostb1t/remux/commit/8455beaa3e0848448bea00fa608c36ba2e1c1e71))
* keep streams in sync on long plays when the server re-encodes video ([#678](https://github.com/lostb1t/remux/issues/678)) ([b3f1f83](https://github.com/lostb1t/remux/commit/b3f1f8388e117ed8b8c28491e95dab00f2716275))
* keep the chosen audio track when the server scales or tone-maps video (fixes [#526](https://github.com/lostb1t/remux/issues/526)) ([8b83990](https://github.com/lostb1t/remux/commit/8b83990542144d0ae75c04cdcc0b7d33cfd6c207))
* keep the item page when picking a version in jellyfin-web 12.x (fixes [#673](https://github.com/lostb1t/remux/issues/673)) ([eb1f8ce](https://github.com/lostb1t/remux/commit/eb1f8ce9cb5701dcde30f78a916608e66eeab887))
* keep the same version playing when you change audio track ([#679](https://github.com/lostb1t/remux/issues/679)) ([d01fbfa](https://github.com/lostb1t/remux/commit/d01fbfafd99c4989ea4dd1ffeb52cf1f206db557))
* load dashboard styles before first paint ([#654](https://github.com/lostb1t/remux/issues/654)) ([42bd273](https://github.com/lostb1t/remux/commit/42bd273636e4b1be1a82eba96af2d77877731594))
* make the bitrate test return random data of exactly the requested size ([ff64112](https://github.com/lostb1t/remux/commit/ff641127de42c03dcd00d311aad4fb9a4690e22e))
* only offer the media kind filter on a user's filters, not on collections ([5f71376](https://github.com/lostb1t/remux/commit/5f71376847168ee50875042a3b8494a231938dba))
* play 4K HEVC on LG webOS and Samsung Tizen TVs ([#677](https://github.com/lostb1t/remux/issues/677)) ([d3fcfaa](https://github.com/lostb1t/remux/commit/d3fcfaab3d4777aa0a77f06faef4b71a932a1bce))
* report why a WebDAV file could not be served instead of always 404 ([cf3e56c](https://github.com/lostb1t/remux/commit/cf3e56cba3edf3cf29ff54543d5f9c153475de6d))
* return MediaSources when an item is fetched by version id (fixes [#661](https://github.com/lostb1t/remux/issues/661)) ([872f03f](https://github.com/lostb1t/remux/commit/872f03f92ffce287badb498debb2473af3a1ef28))
* show external subtitles without a language and link them to their video ([#670](https://github.com/lostb1t/remux/issues/670)) ([3351c9f](https://github.com/lostb1t/remux/commit/3351c9fe2f0dcd5c6dc3aec72635bdc0b0e0f051))
* transcode audio the client can't play and keep surround channels (fixes [#636](https://github.com/lostb1t/remux/issues/636)) ([#644](https://github.com/lostb1t/remux/issues/644)) ([08c6e3c](https://github.com/lostb1t/remux/commit/08c6e3cf3da9fd15cb2cf3384a7ec9fdb3819a40))
* treat an empty meta from a Stremio addon as an unknown title ([#671](https://github.com/lostb1t/remux/issues/671)) ([6a1d873](https://github.com/lostb1t/remux/commit/6a1d873477ceb5c84817d8d417c013302bd810e2))
* use your own local subtitles and prefer them over provider ones ([#657](https://github.com/lostb1t/remux/issues/657)) ([b5fa933](https://github.com/lostb1t/remux/commit/b5fa933a4663031620fa2787cd1eb6525c2cdc82))


### Features

* let admins force the default library order for everyone ([#663](https://github.com/lostb1t/remux/issues/663)) ([d61a08e](https://github.com/lostb1t/remux/commit/d61a08e327c83bc0f5ab33379614e3880b5747a9))
* let clients see whether the library order is forced ([fbc6a62](https://github.com/lostb1t/remux/commit/fbc6a62eb8f538605a2c92f14b2ea12708bbdace))
* rank the streams in a group and optionally the groups themselves ([#672](https://github.com/lostb1t/remux/issues/672)) ([d9270da](https://github.com/lostb1t/remux/commit/d9270daa88966bedace888d8b42e2ff49071f2f9))
* remember the language you last chose for audio and subtitles ([#680](https://github.com/lostb1t/remux/issues/680)) ([5efb249](https://github.com/lostb1t/remux/commit/5efb24944ebfd11223e369173743a073acd62857))
* **sdks:** fetch recap and outro segments from IntroDB ([#660](https://github.com/lostb1t/remux/issues/660)) ([bdec31c](https://github.com/lostb1t/remux/commit/bdec31cf7a07653c1017dee9840082c9ea6152f2))
* show upcoming movies, shows and episodes in their own library ([#667](https://github.com/lostb1t/remux/issues/667)) ([eeb99fe](https://github.com/lostb1t/remux/commit/eeb99fec31ae9e1c820175c1542ceff7ed5fd229))


### Performance Improvements

* make loading libraries with an upcoming collection fast ([#669](https://github.com/lostb1t/remux/issues/669)) ([d2e1452](https://github.com/lostb1t/remux/commit/d2e1452d2e2c87fdf29377b2f467fcbc7b2ef3e9))

# [0.39.0](https://github.com/lostb1t/remux/compare/v0.38.2...v0.39.0) (2026-11-01)


### Bug Fixes

* keep secrets out of server logs ([18a0314](https://github.com/lostb1t/remux/commit/18a031442f2401eff6436735ba2280d2cae5869c))
* keep trying peer ports after rqbit 9 update ([d0b984b](https://github.com/lostb1t/remux/commit/d0b984b18a69c0912d905b7eec66b5c5f66fd130))
* let iOS seek and play music from Remux ([#655](https://github.com/lostb1t/remux/issues/655)) ([0e05e57](https://github.com/lostb1t/remux/commit/0e05e57ba61de8cc38ffb5c458010d01b974379c))
* play live TV in the browser instead of handing it the raw TS stream ([#650](https://github.com/lostb1t/remux/issues/650)) ([689aa19](https://github.com/lostb1t/remux/commit/689aa199dcf0b0be7d3e298b0cb8321dafc36025))
* send browser user agent for IPTV requests ([1306db4](https://github.com/lostb1t/remux/commit/1306db4619e7f39661cefcb28842f8cd4b73e29d))


### Features

* add an Eclipse music addon and fix playing its files ([#656](https://github.com/lostb1t/remux/issues/656)) ([73bfd7d](https://github.com/lostb1t/remux/commit/73bfd7dd8dad6b71218f23eebae1c72a88ae7c37))
* add dashboard server logs viewer ([#652](https://github.com/lostb1t/remux/issues/652)) ([c69b68c](https://github.com/lostb1t/remux/commit/c69b68c298e544589bff0c03dd069b3df6e64bf3))
* add Remux Web as a second web client with a default-client setting ([7425cf8](https://github.com/lostb1t/remux/commit/7425cf8dbfd8fe92e283a09cdd5cea7a5e42aa74))
* add watchlist and ignore marks with /Items filters ([e046433](https://github.com/lostb1t/remux/commit/e04643305389dbda7d32c646d305f367cf8ecf4b))
* save device profiles from session capabilities ([5920911](https://github.com/lostb1t/remux/commit/592091161a650dc8e48cefda0b7d78aba69dcbde))


### Performance Improvements

* respect item fields in list responses ([#651](https://github.com/lostb1t/remux/issues/651)) ([51c9a82](https://github.com/lostb1t/remux/commit/51c9a8244191be71edc53419157efc9436019fb2))
* start the played rollup from the user's play state ([#642](https://github.com/lostb1t/remux/issues/642)) ([3d5bcc1](https://github.com/lostb1t/remux/commit/3d5bcc1c4b117842751dcebf6c823f1052c698e3)), closes [#26](https://github.com/lostb1t/remux/issues/26)

## [0.38.2](https://github.com/lostb1t/remux/compare/v0.38.1...v0.38.2) (2026-10-24)


### Bug Fixes

* build Linux binaries on ubuntu-24.04 with baseline x86-64 C flags ([f7ed73b](https://github.com/lostb1t/remux/commit/f7ed73b0140467974997876a2a5c425850fc107d))

## [0.38.1](https://github.com/lostb1t/remux/compare/v0.38.0...v0.38.1) (2026-10-24)


### Bug Fixes

* only show studios that match the search term ([#648](https://github.com/lostb1t/remux/issues/648)) ([595e539](https://github.com/lostb1t/remux/commit/595e539a42631b92c66fd6fbe7b819375ae76bc3))
* rank an 8-bit stream tagged HDR as SDR ([72436b6](https://github.com/lostb1t/remux/commit/72436b6b4c819bab4449f1c489dad65406bd5b36))

# [0.38.0](https://github.com/lostb1t/remux/compare/v0.37.0...v0.38.0) (2026-10-24)


### Bug Fixes

* **addons:** merge search results from all search addons ([#629](https://github.com/lostb1t/remux/issues/629)) ([d0042ad](https://github.com/lostb1t/remux/commit/d0042ad9c7a9dc700bd5666a3b1aaccfbdb4b414))
* apply the user policy to item lookups and playback ([#617](https://github.com/lostb1t/remux/issues/617)) ([12ed17c](https://github.com/lostb1t/remux/commit/12ed17cc1f66419c6c7a059164a4ff82365e4841))
* find local music stored in Artist and Album folders ([#620](https://github.com/lostb1t/remux/issues/620)) ([78652f4](https://github.com/lostb1t/remux/commit/78652f40c4725db3947cb2ccab08d67357c8509d))
* honor IsFavorite on /Studios and /Genres ([#612](https://github.com/lostb1t/remux/issues/612)) ([b2fc549](https://github.com/lostb1t/remux/commit/b2fc5496703f8efb75fde23df01367b5185e9bfe))
* honor Season on show episode queries ([#615](https://github.com/lostb1t/remux/issues/615)) ([c671bda](https://github.com/lostb1t/remux/commit/c671bdad181d60b74697b2e7d784cdcce63c824f))
* keep an explicit ParentIndexNumber on show episode queries ([4f3a574](https://github.com/lostb1t/remux/commit/4f3a5743e086fe1d5a85b657a9350b0a2826f6f9))
* keep similar-title pages full under a user's policy ([588f242](https://github.com/lostb1t/remux/commit/588f2423f8e4c29b1fd7f7428241014b921c62d8))
* let old episodes of continuing series leave the refresh window ([#625](https://github.com/lostb1t/remux/issues/625)) ([46ea296](https://github.com/lostb1t/remux/commit/46ea29686b7e3ebe25f05ca2ace71349e54ec73d))
* limit /items to 250 results when no limit is given ([c9a1a98](https://github.com/lostb1t/remux/commit/c9a1a983d6903e0ca02ed20313651ca910002ab7))
* list the user's views on a bare /items request ([ba03f36](https://github.com/lostb1t/remux/commit/ba03f362c9a78c2d1d68242ff29857785247b26a))
* make the library task descriptions say what each task does ([07dcc1d](https://github.com/lostb1t/remux/commit/07dcc1d8cac7ca742bbfa863a327e58c6d7a8016))
* notify webhooks when an item is marked played from Streamyfin (fixes [#637](https://github.com/lostb1t/remux/issues/637)) ([#643](https://github.com/lostb1t/remux/issues/643)) ([8d46789](https://github.com/lostb1t/remux/commit/8d46789358778014f600ebfbc9799b59196d542a))
* **playback:** inherit series original language for episode default audio ([#621](https://github.com/lostb1t/remux/issues/621)) ([919ebf9](https://github.com/lostb1t/remux/commit/919ebf9f883ad0ac21cd75ea130927d6f458ff08))
* **probe:** don't submit or reuse probes of a different file than the listed release ([#628](https://github.com/lostb1t/remux/issues/628)) ([31c7228](https://github.com/lostb1t/remux/commit/31c722836d2c38faf0f6cf878be91c64562d7bb4))
* resolve a missing path id once per opendal scan, not once per file ([#632](https://github.com/lostb1t/remux/issues/632)) ([2747bbe](https://github.com/lostb1t/remux/commit/2747bbea3c73759584c3c99c5ec60d15cdd28d33))
* retry a timed-out addon meta fetch once before failing the item ([#631](https://github.com/lostb1t/remux/issues/631)) ([ede6069](https://github.com/lostb1t/remux/commit/ede60699216190c3e7808b8c41e5a6f0d38583a9))
* retry remuxdb metrics sync with backoff when the backend is down ([#624](https://github.com/lostb1t/remux/issues/624)) ([0d3fde4](https://github.com/lostb1t/remux/commit/0d3fde47fb3cd64e9d54981de2fac1ecef2d62f6))
* scan WebDAV paths from their own folder, not the share root ([#627](https://github.com/lostb1t/remux/issues/627)) ([838015f](https://github.com/lostb1t/remux/commit/838015f25c80c5afc73d6b7556a03262b4d98b60))
* skip addon videos that have no episode number ([#623](https://github.com/lostb1t/remux/issues/623)) ([9e49325](https://github.com/lostb1t/remux/commit/9e493253bd95feb01a34dd4962821ba061105289))
* stop test servers from importing TMDB catalogs at startup ([a02731e](https://github.com/lostb1t/remux/commit/a02731e5f997f1e0a4d331e0c9d496f4fb796e47))
* **stream:** treat aiostreams error clips and archives as dead in is_alive ([#622](https://github.com/lostb1t/remux/issues/622)) ([49bf567](https://github.com/lostb1t/remux/commit/49bf5679a384d9d32b8b4bf3ac5d91e9750a86b8))
* treat an empty addon meta response as no metadata, not an error ([#638](https://github.com/lostb1t/remux/issues/638)) ([0bf911d](https://github.com/lostb1t/remux/commit/0bf911d0d301128f1e00a9d1646a33078728deae))


### Features

* **sdks:** add playback, episodes and URL helpers for the web client ([8760ab1](https://github.com/lostb1t/remux/commit/8760ab14d0e731bd99acbeafcebdbde359777952))
* **tasks:** add Refresh Catalogs and Refresh File Indexes tasks ([#630](https://github.com/lostb1t/remux/issues/630)) ([4e15204](https://github.com/lostb1t/remux/commit/4e15204011c290067c1d8f90db51e13e288a5153))


### Performance Improvements

* back off nightly refresh for dormant series and movies ([#626](https://github.com/lostb1t/remux/issues/626)) ([5d78bec](https://github.com/lostb1t/remux/commit/5d78becd3b25540b1f8e91d287cc002489d6c33d))
* check relation kinds by primary key when replacing an item's people ([#641](https://github.com/lostb1t/remux/issues/641)) ([160c1d6](https://github.com/lostb1t/remux/commit/160c1d6d56d2c5eb62e010501ca57fb7e9bab073))
* look up a folder's indexed rows by path range instead of scanning a bucket ([4f5fcb3](https://github.com/lostb1t/remux/commit/4f5fcb378bd652ad58577c27c0f689cf466e1d9a))
* seek the relation index for person and studio filters ([#640](https://github.com/lostb1t/remux/issues/640)) ([d229677](https://github.com/lostb1t/remux/commit/d229677078c5bc3b73e5b6277b274f6076429fe1))
* skip unchanged top-level folders when rescanning WebDAV ([#633](https://github.com/lostb1t/remux/issues/633)) ([3e3e5ac](https://github.com/lostb1t/remux/commit/3e3e5acfee157f1474bbac61ed44202cdc810af6))
* sync RemuxDB metrics in daily and weekly tiers ([#634](https://github.com/lostb1t/remux/issues/634)) ([2386df0](https://github.com/lostb1t/remux/commit/2386df09bc2c022230b95c315e49f4584e572e1d))

# [0.37.0](https://github.com/lostb1t/remux/compare/v0.36.1...v0.37.0) (2026-10-17)


### Bug Fixes

* find subtitles for the exact release being played ([#609](https://github.com/lostb1t/remux/issues/609)) ([fbac093](https://github.com/lostb1t/remux/commit/fbac0930e92b0247002974404d1c5eb66bbe8fab))
* let user addons provide catalogs (fixes [#595](https://github.com/lostb1t/remux/issues/595)) ([#597](https://github.com/lostb1t/remux/issues/597)) ([76fdcff](https://github.com/lostb1t/remux/commit/76fdcff918e0ba9161b54dac3bd7c14ee0ea8580))
* make the unreachable manifest test independent of other tests ([bd4bb4c](https://github.com/lostb1t/remux/commit/bd4bb4ced8474f555b50f4f39cfb9b93447f1254))
* **media:** resolve dedupe winner chains before remapping to avoid uniq_media_relation conflicts ([#603](https://github.com/lostb1t/remux/issues/603)) ([e82d1f8](https://github.com/lostb1t/remux/commit/e82d1f8afb23a4ef694eb4b02c0364375cf2c9c8))
* play the version PlaybackInfo actually probed ([#602](https://github.com/lostb1t/remux/issues/602)) ([7738b2f](https://github.com/lostb1t/remux/commit/7738b2f9a645c751371b9138344bfd7cd619d708))
* re-resolve the tmdb id when TMDB returns 404 for it ([#596](https://github.com/lostb1t/remux/issues/596)) ([9071eea](https://github.com/lostb1t/remux/commit/9071eea38d6efd195acc280c001142cf957b8cf9))
* render mov_text subtitles at the video size when served as ASS (fixes [#599](https://github.com/lostb1t/remux/issues/599)) ([6ff664d](https://github.com/lostb1t/remux/commit/6ff664dbe4aa1c9ee074ef6206f74aa87d39a872))
* restore collection selection in smart collections and split out collection filters ([#601](https://github.com/lostb1t/remux/issues/601)) ([5c97fb4](https://github.com/lostb1t/remux/commit/5c97fb489c43d7592df2c4578a0da0db1142496a))
* show episodes' own rating instead of the weighted one (fixes [#611](https://github.com/lostb1t/remux/issues/611)) ([cdc2e52](https://github.com/lostb1t/remux/commit/cdc2e521de1290dc2a9134815a20b0ee3fa10cac))
* show full catalog names in filter chips and widen the filter editor (fixes [#591](https://github.com/lostb1t/remux/issues/591)) ([2a8bd19](https://github.com/lostb1t/remux/commit/2a8bd1942ba5770e99b996014a5f4a0a120816be))
* show the saved choice in addon dropdowns (fixes [#605](https://github.com/lostb1t/remux/issues/605)) ([44d9ebd](https://github.com/lostb1t/remux/commit/44d9ebd7ec541668a462bd6c03acad86425addc8))
* stop importing catalogs from user addons (fixes [#595](https://github.com/lostb1t/remux/issues/595)) ([f81ef87](https://github.com/lostb1t/remux/commit/f81ef872b03933ff2720b69119238dd886068e09))


### Features

* add subtitle, bitrate and cached filters to stream groups (fixes [#594](https://github.com/lostb1t/remux/issues/594), fixes [#541](https://github.com/lostb1t/remux/issues/541)) ([#600](https://github.com/lostb1t/remux/issues/600)) ([da0540d](https://github.com/lostb1t/remux/commit/da0540d49616fe30b538f4209273e80bd44178ac))


### Reverts

* let user addons provide catalogs ([#597](https://github.com/lostb1t/remux/issues/597)) ([55f679d](https://github.com/lostb1t/remux/commit/55f679dca5e64d4661f9e8e95b92c79cdd617309))

## [0.36.1](https://github.com/lostb1t/remux/compare/v0.36.0...v0.36.1) (2026-10-06)


### Bug Fixes

* stop collection policy filter from emptying content and library views ([740c1e1](https://github.com/lostb1t/remux/commit/740c1e195e779bac112ed759802bfd6c2d58d357))
* stop passing an HLS-only option to progressive HTTP inputs ([192ba70](https://github.com/lostb1t/remux/commit/192ba70c5e2ac5162e35083b4f08153c156cb0e3))

# [0.36.0](https://github.com/lostb1t/remux/compare/v0.35.1...v0.36.0) (2026-10-06)


### Bug Fixes

* chunk get_by_filter's per-record lookups under SQLite's variable limit ([#570](https://github.com/lostb1t/remux/issues/570)) ([d79d6f8](https://github.com/lostb1t/remux/commit/d79d6f8a6661345e2085f5fb0df1ffbeba5a260b))
* constrain NVENC H.264 output to 8-bit pixels ([#581](https://github.com/lostb1t/remux/issues/581)) ([f34c8d8](https://github.com/lostb1t/remux/commit/f34c8d84f835c41d847ebee11b374b860fd5d64a))
* detect extensionless HLS relay playlists again ([eb96fec](https://github.com/lostb1t/remux/commit/eb96fec50e5529687208c9e3f073adecb40f4785))
* honor transcoding and remuxing settings during playback ([#578](https://github.com/lostb1t/remux/issues/578)) ([a024179](https://github.com/lostb1t/remux/commit/a02417969100fecbefa5df6cda1d282d2b4a0986))
* keep addon settings available when manifests stall ([#540](https://github.com/lostb1t/remux/issues/540)) ([a392ccc](https://github.com/lostb1t/remux/commit/a392ccc8a7120becdc422c9edc0fb1a086998aa1))
* keep drag-and-drop order stable and add new items at the top ([#583](https://github.com/lostb1t/remux/issues/583)) ([576c3a0](https://github.com/lostb1t/remux/commit/576c3a06c90dd32b9fa6909f097018d8dbce3540))
* only extract subtitles from remote sources when allowed ([#565](https://github.com/lostb1t/remux/issues/565)) ([7c2fe31](https://github.com/lostb1t/remux/commit/7c2fe31f182137ea68bc06ebe6113bf9eff9e9a1))
* pin the right addon video when TMDB and IMDb number episodes differently ([#576](https://github.com/lostb1t/remux/issues/576)) ([2ad6675](https://github.com/lostb1t/remux/commit/2ad6675f12090b771c57e65692a268bc32a2eef7))
* put the 'No streams available' text back in the no-streams video ([888a18d](https://github.com/lostb1t/remux/commit/888a18db504f670fec119ec6941dfbf68477c406))
* stop sending addons requests their manifest rules out (fixes [#575](https://github.com/lostb1t/remux/issues/575)) ([#582](https://github.com/lostb1t/remux/issues/582)) ([78525e4](https://github.com/lostb1t/remux/commit/78525e4c59c70145c0fa1499197b0141e88f8a8c))
* use a library's default sort for recently added rows ([#585](https://github.com/lostb1t/remux/issues/585)) ([9f34d07](https://github.com/lostb1t/remux/commit/9f34d07ed1361d0f42b78dec5ecabc0996c60db0))


### Features

* add a per-addon setting to enable subtitle extraction for OpenDAL sources ([#580](https://github.com/lostb1t/remux/issues/580)) ([fee7275](https://github.com/lostb1t/remux/commit/fee7275e5610a0e1df5926f449aa9d7f42758b58))
* confirm before deleting a user in the dashboard ([a4e8d51](https://github.com/lostb1t/remux/commit/a4e8d51696ed50eaecce284e95329ebae9894589))
* probe local and WebDAV files when scanning ([#584](https://github.com/lostb1t/remux/issues/584)) ([fa1c4d9](https://github.com/lostb1t/remux/commit/fa1c4d917c11deae8edf516284242ca568bdbb85))
* support Stremio live TV catalogs ([#494](https://github.com/lostb1t/remux/issues/494)) ([81cb27a](https://github.com/lostb1t/remux/commit/81cb27a6b3fced00f83cb5eb800c12ef0795fb31))

## [0.35.1](https://github.com/lostb1t/remux/compare/v0.35.0...v0.35.1) (2026-09-30)


### Bug Fixes

* look up and submit RemuxDB episode probes by series id ([df73566](https://github.com/lostb1t/remux/commit/df735664540f0a157c5949e543aa563cbed7fe6e))

# [0.35.0](https://github.com/lostb1t/remux/compare/v0.34.0...v0.35.0) (2026-09-29)


### Bug Fixes

* accept case-insensitive boolean query values (fixes [#564](https://github.com/lostb1t/remux/issues/564)) ([f50c400](https://github.com/lostb1t/remux/commit/f50c4008f0ba1b1faecd4ef68faa1c944cf1a747))
* don't lose an item's People when POST /Items/{id} fails or is dropped ([#555](https://github.com/lostb1t/remux/issues/555)) ([0ee9795](https://github.com/lostb1t/remux/commit/0ee9795425fba860a587d4907aca471550cf3505))
* give VAAPI real GPU decode so HDR tone mapping doesn't lose color depth ([#562](https://github.com/lostb1t/remux/issues/562)) ([9903c26](https://github.com/lostb1t/remux/commit/9903c2611e3da229ba5973d2c814d81928993b63))
* honor manual collection order for Default sort ([#538](https://github.com/lostb1t/remux/issues/538)) ([37feb3e](https://github.com/lostb1t/remux/commit/37feb3e1cd55c36b742325d79f1f2c344eaacb25))
* honor PlaybackInfo bitrate and other fields sent as query params, not just body ([fa88d2e](https://github.com/lostb1t/remux/commit/fa88d2ed4d3a76d6e1a76ed29817b5d0d2a72312))
* index the DateCreated sort so /items/latest stops scanning media ([#553](https://github.com/lostb1t/remux/issues/553)) ([7621923](https://github.com/lostb1t/remux/commit/762192373a9c4a3fa5bacb04d639348127369a9b))
* only retry missing digital dates for movies in get_refreshable ([#572](https://github.com/lostb1t/remux/issues/572)) ([7973206](https://github.com/lostb1t/remux/commit/79732068a7d8b779cf82b31de66a1581414dfa31))
* populate item counts on genres and music genres ([#567](https://github.com/lostb1t/remux/issues/567)) ([05a17c7](https://github.com/lostb1t/remux/commit/05a17c75ca4d07d439916fba9201f769abe364ac))
* preserve Cast-locked Person relations on metadata refresh ([#547](https://github.com/lostb1t/remux/issues/547)) ([45a2ca2](https://github.com/lostb1t/remux/commit/45a2ca2cf2727ce04750c83019c346c980dfed1f))
* resolve playback fallbacks and select subtitles consistently ([#549](https://github.com/lostb1t/remux/issues/549)) ([d81e177](https://github.com/lostb1t/remux/commit/d81e177434461229110a82f506ebae18ce46501f))
* speed up filtering items by genre ([#568](https://github.com/lostb1t/remux/issues/568)) ([1d6908b](https://github.com/lostb1t/remux/commit/1d6908b513d4e0e6098e206f7433b8bad5d4f3f8))
* stop exposing provider stream URLs and credentials to non-admin clients (fixes [#557](https://github.com/lostb1t/remux/issues/557)) ([a430ea8](https://github.com/lostb1t/remux/commit/a430ea8d8bffc36a459c14c89e3ce7918cfa72ed))
* stop importcatalog from overwriting existing items with catalog stubs ([#554](https://github.com/lostb1t/remux/issues/554)) ([ebd0669](https://github.com/lostb1t/remux/commit/ebd06692296f6ae1c1689c42f989d2c4d4aad71f))
* stop the RemuxDB metrics sync from wiping certification ([c3bf033](https://github.com/lostb1t/remux/commit/c3bf0337acc80dcbee8a10a6dea172bcac4c8a89))
* throttle HEVC-copy sessions the same as H.264 ones ([#569](https://github.com/lostb1t/remux/issues/569)) ([9d9765c](https://github.com/lostb1t/remux/commit/9d9765cc97301951ff226ad08b30371adbe0cdde))
* **yt-dlp:** keep every audio format and offer the best first ([#546](https://github.com/lostb1t/remux/issues/546)) ([816aacb](https://github.com/lostb1t/remux/commit/816aacb935af72e4f5d920a245030e3dbac3f794))


### Features

* learn 4K playback capability per device ([#571](https://github.com/lostb1t/remux/issues/571)) ([bd749cb](https://github.com/lostb1t/remux/commit/bd749cb264808595285fe3a9f44dd1f481a78ef2))
* upgrade jellyfin-web to v12.1 with ElegantFin support ([#534](https://github.com/lostb1t/remux/issues/534)) ([e72bddd](https://github.com/lostb1t/remux/commit/e72bddddf83cf3c1807a341cdb88476ba6840b08))

# [0.34.0](https://github.com/lostb1t/remux/compare/v0.33.0...v0.34.0) (2026-09-24)


### Bug Fixes

* correct local search ordering and pagination ([c6db3b5](https://github.com/lostb1t/remux/commit/c6db3b567de3b5c1ac74730ec13e4c63e239baed))
* create collections via Jellyfin API ([#519](https://github.com/lostb1t/remux/issues/519)) ([5c907e8](https://github.com/lostb1t/remux/commit/5c907e8c3edacae188fa114563d75f060f000321))
* **dashboard:** clarify direct play proxy bypass ([8983020](https://github.com/lostb1t/remux/commit/89830204707178a8b19a434f3baacbca988b8078))
* exclude episodes from search (fixes [#517](https://github.com/lostb1t/remux/issues/517)) ([d4bd171](https://github.com/lostb1t/remux/commit/d4bd171584d72da8fa4f04e3deae61ad271f3e11))
* **ffmpeg:** avoid reconnecting at EOF ([a19af1b](https://github.com/lostb1t/remux/commit/a19af1b9ac7743c87db1bece361b966988b13c10))
* honor device profile conditions (fixes [#521](https://github.com/lostb1t/remux/issues/521)) ([#524](https://github.com/lostb1t/remux/issues/524)) ([ab396ec](https://github.com/lostb1t/remux/commit/ab396ec12215d6b1ce821fdb22910a907a471f50))
* keep HDR transcodes GPU-resident when burning in image subtitles on QSV ([#522](https://github.com/lostb1t/remux/issues/522)) ([a917aca](https://github.com/lostb1t/remux/commit/a917aca2cd1509c505168b620b9396c27f4b3723))
* name season 0 Specials and respect a locked season name on refresh (fixes [#499](https://github.com/lostb1t/remux/issues/499)) ([0e6f212](https://github.com/lostb1t/remux/commit/0e6f2120f8d157c13ac9077f6ba41fd361464acf))
* never submit filename-guessed probe data to remuxdb ([351344a](https://github.com/lostb1t/remux/commit/351344a2318fc4cdef38257b76ac6ac5a5347046))
* preserve movie titles with spelled-out parts ([5f89c55](https://github.com/lostb1t/remux/commit/5f89c55e8d12c9247996bcb03eca3476ed9d445b))
* preserve playback position after session eviction ([#532](https://github.com/lostb1t/remux/issues/532)) ([da012b7](https://github.com/lostb1t/remux/commit/da012b7c9285117f13493a0cfb8c0b2bc344993e))
* **shows:** speed up upcoming episode queries ([eb1790a](https://github.com/lostb1t/remux/commit/eb1790a460c1ad4052da4ffa2d76bea84ac0d1b2))
* stop stamping /shows/upcoming test fixtures at midnight ([63416d7](https://github.com/lostb1t/remux/commit/63416d7a758a9ed1477d7da215627266a1a038a3))
* stop the default startup library refresh from racing the items benchmark's fixture seeding ([c31516e](https://github.com/lostb1t/remux/commit/c31516ed7d26dfbbbd68c3b4b428b7c49d65261d))


### Features

* **collections:** add provider background colors ([#527](https://github.com/lostb1t/remux/issues/527)) ([4c53a85](https://github.com/lostb1t/remux/commit/4c53a8579a5e0c02a5905b93454b84022a22d14c))
* **dashboard:** add stremio addon configure links ([df8e753](https://github.com/lostb1t/remux/commit/df8e753cb4779dec3bfae75b9ec4d62b2204e43f))
* **dashboard:** unify streaming settings save ([c49d508](https://github.com/lostb1t/remux/commit/c49d5089dad96ee4a89de150db0d7e394a2fedc8))
* **dashboard:** use icon for addon configuration ([193e1a0](https://github.com/lostb1t/remux/commit/193e1a08578263a747f51634ea997323fea8898b))
* **images:** refine collection artwork layouts ([b06be42](https://github.com/lostb1t/remux/commit/b06be42d422fa4ba1b1c5e02d7f55179cd6a42d7))
* improve media source sorting across quality, HDR, bitrate, and cache status ([#544](https://github.com/lostb1t/remux/issues/544)) ([1e56cf2](https://github.com/lostb1t/remux/commit/1e56cf253a1a4c94274b5016645e758458c1f171))
* make IPTV channels and EPG programs searchable, always locally (fixes [#474](https://github.com/lostb1t/remux/issues/474)) ([838234f](https://github.com/lostb1t/remux/commit/838234f6fa57e5fe1e3a92b7d4b9567696b7b546))
* sort stream versions by device capability, quality, and release source ([#515](https://github.com/lostb1t/remux/issues/515)) ([6f56d92](https://github.com/lostb1t/remux/commit/6f56d9221d90bec5ac93b58b4e996b1b016e6c3b))

# [0.33.0](https://github.com/lostb1t/remux/compare/v0.32.0...v0.33.0) (2026-09-19)


### Bug Fixes

* **desktop:** actually apply HOST and PORT settings ([#506](https://github.com/lostb1t/remux/issues/506)) ([ea7c98f](https://github.com/lostb1t/remux/commit/ea7c98f17b05e4a8f9832f2b5934b92e8a4dee89))
* downgrade leftover RefreshLibrary batch log and lower meta_concurrency default to 14 ([012b4da](https://github.com/lostb1t/remux/commit/012b4dab7021eeb8ac49ff96fb1601bd3c043f14))
* make RefreshLibrary progress reflect real work and stop endless refresh of items with no digital date ([#513](https://github.com/lostb1t/remux/issues/513)) ([6a85197](https://github.com/lostb1t/remux/commit/6a851975cc16901dc6350c82d028c7e5087ba6d6))
* merge duplicate root media rows that collide on disjoint external ids ([660cc2f](https://github.com/lostb1t/remux/commit/660cc2f98bc7a082076cbb2afb3e224c916607b3))
* **ratings:** stop dropping critic ratings that RemuxDB only lists as a source ([#507](https://github.com/lostb1t/remux/issues/507)) ([7fa739c](https://github.com/lostb1t/remux/commit/7fa739c7e95138cc0162cc7fa6e45908de8d6290))
* set LastPlayedDate on playback start (fixes [#512](https://github.com/lostb1t/remux/issues/512)) ([676f9f2](https://github.com/lostb1t/remux/commit/676f9f211cdf5d4f8b17bff1124dde4df4b82dcf))
* stop collection Backdrop deriving from Primary, alias Thumb to it instead, and disable image resizing (fixes [#435](https://github.com/lostb1t/remux/issues/435)) ([22b42a4](https://github.com/lostb1t/remux/commit/22b42a477303331f530be758303ad7f6ee88b0a4))
* **streams:** improve dashboard page styling ([#502](https://github.com/lostb1t/remux/issues/502)) ([acae6fa](https://github.com/lostb1t/remux/commit/acae6fae6ee4f592489fb67a86889c4502c9063a))


### Features

* add Jellyfin's UserData sync endpoint ([#504](https://github.com/lostb1t/remux/issues/504)) ([de4a5da](https://github.com/lostb1t/remux/commit/de4a5dacb573cc54db071c97ee29ba81943ab00a))
* **config:** make the bind address configurable ([#505](https://github.com/lostb1t/remux/issues/505)) ([954dde4](https://github.com/lostb1t/remux/commit/954dde4f5e66b669b66d97c32561b20db94126a6))
* filter stream groups by addon (fixes [#508](https://github.com/lostb1t/remux/issues/508)) ([#511](https://github.com/lostb1t/remux/issues/511)) ([864c047](https://github.com/lostb1t/remux/commit/864c04702526a4a110106a6ad663287af803f7ec))


### Performance Improvements

* reduce memory use and stuck errors during library refresh ([#500](https://github.com/lostb1t/remux/issues/500)) ([480433e](https://github.com/lostb1t/remux/commit/480433ebde23515e195de40987c36b1a077fc72a))
* share 429 cooldowns and cap addon fetch timeouts ([#501](https://github.com/lostb1t/remux/issues/501)) ([48e8a88](https://github.com/lostb1t/remux/commit/48e8a88bc2f3266b37e56c6c743ee2ab1f38652d))
* stop RefreshPopularity from fully hydrating every media row ([d8dfe06](https://github.com/lostb1t/remux/commit/d8dfe06e0d5607e479bb8e844fa1bb6f9ed5a11a))
* trace, diagnose, and fix RefreshLibrary slowness ([#509](https://github.com/lostb1t/remux/issues/509)) ([8d5fe85](https://github.com/lostb1t/remux/commit/8d5fe85a01e0a9f25fdc39b0949ac081b9fe5aad))

# [0.32.0](https://github.com/lostb1t/remux/compare/v0.31.0...v0.32.0) (2026-09-16)


### Bug Fixes

* **addons:** refresh capabilities when config changes ([#480](https://github.com/lostb1t/remux/issues/480)) ([d296284](https://github.com/lostb1t/remux/commit/d2962844a4ef7249be470f6f9b12ab94ac52e83e))
* **ffmpeg:** only apply HTTP reconnect flags to HTTP inputs ([#478](https://github.com/lostb1t/remux/issues/478)) ([69b10d8](https://github.com/lostb1t/remux/commit/69b10d84dfe47607307c13e942694e7972f97304))
* **playback:** honor the probe fallback on the stream request that follows ([#464](https://github.com/lostb1t/remux/issues/464)) ([bf44efc](https://github.com/lostb1t/remux/commit/bf44efcacc0d6c76875dd22049e401e1cff14fd3))
* **playback:** pick HEVC sample-entry tag from the client's DeviceProfile ([#413](https://github.com/lostb1t/remux/issues/413)) ([31a31c2](https://github.com/lostb1t/remux/commit/31a31c2263e615902982415d446c196050a9b210))
* **playback:** serve mkv-source direct stream as-is to preserve HTTP Range support ([#440](https://github.com/lostb1t/remux/issues/440)) ([baa6502](https://github.com/lostb1t/remux/commit/baa6502c28eb6e41ab0d6d2320e7510e49b67f17))
* **search:** replace matched search results with the stored row wholesale ([#479](https://github.com/lostb1t/remux/issues/479)) ([ad896ee](https://github.com/lostb1t/remux/commit/ad896eeee74ef0c0dc34bc11b730baea207588f7))
* **sessions:** persist stop reports that arrive without a play session ([#463](https://github.com/lostb1t/remux/issues/463)) ([69790b7](https://github.com/lostb1t/remux/commit/69790b7b307d172e5df2314d9195b6bf16bc84d7))
* stop opendal-local .strm scan from deadlocking on URL collisions ([#467](https://github.com/lostb1t/remux/issues/467)) ([790ba7f](https://github.com/lostb1t/remux/commit/790ba7faf64a778d14374493de86d34bdd08d263))
* **torrent:** release torrents after their last playback user ([#476](https://github.com/lostb1t/remux/issues/476)) ([c177d11](https://github.com/lostb1t/remux/commit/c177d11f732fa4b9b269f94c759ae146406a9688))
* **users:** collapse a saved OrderedViews that matches the live default ([#489](https://github.com/lostb1t/remux/issues/489)) ([a4e4933](https://github.com/lostb1t/remux/commit/a4e4933ed451937a6084fdad94a71dd5f7d8b0fe))
* **webhooks:** include SeriesProviderIds in Episode/Season webhook payloads ([#487](https://github.com/lostb1t/remux/issues/487)) ([53842ca](https://github.com/lostb1t/remux/commit/53842ca9b00274216dda70a1413cb0e8df6e9e40))


### Features

* **streams:** make the stream groups page use the drag-and-drop list ([#496](https://github.com/lostb1t/remux/issues/496)) ([1b8a4b6](https://github.com/lostb1t/remux/commit/1b8a4b6341197b6740fc80b18c217356903a47c8))

# [0.31.0](https://github.com/lostb1t/remux/compare/v0.30.0...v0.31.0) (2026-09-11)


### Bug Fixes

* index symlinked files in opendal-local scan (fixes [#460](https://github.com/lostb1t/remux/issues/460)) ([#461](https://github.com/lostb1t/remux/issues/461)) ([34530c4](https://github.com/lostb1t/remux/commit/34530c4c7224827f58d2035cab0f5d59a965e6f3))
* **media:** dedupe sibling media_relations before remapping to avoid uniq_media_relation conflicts ([1fdd4f0](https://github.com/lostb1t/remux/commit/1fdd4f09bd4cae18b5bd7fa735c6bedc12e6cc92))


### Features

* unify next up with continue watching ([#458](https://github.com/lostb1t/remux/issues/458)) ([1ec8c0e](https://github.com/lostb1t/remux/commit/1ec8c0efb0f117e04f4b496e6799fba18ed79a21))

# [0.30.0](https://github.com/lostb1t/remux/compare/v0.29.0...v0.30.0) (2026-09-09)


### Bug Fixes

* allow media without IMDb mappings ([#453](https://github.com/lostb1t/remux/issues/453)) ([3d42431](https://github.com/lostb1t/remux/commit/3d424312c1efe8711cdf67886ee0a88bbcceba90))
* **auth:** decode Authorization header bytes lossily instead of rejecting on non-ASCII (fixes [#397](https://github.com/lostb1t/remux/issues/397)) ([5fe4997](https://github.com/lostb1t/remux/commit/5fe49970b3e1d16f9646a37b98997cf308cdef21))
* box search-result resolve chain to prevent stack overflow on playback ([7e2a9cb](https://github.com/lostb1t/remux/commit/7e2a9cb7bcdea26b6179a3f02e9c1692d8b45a80))
* box search-result resolve chain to prevent stack overflow on playback ([96e3512](https://github.com/lostb1t/remux/commit/96e35121b0ff92cedeef500b36980c791b8ea425))
* catalog membership dropped after id dedup, and empty promoted collection groups hidden ([5c2ea46](https://github.com/lostb1t/remux/commit/5c2ea4679c6f04aaf64de17ee54a608477d1004b)), closes [#426](https://github.com/lostb1t/remux/issues/426) [#414](https://github.com/lostb1t/remux/issues/414) [#425](https://github.com/lostb1t/remux/issues/425)
* **ci:** bump dioxus-cli pin to match the dioxus library version (0.7.9) ([88dbacd](https://github.com/lostb1t/remux/commit/88dbacd736154d69dddc687e4a82f839533fb73d))
* **ci:** pin dioxus-cli install to its own lockfile ([fbceb3d](https://github.com/lostb1t/remux/commit/fbceb3d9ab9cb3f40878b65e96d9df64e969e680))
* **collections:** show poster configurator again after deleting a GIF ([#452](https://github.com/lostb1t/remux/issues/452)) ([7f6cefd](https://github.com/lostb1t/remux/commit/7f6cefdd693db68180ae68430444739fb84a6723))
* **collections:** skip image configurator pipeline for GIF posters ([#437](https://github.com/lostb1t/remux/issues/437)) ([9f05c16](https://github.com/lostb1t/remux/commit/9f05c16299f195e4f59621de32026ed881a9261d))
* **dashboard:** hide delete button for system addons ([558df98](https://github.com/lostb1t/remux/commit/558df986f07a51c46224cae65bf384b0b5d3ca4d))
* **dashboard:** show all collections in the collection-id filter picker ([#423](https://github.com/lostb1t/remux/issues/423)) ([54025bc](https://github.com/lostb1t/remux/commit/54025bce972e33dd904994aeaee34d57c0d349ea))
* **db:** match media identity on external ids instead of derived uuids ([#418](https://github.com/lostb1t/remux/issues/418)) ([cd28bc2](https://github.com/lostb1t/remux/commit/cd28bc2afa0c92eadec7657db6078fde4c78167f))
* enrich season and episode external IDs from TMDB ([#451](https://github.com/lostb1t/remux/issues/451)) ([4e32a75](https://github.com/lostb1t/remux/commit/4e32a75dac146619f14cd318b76cc418866c4d42))
* hide empty subcollection groups ([#420](https://github.com/lostb1t/remux/issues/420)) ([6cd80e7](https://github.com/lostb1t/remux/commit/6cd80e727fd6193fb7421f9e99dcc98402ab0619))
* **images:** fix TMDB image-language filter and synthesize Thumb from Backdrop+Logo ([#444](https://github.com/lostb1t/remux/issues/444)) ([56733ec](https://github.com/lostb1t/remux/commit/56733ec2705632d67fa09c5db30bf0e7a3d97977))
* **items:** tailor metadata editor content-type and external-id fields to item kind ([#454](https://github.com/lostb1t/remux/issues/454)) ([9876612](https://github.com/lostb1t/remux/commit/9876612c20f211bf5238e9c5671091c66d1bebdd))
* **media:** prevent duplicate movie/series rows from concurrent metadata imports ([#457](https://github.com/lostb1t/remux/issues/457)) ([e7ea136](https://github.com/lostb1t/remux/commit/e7ea136acb1750d54396c3f973c5aea14168c82f))
* **media:** scope external-id unique indexes to movie/series/tv_program ([64850e0](https://github.com/lostb1t/remux/commit/64850e0420c9b5fffc23110990affb5cd5a729b5))
* **playback:** resolve item ids used as MediaSourceId instead of serving no-streams placeholder ([#432](https://github.com/lostb1t/remux/issues/432)) ([2b151b3](https://github.com/lostb1t/remux/commit/2b151b388420814a365ba46557506bae8bbf3ca2))
* probe uncached P2P streams ([#422](https://github.com/lostb1t/remux/issues/422)) ([1e6a9ea](https://github.com/lostb1t/remux/commit/1e6a9ea2888289050eb3bcddf854b96527d0fab5))
* **refresh:** adopt refreshed_at when re-matching existing episodes/seasons ([25e3785](https://github.com/lostb1t/remux/commit/25e3785c30bbe487a6e9556f3839e5a1790abb89))
* **remuxdb:** submit HTTP debrid probes with preserved torrent identity ([#427](https://github.com/lostb1t/remux/issues/427)) ([e43e6e6](https://github.com/lostb1t/remux/commit/e43e6e68d32b03b731269bcce898740e126b8915))
* return language-neutral TMDB backdrops ([#431](https://github.com/lostb1t/remux/issues/431)) ([5b59ccb](https://github.com/lostb1t/remux/commit/5b59ccb8585d3bb7238bf9bc8525508bcfa50adf))
* stop collection image preview from persisting changes, scope poster selection to the collection ([80b3114](https://github.com/lostb1t/remux/commit/80b31144de62aeb582a76e45ffa65d1868fd3780))
* **stream:** never redirect clients to internal-only stream hosts ([#429](https://github.com/lostb1t/remux/issues/429)) ([d3fb57b](https://github.com/lostb1t/remux/commit/d3fb57b03d041114d449c6091aeebeda8982bf27))
* **subtitles:** add ffmpeg reconnect flags for remote subtitle extraction (fixes [#434](https://github.com/lostb1t/remux/issues/434)) ([3624c1e](https://github.com/lostb1t/remux/commit/3624c1eaea2f7d54998c533aabc32e83cc699560))
* **test:** stop sharing external ids in the duplicate-item stream test ([2b9a424](https://github.com/lostb1t/remux/commit/2b9a424d8be1a63e8fe1de86dbbc0915505ce091))
* **tmdb:** use a short default retry-after when TMDB omits the 429 header ([#456](https://github.com/lostb1t/remux/issues/456)) ([4a296aa](https://github.com/lostb1t/remux/commit/4a296aa995d3ee67ef4cf606f9af35c5dfd47538))
* user policy collection filter (hide collections from browse views) ([#424](https://github.com/lostb1t/remux/issues/424)) ([fce6350](https://github.com/lostb1t/remux/commit/fce635020d234ce24057dfcc876277b9904a15b3))


### Features

* add configurable playback webhooks ([#433](https://github.com/lostb1t/remux/issues/433)) ([61b121f](https://github.com/lostb1t/remux/commit/61b121f3232a2d361c1b18877d2f67ad19166b33))
* **collections:** add None image layout, rename Poster Layout/Overlay to Layout/Overlay ([f192afa](https://github.com/lostb1t/remux/commit/f192afa5756ae822c87598db356c800cf336cf47))
* **collections:** image configurator ([#405](https://github.com/lostb1t/remux/issues/405)) ([6fcd41b](https://github.com/lostb1t/remux/commit/6fcd41b04990bcbb9f4c49e97b949ca8ed368fa0))
* **dashboard:** expose per-user webhook targeting via multiselect ([#441](https://github.com/lostb1t/remux/issues/441)) ([d872f07](https://github.com/lostb1t/remux/commit/d872f0752a88c9017b68796b81fbd7df6efec1d9))
* **dashboard:** expose send-all-properties, trim-whitespace, skip-empty-body toggles ([#443](https://github.com/lostb1t/remux/issues/443)) ([4955b92](https://github.com/lostb1t/remux/commit/4955b9244269df45e0841ab7e6a14a92a0f7f34e))
* honor AnyProviderIdEquals for TMDB/IMDb/TVDB lookups ([#419](https://github.com/lostb1t/remux/issues/419)) ([673d9c2](https://github.com/lostb1t/remux/commit/673d9c2ae73d9094f3c371beabf0637fe3d65e6e))
* **stremio:** keep the tvdb id an episode arrives with ([#442](https://github.com/lostb1t/remux/issues/442)) ([823e3f3](https://github.com/lostb1t/remux/commit/823e3f3283555eb08c7dfdeb7ffbc6271da4546f))


### Performance Improvements

* speed up metadata refresh ([#459](https://github.com/lostb1t/remux/issues/459)) ([75561a4](https://github.com/lostb1t/remux/commit/75561a497863fd7a317dd8fc51ed1536769b16ca))

# [0.29.0](https://github.com/lostb1t/remux/compare/v0.28.1...v0.29.0) (2026-09-03)


### Bug Fixes

* **db:** timeout get_by_filter after 30s instead of hanging on lock contention ([9d5339b](https://github.com/lostb1t/remux/commit/9d5339b87025c9cc4940e4cc0dce7226adc22d16))
* **playback:** audio codec profile failures no longer force video re-encode ([76567e2](https://github.com/lostb1t/remux/commit/76567e219b901a2965801966efe8fb9eaedf7e1e))
* **playback:** evaluate codec profiles for every direct play candidate ([#406](https://github.com/lostb1t/remux/issues/406)) ([979a166](https://github.com/lostb1t/remux/commit/979a1660aed3cc5d7c4b6a6bb5d24d7974d04785))
* scope smart collection genres to matching items ([#404](https://github.com/lostb1t/remux/issues/404)) ([8ebc1c3](https://github.com/lostb1t/remux/commit/8ebc1c3638d6f3f0654b633b943ceac0b408a8ef))
* **sdks:** honor Retry-After on 429 instead of retrying on a blind backoff curve ([#415](https://github.com/lostb1t/remux/issues/415)) ([0f4b028](https://github.com/lostb1t/remux/commit/0f4b02828538f2b12eeab61eaf3b840e7594dfc2))
* **sdks:** log retry attempts at debug instead of warn ([af4948f](https://github.com/lostb1t/remux/commit/af4948fb88251fd902c5d94b29f72a411acf83ad))
* **transcode:** SW decode fallback when VPP tonemap can't survive subtitle burn-in ([#408](https://github.com/lostb1t/remux/issues/408)) ([6bc53fe](https://github.com/lostb1t/remux/commit/6bc53fe1b91af32f253427a2130a13c78b1e09dd))


### Features

* **dashboard:** add favicon ([#394](https://github.com/lostb1t/remux/issues/394)) ([b631c83](https://github.com/lostb1t/remux/commit/b631c836f64446bf01c1c2ef83c76c3e3138ad9f))
* **items:** fall back to filename-guessed media info on item details ([#409](https://github.com/lostb1t/remux/issues/409)) ([88fd1ad](https://github.com/lostb1t/remux/commit/88fd1ad4f82c00e58880842133187ca4bf29d56c))
* **playlists:** add ownership, public visibility, and admin collection management ([#401](https://github.com/lostb1t/remux/issues/401)) ([d672efd](https://github.com/lostb1t/remux/commit/d672efd812ab0839e5862c578c4800043de78e06))
* **probe:** tag probe_data with its origin (ffprobe/remuxdb/filename-guess) ([#410](https://github.com/lostb1t/remux/issues/410)) ([149917c](https://github.com/lostb1t/remux/commit/149917c130ac28967e2dc06f6f7d8af2fd2d2f6f))
* **shows:** implement /shows/upcoming ([#398](https://github.com/lostb1t/remux/issues/398)) ([3c680ad](https://github.com/lostb1t/remux/commit/3c680ad2308433a3c22c6d3f11c4fad6e6079ae5))

## [0.28.1](https://github.com/lostb1t/remux/compare/v0.28.0...v0.28.1) (2026-08-31)


### Bug Fixes

* **betterposters:** use preferred_metadata_language instead of per-addon language setting ([6eab756](https://github.com/lostb1t/remux/commit/6eab756e2105abad1d97144835a9484629b88ab8))
* **web:** move docspinner css to patch; drop trackSelections override ([5bd649f](https://github.com/lostb1t/remux/commit/5bd649f31ac00c8d02c80fb803753814c8a2c177))

# [0.28.0](https://github.com/lostb1t/remux/compare/v0.27.0...v0.28.0) (2026-08-31)


### Bug Fixes

* accept trailing slash for items search route ([#368](https://github.com/lostb1t/remux/issues/368)) ([0035731](https://github.com/lostb1t/remux/commit/003573186cc90f426f5d8e6d41726111dfd6ac7b))
* **api:** improve Jellyfin API and DTO compatibility for Roku ([#365](https://github.com/lostb1t/remux/issues/365)) ([3dbdc98](https://github.com/lostb1t/remux/commit/3dbdc98c35e29bf87ee7bcafc74d2cb7193a4926))
* **api:** scope UserViews child-counts to requesting user ([#389](https://github.com/lostb1t/remux/issues/389)) ([66d5274](https://github.com/lostb1t/remux/commit/66d52748eb826b30832ff07c84fd7a040ed71e4e))
* **betterposters:** add hyphen separator before quality/age suffix on bare poster path ([c9bae48](https://github.com/lostb1t/remux/commit/c9bae488b837107393f26bd263a4ad65d32f21e1))
* **betterposters:** seed form with option defaults; drop season/episode types ([3e081f4](https://github.com/lostb1t/remux/commit/3e081f4178b47fda02abc1cc4a8b60cd2e5b5123))
* **ci:** run merge-docker when desktop jobs are skipped ([97f4805](https://github.com/lostb1t/remux/commit/97f480535e8ec606555246ca1d0faafed1bf2b15))
* **dashboard:** convert remaining checkboxes to Switch ([51bed29](https://github.com/lostb1t/remux/commit/51bed297ae1fa3cca36c6a3291b62ee328ea22d5))
* **dashboard:** match toggle-description style to field-hint ([e9d71d6](https://github.com/lostb1t/remux/commit/e9d71d6dafe353623a296560efe2d61e274fedcd))
* **db:** parental rating falls back to series rating for episodes ([#393](https://github.com/lostb1t/remux/issues/393)) ([a059bd0](https://github.com/lostb1t/remux/commit/a059bd0cc7f2bf928a69e2547a8a8cfb65f72cec))
* **db:** watched smart collection crash + perf (fixes [#384](https://github.com/lostb1t/remux/issues/384)) ([#387](https://github.com/lostb1t/remux/issues/387)) ([ec0ee98](https://github.com/lostb1t/remux/commit/ec0ee98904332c4fa1b4fd235698bba77c169a20))
* **items:** recursive episode query under smart collection scopes via grandparent ([#391](https://github.com/lostb1t/remux/issues/391)) ([fba8d08](https://github.com/lostb1t/remux/commit/fba8d0822f154ec7416c33f4c9754bedcd53167c))
* **jellyfin-import:** fix auth, paginate user items, and resolve episode states positionally ([#270](https://github.com/lostb1t/remux/issues/270)) ([0fb6a75](https://github.com/lostb1t/remux/commit/0fb6a75f92c04503719add7ae50fc46d3c61cfa9))
* **music:** resolve search clicks to the clicked item, add artist art… ([#326](https://github.com/lostb1t/remux/issues/326)) ([702b61a](https://github.com/lostb1t/remux/commit/702b61a680b586150ed23f850531acd1c751242f))
* **p2p:** live-toggle TorrentManager on p2p_enabled setting change ([#358](https://github.com/lostb1t/remux/issues/358)) ([f5f2fae](https://github.com/lostb1t/remux/commit/f5f2fae3ca6d8b855acdab6e4066d5050b27acf6))
* **playback:** avoid forcing transcode for direct-playable containers ([#366](https://github.com/lostb1t/remux/issues/366)) ([f625b70](https://github.com/lostb1t/remux/commit/f625b7000e091b95d241ac3be0b10316aa88ed89))
* **playback:** normalize copied HLS VOD audio ([#372](https://github.com/lostb1t/remux/issues/372)) ([34997a4](https://github.com/lostb1t/remux/commit/34997a418c4c58260a95d27290c027b812d073d1))
* **playback:** support extensionless HLS segments ([#373](https://github.com/lostb1t/remux/issues/373)) ([4eeb7ad](https://github.com/lostb1t/remux/commit/4eeb7adc959fdd5095b9c40b13fe07a08a099634))
* reduce remuxdb probe timeout from 10s to 5s ([e1ce158](https://github.com/lostb1t/remux/commit/e1ce15895067a4496f26d28567a47566c1640e4a))
* **sdks:** redact ClientError endpoint/body via Secret<T> (closes [#374](https://github.com/lostb1t/remux/issues/374)) ([0da09f0](https://github.com/lostb1t/remux/commit/0da09f045d2bc658120bf22b177f9cd1d936b4e4))
* **signals:** clamp backoff exponent, propagate db errors in media tracker ([cda36af](https://github.com/lostb1t/remux/commit/cda36af28175922506b45a102e89011627f36265))
* skip addons without meta resource in get_direct_children (fixes [#377](https://github.com/lostb1t/remux/issues/377)) ([354ad11](https://github.com/lostb1t/remux/commit/354ad11bd8534adce5b60e0e896c99a00cb67ec9))
* **web:** adjust ElegantFin mobile logo top to 25vh ([60e4bd2](https://github.com/lostb1t/remux/commit/60e4bd28dff9aa7c3e36f19309fde7f970487799))
* **web:** adjust ElegantFin mobile logo top to 27vh ([05a2078](https://github.com/lostb1t/remux/commit/05a20783117715b717426b8f7538244f3fc5dc78))
* **web:** apply detailLogo top offset globally ([6f31081](https://github.com/lostb1t/remux/commit/6f310811fb40c02856b9ecc011bb6e66b846d092))
* **web:** pull ElegantFin mobile logo above play button ([1c84ffa](https://github.com/lostb1t/remux/commit/1c84ffa64f07b5275a5ef483fd3e1f2b976f88d3))


### Features

* add BetterPosters meta addon ([#382](https://github.com/lostb1t/remux/issues/382)) ([e3c2040](https://github.com/lostb1t/remux/commit/e3c20405163d9c64306a04845f14e26403bd8162))
* **addons:** match service_filter against streamData.addon name ([3bc47b4](https://github.com/lostb1t/remux/commit/3bc47b4e30c2a9a1afd078f720f708706a803712))
* **dashboard:** replace all checkboxes with Switch component ([a25e36a](https://github.com/lostb1t/remux/commit/a25e36ab4fd8c37f8a88b89672ecb2c25fa87059))
* **dashboard:** show addon description on existing addon cards ([34bec9d](https://github.com/lostb1t/remux/commit/34bec9dd31af0c65f1f54ad513ca5f162d6c218e))
* drag and drop polish ([#359](https://github.com/lostb1t/remux/issues/359)) ([278ef3b](https://github.com/lostb1t/remux/commit/278ef3b674e9a2e06a14a47f6af74dcfe571e15f))
* **images:** implement RemoteImages/Download endpoint ([#361](https://github.com/lostb1t/remux/issues/361)) ([ee59112](https://github.com/lostb1t/remux/commit/ee59112b0edfdfb2c9c0640c0318a13d1aa45243))
* introduce signal system ([#371](https://github.com/lostb1t/remux/issues/371)) ([ef0e40f](https://github.com/lostb1t/remux/commit/ef0e40ffdfb6dd48a02f6ca84c19da07315e92fa))
* move healthcheck to dockerfile ([#383](https://github.com/lostb1t/remux/issues/383)) ([619adec](https://github.com/lostb1t/remux/commit/619adec9e045613a9490ecb83ac0d9ca64ed161a))
* up remote sub count to 10 per language ([5d75fb0](https://github.com/lostb1t/remux/commit/5d75fb025152ed7a4ef4a2743e2eef8f63b6bb14))
* **web:** hide card listing play button overlay via CSS patch ([3808f9c](https://github.com/lostb1t/remux/commit/3808f9cafd5aff18d40349526f8ab8cbda62a399))


### Performance Improvements

* **db:** replace correlated EXISTS with non-correlated IN for played filter ([#396](https://github.com/lostb1t/remux/issues/396)) ([e82c9b1](https://github.com/lostb1t/remux/commit/e82c9b1f5b4277ac826dbc59975ce137ebc5e48d))


### Reverts

* remove detailLogo top override from CSS patch ([f737acd](https://github.com/lostb1t/remux/commit/f737acdf3a93fc3b00c02ec2a7d069ad73f55d13))

# [0.27.0](https://github.com/lostb1t/remux/compare/v0.26.0...v0.27.0) (2026-08-27)


### Bug Fixes

* **api:** add GET+POST .../delete action routes for unfavorite and unplayed ([#329](https://github.com/lostb1t/remux/issues/329)) ([30175d9](https://github.com/lostb1t/remux/commit/30175d97254e625d1fa2efacee7a163891712f2e))
* **api:** honor per-user view filtering in /UserViews (fixes [#307](https://github.com/lostb1t/remux/issues/307)) ([7f41366](https://github.com/lostb1t/remux/commit/7f4136601531afe8782dea39591b595d3c60e526))
* **api:** playlist filtering, uuid format consistency and album runtime ([#260](https://github.com/lostb1t/remux/issues/260)) ([08abacd](https://github.com/lostb1t/remux/commit/08abacd24e9fa8fd89d3f547f3255e7985599be4))
* apply query macro to structs ([#327](https://github.com/lostb1t/remux/issues/327)) ([8bf436e](https://github.com/lostb1t/remux/commit/8bf436ed61d192e8b02027e28e212e28736ec4f9))
* **ci:** restore server compilation and formatting ([#295](https://github.com/lostb1t/remux/issues/295)) ([2a7d680](https://github.com/lostb1t/remux/commit/2a7d680b34780e675b65de6bc2a0069cbcf47ef3))
* **collections:** use parent_id for group container add/remove ([#320](https://github.com/lostb1t/remux/issues/320)) ([c50dc9d](https://github.com/lostb1t/remux/commit/c50dc9deb79ee813ddb89d28546dd168b7522ee2))
* **desktop:** statically link liblzma to remove Homebrew runtime dependency on macOS ([0e4a4ba](https://github.com/lostb1t/remux/commit/0e4a4baea0cdcabb8426c5569b8ecc87c9639735))
* **filters:** roll up episode plays to series for Watched smart collections ([#354](https://github.com/lostb1t/remux/issues/354)) ([a5828e4](https://github.com/lostb1t/remux/commit/a5828e42e735561bcfff591d203e7ec6fe6fc1ac))
* include filename stem in PlaybackInfo MediaSource path ([#352](https://github.com/lostb1t/remux/issues/352)) ([21e9a21](https://github.com/lostb1t/remux/commit/21e9a21850fdf8ec918e9f32691b4dc1fd390c52))
* **items:** correct episode sort order for Android TV (fixes [#342](https://github.com/lostb1t/remux/issues/342)) ([9f7d1d2](https://github.com/lostb1t/remux/commit/9f7d1d2c259df7cf5bfcd691cd1910b1a38e8ff6))
* **playback:** force AAC for TS-incompatible audio codecs and fix remuxdb stream indexing ([79774bc](https://github.com/lostb1t/remux/commit/79774bc6311a08b7a708eb36b8b7878616b15dbb))
* **playback:** prefer item language for stream defaults ([#289](https://github.com/lostb1t/remux/issues/289)) ([7e6769c](https://github.com/lostb1t/remux/commit/7e6769c892a7be4ce2869ed29d43103adf4c9712))
* **playback:** replace 20s no-streams placeholder with 10-hour video ([76fa176](https://github.com/lostb1t/remux/commit/76fa1767a4ac9bc7a9abcff9edcb2ef6f23b1785))
* **playback:** skip streamOptions deserialization, advertise dtsh for DTS audio in HLS ([4087035](https://github.com/lostb1t/remux/commit/408703573accade0b6b745e7ca5794718a0b4d2d))
* preserve episode/season progress and watched state across a library purge ([#249](https://github.com/lostb1t/remux/issues/249)) ([f5bac48](https://github.com/lostb1t/remux/commit/f5bac48b64ab38804a3316ac6544c17de1d118b8))
* **sdks:** gate cache middleware to native to fix WASM dashboard build ([4db6184](https://github.com/lostb1t/remux/commit/4db6184b88c2a27a9a80557b6fbce130db2b08af))
* **server:** preserve keyed locks across queued waiters ([#296](https://github.com/lostb1t/remux/issues/296)) ([283be1c](https://github.com/lostb1t/remux/commit/283be1cf286bf1cd0764e6d372d7e1778f59af9c))
* **server:** stop advertising unsupported SyncPlay ([#301](https://github.com/lostb1t/remux/issues/301)) ([24d8200](https://github.com/lostb1t/remux/commit/24d820074ce942c19461fae1fd3eb09ff6526409))
* **store:** make Store::insert atomic using moka entry API (fixes [#353](https://github.com/lostb1t/remux/issues/353)) ([a9c1529](https://github.com/lostb1t/remux/commit/a9c15299edc3db257d8afefd0847127dc4771ec5))
* **stremio:** derive end_date from episodes when releaseInfo is absent (fixes [#340](https://github.com/lostb1t/remux/issues/340)) ([d104d79](https://github.com/lostb1t/remux/commit/d104d797bd3360175536482e8d67b281cfd765c9))
* **stremio:** infer ended status and end_date from releaseInfo ([#335](https://github.com/lostb1t/remux/issues/335)) ([6b57800](https://github.com/lostb1t/remux/commit/6b57800e83df0ccdbde4559491914debe51b5113))
* **subtitles:** expose matching torrent sidecars ([#278](https://github.com/lostb1t/remux/issues/278)) ([636c203](https://github.com/lostb1t/remux/commit/636c20351000ea953bcf3fa6197dd26782d308f9))
* **subtitles:** normalize WebVTT timestamp separators ([#290](https://github.com/lostb1t/remux/issues/290)) ([a0398cc](https://github.com/lostb1t/remux/commit/a0398ccb26e76c6d3801b4a1b01499a2ce79a890))
* **torrent:** preserve bundle files during stream deduplication ([#299](https://github.com/lostb1t/remux/issues/299)) ([f948c32](https://github.com/lostb1t/remux/commit/f948c323f5a0e6e7dc6bf7e48acaee12dc9b8009))
* **torrent:** validate persisted tracker URLs ([#297](https://github.com/lostb1t/remux/issues/297)) ([4d1134a](https://github.com/lostb1t/remux/commit/4d1134a19431ff6cc3d4e01982f0d4d7694f2c06))
* **web:** allow static file requests through to ServeDir regardless of Accept header ([0b0663d](https://github.com/lostb1t/remux/commit/0b0663d1ff0fe361bb70c0a2a81d8cc0584fe1c8))
* **web:** make header controls clickable on webOS ([#300](https://github.com/lostb1t/remux/issues/300)) ([9906080](https://github.com/lostb1t/remux/commit/99060806564aaccab587c24b747625981a8f2e24))
* **web:** preserve sources for direct item fetches ([#292](https://github.com/lostb1t/remux/issues/292)) ([e7ae7f9](https://github.com/lostb1t/remux/commit/e7ae7f9d3a60bfd0c510de23fce294a88dc5895a))
* **web:** return 404 for unknown routes instead of serving SPA html ([52c0ca1](https://github.com/lostb1t/remux/commit/52c0ca1ca0801cde7edaa9acb62e65b02601da89))
* **web:** serve client under /web with trailing-slash redirects ([#346](https://github.com/lostb1t/remux/issues/346)) ([e652ccc](https://github.com/lostb1t/remux/commit/e652ccc0d386c48c2b42d3b9e289e00d1a79d03f))


### Features

* **collections:** make ui elements draggable ([#286](https://github.com/lostb1t/remux/issues/286)) ([#293](https://github.com/lostb1t/remux/issues/293)) ([78b5189](https://github.com/lostb1t/remux/commit/78b5189ac73fc483914a9fbeb9922eab8ca137e5))
* **dashboard:** add DatePlayed as a collection default sort option ([eca7ede](https://github.com/lostb1t/remux/commit/eca7edec5db20a0083d9bd0e5bce631e7f3807c9))
* **filters:** add Favorite filter rule ([#315](https://github.com/lostb1t/remux/issues/315)) ([ce72cac](https://github.com/lostb1t/remux/commit/ce72cacc6234fb33bf324001e05ea04f8ac4fdf4))
* **filters:** add MediaKind filter rule and apply policy to live TV endpoints (fixes [#344](https://github.com/lostb1t/remux/issues/344)) ([#348](https://github.com/lostb1t/remux/issues/348)) ([df1fdc1](https://github.com/lostb1t/remux/commit/df1fdc19ae6962267f31458bef0d32c809e4558c))
* **filters:** add Watched filter rule ([#334](https://github.com/lostb1t/remux/issues/334)) ([f68a8ba](https://github.com/lostb1t/remux/commit/f68a8bac53d514ae6a4735a0c8305df7d87e7a30))
* **migrations:** seed Probe Segments and IntroDb addons by default ([5a095c4](https://github.com/lostb1t/remux/commit/5a095c4efe2ca71a8d02dcb7f6c0a9497349d521))
* **playback:** enforce audio/remux/media-playback policy flags ([#310](https://github.com/lostb1t/remux/issues/310)) ([6a950ee](https://github.com/lostb1t/remux/commit/6a950ee5f012f1b86161da5e76ff05d37991ec8e))
* **probe:** HEAD-check cached streams, fall through to fallback on dead URL ([#328](https://github.com/lostb1t/remux/issues/328)) ([86aad12](https://github.com/lostb1t/remux/commit/86aad12672dbae76bf92934702f2f5898a960ad9))
* **sdks:** add configurable retry middleware via reqwest-retry ([#324](https://github.com/lostb1t/remux/issues/324)) ([de32633](https://github.com/lostb1t/remux/commit/de32633bdb3aee7bca84114993a4773a146b8f8d))
* **tracking:** queue watch activity as it happens ([#261](https://github.com/lostb1t/remux/issues/261)) ([0ceb2ad](https://github.com/lostb1t/remux/commit/0ceb2adef16dabab41a96aef37a567f8a83150a6))
* **users:** add Allow media downloads policy toggle ([#332](https://github.com/lostb1t/remux/issues/332)) ([5f4942b](https://github.com/lostb1t/remux/commit/5f4942b46bbcfbb40d2c5f12d1f4ac48a8330ddc))


### Performance Improvements

* **playback:** avoid blocking probes for torrents ([#306](https://github.com/lostb1t/remux/issues/306)) ([c7e4439](https://github.com/lostb1t/remux/commit/c7e4439afd4b3f407d31968a1f8dd84129dfbd1c))
* **tracking:** drain deliveries grouped by tracker ([#309](https://github.com/lostb1t/remux/issues/309)) ([6855415](https://github.com/lostb1t/remux/commit/6855415b3bbcbd540ddfb70015eee34f54cf0071))

# [0.26.0](https://github.com/lostb1t/remux/compare/v0.25.0...v0.26.0) (2026-08-21)


### Bug Fixes

* **catalog:** import catalogs regardless of declared type, filter per item (fixes [#267](https://github.com/lostb1t/remux/issues/267)) ([260f05f](https://github.com/lostb1t/remux/commit/260f05fd135fe943cd014b5bc2fea7a835d6bc79))
* **catalog:** remove stale catalog members that drop out of a re-import ([8199419](https://github.com/lostb1t/remux/commit/8199419c5aca6f5a6cf6e4762c3d5a210782470c))
* **collections:** stop deleting primary image on every settings save (fixes [#285](https://github.com/lostb1t/remux/issues/285)) ([81ee0ff](https://github.com/lostb1t/remux/commit/81ee0ff6e92dfd17b915854b5a8f1608477ccd17))
* don't delete Xcode.app in macOS disk cleanup — breaks codesign ([eaf7af0](https://github.com/lostb1t/remux/commit/eaf7af00dd5d4202e50684b74750dcdd2a6b488b))
* **episodes:** remove incorrect backdrop fallback that broke episode backdrop display ([33b5c81](https://github.com/lostb1t/remux/commit/33b5c813aa3280b4a397c46b40db9e507eceeba6))
* honour enable_video_transcoding on SupportsTranscoding and transcode decisions ([#283](https://github.com/lostb1t/remux/issues/283)) ([b33f49e](https://github.com/lostb1t/remux/commit/b33f49e61313c9e02bb160be474f91d031dae8e0))
* honour the selected stream group on Android TV ([#239](https://github.com/lostb1t/remux/issues/239)) ([44b2d58](https://github.com/lostb1t/remux/commit/44b2d5836594caab374ef6398a409798ce440b30))
* **images:** regenerate collection image and bust cache on delete (fixes [#209](https://github.com/lostb1t/remux/issues/209)) ([abb6a3f](https://github.com/lostb1t/remux/commit/abb6a3f37253689aa46a2d3dc2ce321eb564012b))
* **items:** restore episode backdrop fallback ([#271](https://github.com/lostb1t/remux/issues/271)) ([dd1e23c](https://github.com/lostb1t/remux/commit/dd1e23c7a591a0e6b1800786e2937fc790a97e91))
* **jellyfin:** align server routes and playback requests ([#257](https://github.com/lostb1t/remux/issues/257)) ([9dadeff](https://github.com/lostb1t/remux/commit/9dadeff4ae53696e42d2fab2302b10c33a4be140))
* **jellyfin:** preserve session message protocol shapes ([#273](https://github.com/lostb1t/remux/issues/273)) ([bcd7703](https://github.com/lostb1t/remux/commit/bcd770359ad50b804210b1c15e6c4ac608ba26c7))
* **livetv:** fix EPG not showing in guide (fixes [#223](https://github.com/lostb1t/remux/issues/223)) ([bc9af33](https://github.com/lostb1t/remux/commit/bc9af331692beb311a4d5b8295a2a6227b220a56))
* **macos:** detect VideoToolbox AV1 decode support ([#259](https://github.com/lostb1t/remux/issues/259)) ([04bdfa5](https://github.com/lostb1t/remux/commit/04bdfa5aa660ffd26964e0bc9f9e6c558ff8a83e))
* **music:** show singles/EPs in Albums and artist pages again (fixes [#208](https://github.com/lostb1t/remux/issues/208)) ([6a6de8f](https://github.com/lostb1t/remux/commit/6a6de8fab2082f20bd7198bc9e5d2ba91fcad70b)), closes [#178](https://github.com/lostb1t/remux/issues/178)
* **nextup:** fix limit placement, EnableResumable=false candidate check, and start_index paging ([6f4add7](https://github.com/lostb1t/remux/commit/6f4add71831d1788fc409cd273aeb1c4a5aa43ef))
* pass through unknown quality/codec in stream filter; 404 on subtitle lookup miss ([#232](https://github.com/lostb1t/remux/issues/232)) ([3e1ec99](https://github.com/lostb1t/remux/commit/3e1ec99c7edb599f93f908983bb8f772a210db9f))
* **playback:** notify clients after playback stops ([#281](https://github.com/lostb1t/remux/issues/281)) ([fd13105](https://github.com/lostb1t/remux/commit/fd13105333b151581b4b2524e4d58b579b7079d3))
* **playback:** preserve item duration for unprobed streams ([#274](https://github.com/lostb1t/remux/issues/274)) ([5ba5d31](https://github.com/lostb1t/remux/commit/5ba5d31841b675b6dd0572b23c16d4fc697bed61))
* populate Id and expand field mapping for /Search/Hints ([#231](https://github.com/lostb1t/remux/issues/231)) ([cf10056](https://github.com/lostb1t/remux/commit/cf10056a29b4fac8012e94edcb105e62ed0b5cb7))
* redact secrets from Debug output ([#238](https://github.com/lostb1t/remux/issues/238)) ([035b421](https://github.com/lostb1t/remux/commit/035b42121aeb36df54a95d564ab59e007a2b128b))
* **runtime:** raise the Unix open-file soft limit ([#258](https://github.com/lostb1t/remux/issues/258)) ([1832d07](https://github.com/lostb1t/remux/commit/1832d076a45c3c17874c3fe5a0140a9f3716c85b))
* stable stream dedup key using filename/size/bingeGroup/serviceId/addonId (fixes [#246](https://github.com/lostb1t/remux/issues/246)) ([0b6c623](https://github.com/lostb1t/remux/commit/0b6c62314ccf9bfc8a6402774bed00051813e5c2))
* **stremio:** preserve nested torrent metadata ([#275](https://github.com/lostb1t/remux/issues/275)) ([443a3b2](https://github.com/lostb1t/remux/commit/443a3b259c2adcb071bf77fe694eb566686a4862))
* **subtitles:** don't 500 when an external subtitle CDN fetch fails ([899477e](https://github.com/lostb1t/remux/commit/899477ec5af94779457f507b708acce5c7ab16b3))
* **subtitles:** handle CRLF cue boundaries ([#280](https://github.com/lostb1t/remux/issues/280)) ([0b2c92b](https://github.com/lostb1t/remux/commit/0b2c92b983c9d516c0daac3ca00ec9ffa6c42eef))
* **torrent:** stream only the selected bundle file ([#277](https://github.com/lostb1t/remux/issues/277)) ([a0bafa9](https://github.com/lostb1t/remux/commit/a0bafa9f150ae98075c629b86681db4ccf992d50))
* **tracking:** an undeliverable item is not a broken connection ([#279](https://github.com/lostb1t/remux/issues/279)) ([062aff1](https://github.com/lostb1t/remux/commit/062aff1a7d3dd6a1c1acd1cd8c3a709e8dc9bde0))
* **transcode:** fall back to writable temporary storage ([#276](https://github.com/lostb1t/remux/issues/276)) ([1118782](https://github.com/lostb1t/remux/commit/1118782f657576d3303ec78d8b995ff68c9944d3))
* **users:** honour the target user on favourite endpoints ([#236](https://github.com/lostb1t/remux/issues/236)) ([3bf413f](https://github.com/lostb1t/remux/commit/3bf413f2ddee2597c6a3964edb66effa1b3d3022))
* **windows:** spawn ffmpeg/ffprobe/yt-dlp without console windows (CREATE_NO_WINDOW) ([f822be0](https://github.com/lostb1t/remux/commit/f822be0dadc0ba8746e5773de215c1e4f67e4745))


### Features

* **addons:** add a common interface for tracking addons ([#222](https://github.com/lostb1t/remux/issues/222)) ([f84303a](https://github.com/lostb1t/remux/commit/f84303abd871014768a8f74840ba1c3d9b190081))
* **db:** add user_media_trackers for per-user media tracking connections ([#240](https://github.com/lostb1t/remux/issues/240)) ([309405b](https://github.com/lostb1t/remux/commit/309405b7753baeb00154e0b7ad0075c0b48af6e8))
* make watch thresholds configurable (fixes [#211](https://github.com/lostb1t/remux/issues/211)) ([#225](https://github.com/lostb1t/remux/issues/225)) ([380067b](https://github.com/lostb1t/remux/commit/380067ba50e139ea2d961fe634340c9a562b821e))
* **torrent:** pass addon-provided trackers through to the magnet ([#266](https://github.com/lostb1t/remux/issues/266)) ([4f5f9df](https://github.com/lostb1t/remux/commit/4f5f9df2427fd2f0c36f999fd76d9079386bcb62))
* **tracking:** add the delivery queue and its retry worker ([#242](https://github.com/lostb1t/remux/issues/242)) ([46df919](https://github.com/lostb1t/remux/commit/46df91911c2bd0c8db7bb77feff9377f6d1ffb56))

# [0.25.0](https://github.com/lostb1t/remux/compare/v0.24.3...v0.25.0) (2026-08-15)


### Bug Fixes

* carry probe_data streams in no-streams stub and skip streams_refreshed_at when refresh yields nothing ([4483821](https://github.com/lostb1t/remux/commit/4483821c81ecd18c233657f64da61658b10bbd77))
* delete catalog collection_kind rows and ignore missing migrations ([41bfdbd](https://github.com/lostb1t/remux/commit/41bfdbd23018e324611b7df50105912a9207a437))
* load grandparent before subtitle addon lookup for episodes ([ba6f152](https://github.com/lostb1t/remux/commit/ba6f1524832b4d053391de4ce79397bfe832d536))
* never serve an empty fMP4 init segment (HEVC 10-bit browser playback) ([#228](https://github.com/lostb1t/remux/issues/228)) ([fc9242f](https://github.com/lostb1t/remux/commit/fc9242f4782f440d2f5ec6f3359ef2dd14c9ad9e))
* redirect transcode and DHT cache paths under data_dir for non-root Docker (fixes [#200](https://github.com/lostb1t/remux/issues/200)) ([caa2def](https://github.com/lostb1t/remux/commit/caa2defcc8d63b4c610629659332e4f23cf580b4))
* replace delete-catalog migration with update to smart ([1949908](https://github.com/lostb1t/remux/commit/1949908d1dc4f506e5d4af89da2206bbf59d1714))
* update jellyfin-ffmpeg asset suffixes and add tar.xz extraction support ([3b95da5](https://github.com/lostb1t/remux/commit/3b95da56ca393332b370fef7d30f4a22c298aa55))


### Features

* add http_redirect_stream and service_filter per addon ([#233](https://github.com/lostb1t/remux/issues/233)) ([1319b94](https://github.com/lostb1t/remux/commit/1319b949db7d9050978343908fcc9a2119b40e24))
* add jellyfin_version config option (fixes [#221](https://github.com/lostb1t/remux/issues/221)) ([949465f](https://github.com/lostb1t/remux/commit/949465f39dadc8250fa94e5fad1a70cab7d8549a))
* return no-streams stub and video when item has no playable sources (fix [#212](https://github.com/lostb1t/remux/issues/212)) ([#219](https://github.com/lostb1t/remux/issues/219)) ([aa3c02f](https://github.com/lostb1t/remux/commit/aa3c02ff27ec9df3164317771f7f9b6ac5d771c2))
* **users:** add Jellyfin personal rating endpoints ([#224](https://github.com/lostb1t/remux/issues/224)) ([817bce8](https://github.com/lostb1t/remux/commit/817bce8957db754da041b74013b43929c1b321e1))

## [0.25.1](https://github.com/lostb1t/remux/compare/v0.25.0...v0.25.1) (2026-08-15)


### Bug Fixes

* delete catalog collection_kind rows and ignore missing migrations ([41bfdbd](https://github.com/lostb1t/remux/commit/41bfdbd23018e324611b7df50105912a9207a437))

# [0.25.0](https://github.com/lostb1t/remux/compare/v0.24.3...v0.25.0) (2026-08-15)


### Bug Fixes

* carry probe_data streams in no-streams stub and skip streams_refreshed_at when refresh yields nothing ([4483821](https://github.com/lostb1t/remux/commit/4483821c81ecd18c233657f64da61658b10bbd77))
* load grandparent before subtitle addon lookup for episodes ([ba6f152](https://github.com/lostb1t/remux/commit/ba6f1524832b4d053391de4ce79397bfe832d536))
* never serve an empty fMP4 init segment (HEVC 10-bit browser playback) ([#228](https://github.com/lostb1t/remux/issues/228)) ([fc9242f](https://github.com/lostb1t/remux/commit/fc9242f4782f440d2f5ec6f3359ef2dd14c9ad9e))
* redirect transcode and DHT cache paths under data_dir for non-root Docker (fixes [#200](https://github.com/lostb1t/remux/issues/200)) ([caa2def](https://github.com/lostb1t/remux/commit/caa2defcc8d63b4c610629659332e4f23cf580b4))
* update jellyfin-ffmpeg asset suffixes and add tar.xz extraction support ([3b95da5](https://github.com/lostb1t/remux/commit/3b95da56ca393332b370fef7d30f4a22c298aa55))


### Features

* add jellyfin_version config option (fixes [#221](https://github.com/lostb1t/remux/issues/221)) ([949465f](https://github.com/lostb1t/remux/commit/949465f39dadc8250fa94e5fad1a70cab7d8549a))
* return no-streams stub and video when item has no playable sources (fix [#212](https://github.com/lostb1t/remux/issues/212)) ([#219](https://github.com/lostb1t/remux/issues/219)) ([aa3c02f](https://github.com/lostb1t/remux/commit/aa3c02ff27ec9df3164317771f7f9b6ac5d771c2))
* **users:** add Jellyfin personal rating endpoints ([#224](https://github.com/lostb1t/remux/issues/224)) ([817bce8](https://github.com/lostb1t/remux/commit/817bce8957db754da041b74013b43929c1b321e1))

## [0.24.3](https://github.com/lostb1t/remux/compare/v0.24.2...v0.24.3) (2026-08-12)


### Bug Fixes

* serialize UUIDs without hyphens in all DTO responses for Infuse compatibility ([e293a58](https://github.com/lostb1t/remux/commit/e293a5828679d872a49d5ae808a26c1de12c98d5))
* update test assertions to expect no-hyphen UUID format in API responses ([1f260f2](https://github.com/lostb1t/remux/commit/1f260f2d7b86a5cd4c4a3630a1e44c9f74fe3974))

## [0.24.2](https://github.com/lostb1t/remux/compare/v0.24.1...v0.24.2) (2026-08-11)


### Bug Fixes

* preserve catalog stream order when assigning weights to new items ([96fe01e](https://github.com/lostb1t/remux/commit/96fe01ee1faa28a7fda04792f1bb78cddd2af146))

## [0.24.1](https://github.com/lostb1t/remux/compare/v0.24.0...v0.24.1) (2026-08-10)


### Bug Fixes

* URL-decode path before embedded file lookup so %40 (@) filenames resolve ([544f7a9](https://github.com/lostb1t/remux/commit/544f7a99648e3737686ef74eda378b249c698f99))

# [0.24.0](https://github.com/lostb1t/remux/compare/v0.23.1...v0.24.0) (2026-08-10)


### Bug Fixes

* accept any ext-id UUID candidate in media validate to fix [❌] stub collisions ([648d8c6](https://github.com/lostb1t/remux/commit/648d8c6cd658ed3016f8405f1d42c1489972e0d1))
* downgrade fetch_subtitles log to debug ([1ae2e42](https://github.com/lostb1t/remux/commit/1ae2e4266aa451a97f66e35c0f8123a53574facc))
* drive desktop asset embedding via DASHBOARD_PATH/WEB_PATH env vars ([2dc8618](https://github.com/lostb1t/remux/commit/2dc86183b5ff3d68b3babaec8199349d49ca66fe))
* external-ID deduplication and tree-aware import ([#165](https://github.com/lostb1t/remux/issues/165)) ([a75295d](https://github.com/lostb1t/remux/commit/a75295d870e6341a9671e8009ac964c9bea01dcc))
* free disk space before desktop build on macOS runners ([692c44e](https://github.com/lostb1t/remux/commit/692c44e509bba2c33eb875f881d4eb2c717547cb))
* lazy subtitle extraction — only extract when subtitle URL is requested ([1cb906a](https://github.com/lostb1t/remux/commit/1cb906ab1e854158883548f2e1f3ba312fed405e))
* log fetch_subtitles at info only for real fetches, debug for cached lookups ([266af94](https://github.com/lostb1t/remux/commit/266af94690cdd71f970d270f349ffaba240eb15d))
* **playlists:** return all media kinds from playlist items endpoint ([#199](https://github.com/lostb1t/remux/issues/199)) ([ca67af4](https://github.com/lostb1t/remux/commit/ca67af4ca0267cb06c2910ec8b238013b6be5733))
* restore portable jellyfin-ffmpeg asset filter and add system ffmpeg fallback ([6d34317](https://github.com/lostb1t/remux/commit/6d3431741df6007b64687c4b59cb3c4009ea9458))
* route librqbit and yt-dlp cache writes to data_dir/cache (fixes [#200](https://github.com/lostb1t/remux/issues/200)) ([f01d3e6](https://github.com/lostb1t/remux/commit/f01d3e6754592c91f6529036e24c549173de1a89))
* skip remuxdb submission when stream has no torrent hash or nzb (fixes [#202](https://github.com/lostb1t/remux/issues/202)) ([d795afa](https://github.com/lostb1t/remux/commit/d795afaac3c8749715a2226d43aa7ac213500be1))
* skip stremio error stubs in catalog stream and search ([2340312](https://github.com/lostb1t/remux/commit/2340312797aa3e098204f8dde248eaf5245b415b))
* strip manifest.json from StremioManifestUrl when query string is present (fixes [#203](https://github.com/lostb1t/remux/issues/203)) ([48377ee](https://github.com/lostb1t/remux/commit/48377eea5edce213a690e4dcbaf5fed8fab15d1b))
* use absolute paths for DASHBOARD_PATH/WEB_PATH in desktop CI build ([b1da7be](https://github.com/lostb1t/remux/commit/b1da7be401da474251d8e25e9fe23aeb61118c09))
* **web:** re-apply real track selections when core re-renders after playback ([408928d](https://github.com/lostb1t/remux/commit/408928d13119ce498fdb2e4c487ed133e67f1f15))


### Features

* add default ElegantFin CSS to BrandingOptions ([d66c92d](https://github.com/lostb1t/remux/commit/d66c92dbe87234e37055a963673eef30ce0f5e09))
* allow JS injection on branding page (fixes [#190](https://github.com/lostb1t/remux/issues/190)) ([8e297d8](https://github.com/lostb1t/remux/commit/8e297d818a8f95cbbd2c24c30acffb03ea093db4))
* forward manifest URL query params to all addon resource requests (fixes [#203](https://github.com/lostb1t/remux/issues/203)) ([7657629](https://github.com/lostb1t/remux/commit/765762953f968d2d19e7cecf1eb6adc8ed6b5beb))
* idPrefixes-aware addon routing and stream ID selection ([#193](https://github.com/lostb1t/remux/issues/193)) ([e0638bf](https://github.com/lostb1t/remux/commit/e0638bfb410a55e17ab84db8144be98b9549c220))
* implement PlayDefaultAudioTrack using original_language from DB ([7f991ab](https://github.com/lostb1t/remux/commit/7f991ab64426c607bceda50bd438e0d1f8d4b462))
* nested collection browsing with smart group containers ([#205](https://github.com/lostb1t/remux/issues/205)) ([44af3a8](https://github.com/lostb1t/remux/commit/44af3a8951cc4bf560e73a2d4000038bb97ff96a))
* **sessions:** admin session revocation and activity log ([#128](https://github.com/lostb1t/remux/issues/128)) ([15e4197](https://github.com/lostb1t/remux/commit/15e4197eb00a3660d2d72ac77ddfaf482330ed65))
* support animated GIF images; preserve image format extension on save ([7b82965](https://github.com/lostb1t/remux/commit/7b82965650417211618167e55723ad111d32e49e))

## [0.23.1](https://github.com/lostb1t/remux/compare/v0.23.0...v0.23.1) (2026-08-05)


### Bug Fixes

* only override collection default sort when SortName is the primary key ([ffacd4b](https://github.com/lostb1t/remux/commit/ffacd4b3eefb0226de6306aa7814288aee89af5b))

# [0.23.0](https://github.com/lostb1t/remux/compare/v0.22.0...v0.23.0) (2026-08-05)


### Bug Fixes

* clear the MediaTypes query param ([#187](https://github.com/lostb1t/remux/issues/187)) ([00da83e](https://github.com/lostb1t/remux/commit/00da83ee80f3002d0d4e724e0b04a5fc3bcf936d))
* derive default audio/subtitle stream indexes per request ([#176](https://github.com/lostb1t/remux/issues/176)) ([1876100](https://github.com/lostb1t/remux/commit/18761006d32ad2fe08c2215b605460d8c8166419))
* **desktop:** decouple dashboard and web-client embeds ([b6e18bd](https://github.com/lostb1t/remux/commit/b6e18bd58158b32ece116a0712075a08d1089b36))
* emit two stub media sources in listings, route resume through items query ([9367ff6](https://github.com/lostb1t/remux/commit/9367ff6cb97a45498e77fa74c1df10cb4bb65d87))
* global metadata language fallback for subtitle selection ([#174](https://github.com/lostb1t/remux/issues/174)) ([9c8e489](https://github.com/lostb1t/remux/commit/9c8e489654a093f4d5a012ce668543ba03128946))
* **music:** use flat artist/album names for playlist imports ([#170](https://github.com/lostb1t/remux/issues/170)) ([1b6b385](https://github.com/lostb1t/remux/commit/1b6b3855f808aa55a132731f77d21baf29f3b0b2))
* **subtitles:** serve native ASS from a separate cache ([#180](https://github.com/lostb1t/remux/issues/180)) ([158cebe](https://github.com/lostb1t/remux/commit/158cebebb2ebc9abe57796604a355e89a650cbd8))
* **subtitles:** support tickless subtitle route ([#183](https://github.com/lostb1t/remux/issues/183)) ([c38019e](https://github.com/lostb1t/remux/commit/c38019e9fb36bbc785eb8a4e1c5ec16415ac06aa))
* **web:** keep track panel hidden during stream load, render spinner inside it ([c1b23eb](https://github.com/lostb1t/remux/commit/c1b23ebf263895e90288e7df38094af00cf55153))


### Features

* **items:** implement missing sort arms ([#177](https://github.com/lostb1t/remux/issues/177)) ([7ec6c76](https://github.com/lostb1t/remux/commit/7ec6c76540ab279ed4fa527429f916ba9bba1ee0))
* **music:** exclude singles/EPs from albums section ([#178](https://github.com/lostb1t/remux/issues/178)) ([1252b8f](https://github.com/lostb1t/remux/commit/1252b8ff2b934255137be1fd87e55fd0ffeb68a7))


### Performance Improvements

* pool the stream proxy HTTP client for keep-alive reuse ([#181](https://github.com/lostb1t/remux/issues/181)) ([3603a1e](https://github.com/lostb1t/remux/commit/3603a1e8c707e92a2ba25ab39eb7f19d84813b5f))

# [0.22.0](https://github.com/lostb1t/remux/compare/v0.21.0...v0.22.0) (2026-08-04)


### Bug Fixes

* correct gregorian day constant in dashboard uptime parser ([#168](https://github.com/lostb1t/remux/issues/168)) ([87d8305](https://github.com/lostb1t/remux/commit/87d8305e224e1159f8542cf22f85db24d1524217))
* fall back to container bitrate for video_bitrate when stream level is absent, hide uri from log spans ([eee8558](https://github.com/lostb1t/remux/commit/eee8558f1f8b2eb235a4ed0d2fac4d4148bd2f4e))
* include Audio, MusicAlbum and MusicArtist in default search types ([9bccaf7](https://github.com/lostb1t/remux/commit/9bccaf7d7c83a28920b9da23d95d1b0f0dafe7e8)), closes [#157](https://github.com/lostb1t/remux/issues/157)
* match jellyfin-ffmpeg assets by platform suffix and extension only ([62541fb](https://github.com/lostb1t/remux/commit/62541fbef6102e12d2d26f85d4529d91d8efbf5d))
* move codec enums to remux-sdks, add typed accessors, fix IsTextSubtitleStream for text subtitle streams ([937b5bd](https://github.com/lostb1t/remux/commit/937b5bd996818c4950bf12909786b5bc73032fd4))
* re-key legacy user_media_state to current media UUID on IMDB content fallback ([607a338](https://github.com/lostb1t/remux/commit/607a338443c015ce10f10524ee0f373214d3afe4))
* serve synthetic VOD playlist for fMP4 sessions to enable full seek bar, bump TARGETDURATION ceiling ([b13cff5](https://github.com/lostb1t/remux/commit/b13cff5d51bf21a29e24f27fb7174a923ab0609d))
* server-side admin gate for dashboard ([#162](https://github.com/lostb1t/remux/issues/162)) ([0c00338](https://github.com/lostb1t/remux/commit/0c00338b2293145baa4db09680c3f3bec2093eba))
* show artist and album name for deezer playlist tracks ([#163](https://github.com/lostb1t/remux/issues/163)) ([#164](https://github.com/lostb1t/remux/issues/164)) ([7425e8d](https://github.com/lostb1t/remux/commit/7425e8d875a1309ca6dfcfaa4c919ce837119cd3))
* strip Windows UNC prefix from embedded asset paths in build.rs ([1f4346e](https://github.com/lostb1t/remux/commit/1f4346ee03bbeffc34470c02d0aa88152ad45258))
* suppress console window on Windows ([f17b6a5](https://github.com/lostb1t/remux/commit/f17b6a521b3815bdc0b24f2c35630bcfed2b9424))
* SW decode + tonemapx for VideoToolbox HDR transcodes ([574952a](https://github.com/lostb1t/remux/commit/574952a487eb570d01d573e1352c0cbde25673e3))
* use TargetUser for GET /items/{id}, omit zero PlayedPercentage, fix Key field ([3af3bf0](https://github.com/lostb1t/remux/commit/3af3bf0dcb60a60cd2a84b267785b75abfcc107f))


### Features

* apply subtitle/audio language preference defaults in Items endpoint ([692ead7](https://github.com/lostb1t/remux/commit/692ead76f0c04c6cf3c877f89f79a83a7d500aea))

# [0.21.0](https://github.com/lostb1t/remux/compare/v0.20.2...v0.21.0) (2026-08-02)


### Bug Fixes

* ad-hoc codesign macOS app bundle before DMG packaging ([579270f](https://github.com/lostb1t/remux/commit/579270ffa2cfe0022d7eb4e014723f1c8f3eb0c3))


### Features

* add healthcheck endpoint ([#155](https://github.com/lostb1t/remux/issues/155)) ([e960772](https://github.com/lostb1t/remux/commit/e960772e4193e575d3dcc99262253577974a2a1e))

## [0.20.2](https://github.com/lostb1t/remux/compare/v0.20.1...v0.20.2) (2026-08-02)


### Bug Fixes

* restore WEB_PATH and DASHBOARD_PATH env var support for filesystem paths ([fa04cb6](https://github.com/lostb1t/remux/commit/fa04cb6f9ac2b6d01241da4cffe52ac3a9d99f0e))

## [0.20.1](https://github.com/lostb1t/remux/compare/v0.20.0...v0.20.1) (2026-08-02)


### Bug Fixes

* upload desktop artifacts with stable names for latest/download links ([a940bad](https://github.com/lostb1t/remux/commit/a940badcbe5b7954c83b7c81f21cd60167a783f3))

# [0.20.0](https://github.com/lostb1t/remux/compare/v0.19.0...v0.20.0) (2026-08-02)


### Bug Fixes

* **iptv:** filter resolved catalogs by media_kind in catalogs_for_kinds ([6bd41da](https://github.com/lostb1t/remux/commit/6bd41daac68fa27205dc656fffdb12ab7648c24a))
* **probe:** skip short-duration check for audio-only streams; skip remuxdb for non-movie/episode kinds ([546c268](https://github.com/lostb1t/remux/commit/546c26836faa393bfc303173ea9af6fdb4ec1816))
* **streams:** resolve addon streams on demand in stream/HLS path ([9fdbb03](https://github.com/lostb1t/remux/commit/9fdbb038e3d39669289a6407c42256bf2f433e56))


### Features

* add remux-desktop system tray app with cross-platform builds and runtime ffmpeg download ([#160](https://github.com/lostb1t/remux/issues/160)) ([8afeb6c](https://github.com/lostb1t/remux/commit/8afeb6c645796ad53431acbcc127957dbe901a5f))
* re-sort Next Up by effective key to surface newly released episodes ([#134](https://github.com/lostb1t/remux/issues/134)) ([85b3491](https://github.com/lostb1t/remux/commit/85b3491459b28b3b4c9114dbec6045bbdc437520))

# [0.19.0](https://github.com/lostb1t/remux/compare/v0.18.1...v0.19.0) (2026-07-31)


### Bug Fixes

* **addons:** surface clear errors when addon manifest is unreachable or 404 ([8328499](https://github.com/lostb1t/remux/commit/8328499c0c1e4393aad6d70e2f351fd191d33de7))
* **quickconnect:** respect userId param in authorize endpoint ([d8ea13b](https://github.com/lostb1t/remux/commit/d8ea13b1969a24fd0b7fb5ae0cb554dba31aeac7))
* **resume:** re-watched items missing from continue watching, closes [#150](https://github.com/lostb1t/remux/issues/150) ([c1260c4](https://github.com/lostb1t/remux/commit/c1260c45cedbcf1d20e6f559eb0a4262f454dbe8))
* **stream_groups:** resolve group UUIDs to items via per-user store mapping ([29340d6](https://github.com/lostb1t/remux/commit/29340d6bbcafc76846a856980bbacb07b78e4817))
* stremio custom type anime catalogs ([#137](https://github.com/lostb1t/remux/issues/137)) ([7b77b55](https://github.com/lostb1t/remux/commit/7b77b55df782b5fbd74c875a97870d2ddd1e6f0e))
* **tests:** add missing TranscodeSession fields in engine test fixture ([77cb477](https://github.com/lostb1t/remux/commit/77cb4773e52d748c46e929f2f142413c09144b6d))
* **transcode:** apply HDR colour treatment in CPU overlay subtitle filter_complex ([4014f6e](https://github.com/lostb1t/remux/commit/4014f6e65b968ccd515509c9e70b00c799ed70c5))
* **transcode:** use overlay_qsv for QSV subtitle burn-in instead of SW decode ([691a2cc](https://github.com/lostb1t/remux/commit/691a2cc2e82c200c38c6092a4d58f9b4f88cb5fe))


### Features

* **admin:** restrict dashboard access to admin users only, closes [#152](https://github.com/lostb1t/remux/issues/152) ([9eb06f3](https://github.com/lostb1t/remux/commit/9eb06f350b4fa73479123f1a4f2d4f84f18529ee))
* **sessions:** expose bitrate, framerate, and hw accel in TranscodingInfo, closes [#153](https://github.com/lostb1t/remux/issues/153) ([e2cbd44](https://github.com/lostb1t/remux/commit/e2cbd4414a3bfee8c62bf0da02acf3d2af9e618f))

## [0.18.1](https://github.com/lostb1t/remux/compare/v0.18.0...v0.18.1) (2026-07-27)


### Bug Fixes

* **container:** normalize ffprobe format_name and propagate probe container through cache-hit path ([ee4b3a6](https://github.com/lostb1t/remux/commit/ee4b3a6bbb9508042f314f341aa5da5345a19dee))
* propagate bitrate and size from probe_data in From<db::Media> ([5ec8977](https://github.com/lostb1t/remux/commit/5ec8977d75bd59944c5f63a728529882f40f5b44))

## [0.18.1](https://github.com/lostb1t/remux/compare/v0.18.0...v0.18.1) (2026-07-27)


### Bug Fixes

* **container:** normalize ffprobe format_name and propagate probe container through cache-hit path ([ee4b3a6](https://github.com/lostb1t/remux/commit/ee4b3a6bbb9508042f314f341aa5da5345a19dee))
* propagate bitrate and size from probe_data in From<db::Media> ([5ec8977](https://github.com/lostb1t/remux/commit/5ec8977d75bd59944c5f63a728529882f40f5b44))

# [0.18.0](https://github.com/lostb1t/remux/compare/v0.17.0...v0.18.0) (2026-07-27)


### Bug Fixes

* **addons:** add per-addon stream elapsed logging and cap remuxdb probe at 10s ([9e5ae3f](https://github.com/lostb1t/remux/commit/9e5ae3f9a4603f5a72ed2dfab593cea485fa6795))
* **auth:** deserialize AuthenticateUserByName fields case-insensitively ([25a78e3](https://github.com/lostb1t/remux/commit/25a78e3460a74cd87b237f38b1d77494cc102f47))


### Features

* **stream-groups:** add AudioLanguage rule from probe_data ([#145](https://github.com/lostb1t/remux/issues/145)) ([9a8ef11](https://github.com/lostb1t/remux/commit/9a8ef1140adcef7309fea8a50bd594daf4a7b692))
* **stream-groups:** add Size rule and propagate torznab size ([#144](https://github.com/lostb1t/remux/issues/144)) ([2534c95](https://github.com/lostb1t/remux/commit/2534c9590296a9a513ad26184abbe13ed6fefb1a))

# [0.17.0](https://github.com/lostb1t/remux/compare/v0.16.0...v0.17.0) (2026-07-25)


### Bug Fixes

* close IN() paren before GROUP BY in get_similar_by_genres ([c257871](https://github.com/lostb1t/remux/commit/c257871dbffcc18cf4f68751099f778b7f97577d))
* **items:** resolve parent_id aliases before child query ([#123](https://github.com/lostb1t/remux/issues/123)) ([4d7e1fc](https://github.com/lostb1t/remux/commit/4d7e1fc8c1e596de93e3df0e71f31d0a36b1e98e))
* Jellyfin API compat — Filters2 endpoint and list filter params ([#136](https://github.com/lostb1t/remux/issues/136)) ([177d13b](https://github.com/lostb1t/remux/commit/177d13b62f395896784ef144bc44ca35a676b16a))
* **loudness:** default normalize_audio_loudness to false ([#139](https://github.com/lostb1t/remux/issues/139)) ([31dbf81](https://github.com/lostb1t/remux/commit/31dbf8146c83719e4997cf8e9e5a13163d101e82))
* resolve parent_id aliases in items_flat; add persist_from_store test ([1048e72](https://github.com/lostb1t/remux/commit/1048e729d11e2e48ff6b6c99b167cf7cc859c3f7))
* resolve temp search IDs in shows seasons and episodes endpoints ([c48a346](https://github.com/lostb1t/remux/commit/c48a346fcfae8da1997d4076d982ebcf2cac19c4))
* use series_imdb for remuxdb episode probe lookup ([f1bf79c](https://github.com/lostb1t/remux/commit/f1bf79c0a1de6506cd9581bbc404f48a75ba59fd))


### Features

* **addons:** load and merge RemuxDB probe data during stream refresh ([#122](https://github.com/lostb1t/remux/issues/122)) ([81b3a5c](https://github.com/lostb1t/remux/commit/81b3a5ca3eacdfba9df9ef26c5638cb2fc383867))
* **engine:** add configurable loudness normalization ([#125](https://github.com/lostb1t/remux/issues/125)) ([0a2794e](https://github.com/lostb1t/remux/commit/0a2794e7a8dab434407d9a70456c0668861f643f))
* implement field locking to prevent metadata provider overwrites ([#135](https://github.com/lostb1t/remux/issues/135)) ([ed19f0a](https://github.com/lostb1t/remux/commit/ed19f0a892250cdb07fbced134ec7bc4b43393d7))
* implement SendMessageCommand via WebSocket GeneralCommand ([5a5028a](https://github.com/lostb1t/remux/commit/5a5028a8e05a3edbd95eb76817c6be5bac2d04f3))
* parse mediaInfo from stream behaviorHints into probe_data ([eeccb3a](https://github.com/lostb1t/remux/commit/eeccb3a76d752afb447a8ddbeca951d76467e417))
* serve /web/manifest.json for webos client compat (closes [#117](https://github.com/lostb1t/remux/issues/117)) ([3cc0f86](https://github.com/lostb1t/remux/commit/3cc0f86b88393b238056d5c2b90bdd8511b0d809))
* **users:** per-user subtitle mode and language preference ([#124](https://github.com/lostb1t/remux/issues/124)) ([85b40c0](https://github.com/lostb1t/remux/commit/85b40c0ec20c2721a09341899f963b7520722d1b))


### Performance Improvements

* popularity sort via CTE + UNION ALL coroutine (no global sort, all items included) ([#130](https://github.com/lostb1t/remux/issues/130)) ([7ec439c](https://github.com/lostb1t/remux/commit/7ec439c032c7765cb21d9589ab9503fbff9cc3d1))

# [0.16.0](https://github.com/lostb1t/remux/compare/v0.15.0...v0.16.0) (2026-07-21)


### Bug Fixes

* preserve recently aired episodes in release filter ([#121](https://github.com/lostb1t/remux/issues/121)) ([8aa96bb](https://github.com/lostb1t/remux/commit/8aa96bbbb853109ccdd17292113bd40950e657f6))
* **users:** add ON DELETE CASCADE to jellyfin_display_prefs ([b656851](https://github.com/lostb1t/remux/commit/b656851b1a85c652f715d590aa7c4dbef4cc3392))
* **users:** pre-delete display prefs and devices before user deletion ([1a55cbd](https://github.com/lostb1t/remux/commit/1a55cbd912ab659450a8abe90467841aaf5ee550))


### Features

* **addons:** per-user addon scoping with default list override (closes [#108](https://github.com/lostb1t/remux/issues/108)) ([#118](https://github.com/lostb1t/remux/issues/118)) ([93a4724](https://github.com/lostb1t/remux/commit/93a4724e010acd38329c22ed3c0ba1bdf5ad0a6c))
* **dashboard:** add playlists as a collection media kind (closes [#115](https://github.com/lostb1t/remux/issues/115)) ([4279f33](https://github.com/lostb1t/remux/commit/4279f3313d7fd785dc25e89e8c014005420bf63d))
* **dashboard:** simplify RemuxDB settings page, remove token field, add description ([18f9e52](https://github.com/lostb1t/remux/commit/18f9e523ef0a43e22a76c23b6a5a759adebf1c5b))
* **tasks:** add purge category with per-type purge tasks (closes [#113](https://github.com/lostb1t/remux/issues/113)) ([b6e903d](https://github.com/lostb1t/remux/commit/b6e903dcb3045a428a37732908211116fc92f1bf))

# [0.15.0](https://github.com/lostb1t/remux/compare/v0.14.0...v0.15.0) (2026-07-16)


### Bug Fixes

* **deezer:** deduplicate regional album variants by title (closes [#107](https://github.com/lostb1t/remux/issues/107)) ([56f9dcf](https://github.com/lostb1t/remux/commit/56f9dcf8b18686ef9ac6b02e4fb2482719e886e5))
* default audio language [#102](https://github.com/lostb1t/remux/issues/102) ([d598e6c](https://github.com/lostb1t/remux/commit/d598e6c2f979883ac1228de41d5e60ad5c6fb548))
* hide empty collections ([#109](https://github.com/lostb1t/remux/issues/109)) ([32e5c58](https://github.com/lostb1t/remux/commit/32e5c58f30817113c1091fca1575b8165ec2419d))
* **hls:** implement live.m3u8 handler and force AAC for live channels ([#112](https://github.com/lostb1t/remux/issues/112)) ([ca2efc8](https://github.com/lostb1t/remux/commit/ca2efc8553cb5656cadda6019bbb26b3d23efd4b))
* import stremio catalogs with unknown types (StarWars, Marvel, etc) ([c2250b0](https://github.com/lostb1t/remux/commit/c2250b0db6d6eb9b9332c6443c66d1dde75ed004))
* inverted play_default_audio_track logic clears language preference when it should not ([f50d19a](https://github.com/lostb1t/remux/commit/f50d19a939988d69db75d918040ee8df20aaa6c3)), closes [#102](https://github.com/lostb1t/remux/issues/102)
* **iptv:** use stream URL as channel UUID to preserve duplicate channels (closes [#78](https://github.com/lostb1t/remux/issues/78)) ([3557803](https://github.com/lostb1t/remux/commit/3557803c829e1eadd4f9ca85ffca7fd31d389c6a))
* **meta:** treat series with null status as active for episode refresh ([be1e46f](https://github.com/lostb1t/remux/commit/be1e46f20ba303298e120f79579f8129c816126f))
* **music:** improve music client compatibility ([#111](https://github.com/lostb1t/remux/issues/111)) ([8e55325](https://github.com/lostb1t/remux/commit/8e55325cff74eeec831d9957b7c16b152afdf9e4))
* remuxdb_url serde default so it applies without explicit config ([85cfdf4](https://github.com/lostb1t/remux/commit/85cfdf4efa97e9f8dd5856145372eaaf1e589e07))
* **stream_groups:** expose parent item ID on all MediaSources, not just the first ([3ed7594](https://github.com/lostb1t/remux/commit/3ed759409edf902a03c00bf74d9d6f1fc4d6bf16))
* **stream_groups:** restore per-source IDs in GetItems and redirect StreamGroup item lookups to parent ([4a98576](https://github.com/lostb1t/remux/commit/4a98576b31335e66d5e37299e90d37e38eb2ae09))
* **stream_groups:** use StreamGroup UUID as client-facing source ID ([ea40784](https://github.com/lostb1t/remux/commit/ea40784b0cdaa454078a80bde2f5c7054682fcbd))
* **stremio:** add type field to Trailer ([5c87693](https://github.com/lostb1t/remux/commit/5c8769302cf44e621c16c4a7ddbe50736cb5919c))
* **stremio:** make Trailer fields optional to handle missing source ([171d3fb](https://github.com/lostb1t/remux/commit/171d3fb5be0da35dd52b62eac9af5fb06b76ead9))
* **stremio:** preserve inner value when formatting MediaType::Unknown ([9a6b91e](https://github.com/lostb1t/remux/commit/9a6b91e287aa612262f1e7eb5215b860e933b302))


### Features

* add kitsu_id, is_anamorphic, level, ref_frames to remuxdb mediainfo payload ([9f82f6a](https://github.com/lostb1t/remux/commit/9f82f6af846ce5846e9acd3942dbe43d25db6ced))
* add per-user video transcoding toggle to user form ([#94](https://github.com/lostb1t/remux/issues/94)) ([fbe7cd8](https://github.com/lostb1t/remux/commit/fbe7cd8eaa91795eeaad751d2138b660996d88ce))
* add remuxdb sdk module ([c3495e2](https://github.com/lostb1t/remux/commit/c3495e2f5105d92fde413808d1874b8900becf04))
* dark theme ([#98](https://github.com/lostb1t/remux/issues/98)) ([92db73f](https://github.com/lostb1t/remux/commit/92db73f8347f288ca9d0a86685fdef006063848f))
* remote control ([#96](https://github.com/lostb1t/remux/issues/96)) ([36c8992](https://github.com/lostb1t/remux/commit/36c8992154ef15d78e3a5c7db900407eaba90f0f))
* submit probe data to remuxdb after live probes ([8a08139](https://github.com/lostb1t/remux/commit/8a08139d3f721ecdea228113da5fd717c0c3c8e4))
* wire preferred_metadata_language to TMDB addon and expose in dashboard (closes [#81](https://github.com/lostb1t/remux/issues/81)) ([bd143de](https://github.com/lostb1t/remux/commit/bd143dea35a1813272a0b1ba79ac7e2418ff447f))

# [0.14.0](https://github.com/lostb1t/remux/compare/v0.13.0...v0.14.0) (2026-07-10)


### Bug Fixes

* use effective stream for id/path/subtitles when probe falls back to a different stream ([411c173](https://github.com/lostb1t/remux/commit/411c1731f0ab26d60508667515d03f9357b8cd07))


### Features

* reject suspiciously short remote streams as probe failures ([#90](https://github.com/lostb1t/remux/issues/90)) ([7e37491](https://github.com/lostb1t/remux/commit/7e3749137a50955818af1b3b68328875e4881f1b))


### Performance Improvements

* diff media relations instead of delete+reinsert to reduce WAL pressure ([7078e31](https://github.com/lostb1t/remux/commit/7078e31ec7cabafd71dc084b9a46461bbafd95c2))

# [0.13.0](https://github.com/lostb1t/remux/compare/v0.12.1...v0.13.0) (2026-07-08)


### Bug Fixes

* **addons:** accumulate meta patches into clean object so highest-priority addon wins ([#87](https://github.com/lostb1t/remux/issues/87)) ([f5ecc5d](https://github.com/lostb1t/remux/commit/f5ecc5d7a30c01e46f5e84fac29d52d86a7b5c6f))
* admit kitsu-only anime and ensure stable UUID for kitsu items with no IMDB ID ([48a3019](https://github.com/lostb1t/remux/commit/48a30196320b08966489e5a21bfc3ab7b1e514df))
* skip malformed TMDB guest star entries missing id/name ([8f09e89](https://github.com/lostb1t/remux/commit/8f09e89919008b400754e2af47c6cd12094d11ba))
* userviews now reflects user-defined collection order ([478fc48](https://github.com/lostb1t/remux/commit/478fc48fe3a5c6e977bcf9a95ab7c5df9f521bc2))


### Features

* add Kitsu ID resolution and guard against error meta leaking into DB ([772e488](https://github.com/lostb1t/remux/commit/772e488828b5f92eacc5ecefdbf371c328166fc9))


### Performance Improvements

* optimize meta refresh ([#89](https://github.com/lostb1t/remux/issues/89)) ([ec4ffc8](https://github.com/lostb1t/remux/commit/ec4ffc83d588913f11a3e34561b0d1e0660b04f4))

## [0.12.1](https://github.com/lostb1t/remux/compare/v0.12.0...v0.12.1) (2026-07-05)


### Bug Fixes

* **opendal:** normalize dotted/bracketed dir names before SKIP_DIRS check, fixes [#83](https://github.com/lostb1t/remux/issues/83) ([2fb114d](https://github.com/lostb1t/remux/commit/2fb114d6c63300cc8488d71af275da6a4ebcc909))
* **streams:** resolve encode resolution instead of source-disc label for UHD BluRay filenames ([24d43b6](https://github.com/lostb1t/remux/commit/24d43b687346263eecfab16e6cdd894c55ecd6a8))
* **transcode:** normalize AudioStreamIndex < 0 to None at transcode boundary ([fcf623a](https://github.com/lostb1t/remux/commit/fcf623aa3eb6a3cfce17fda69f73d89b7715571f))
* **web_patches:** guard against non-string itemId in patched getItem ([ffd36c5](https://github.com/lostb1t/remux/commit/ffd36c58a3fcc92e08bc1e89225eeeeeaee45851))

# [0.12.0](https://github.com/lostb1t/remux/compare/v0.11.0...v0.12.0) (2026-07-03)


### Bug Fixes

* **auth:** improve legacy Jellyfin header fallback handling ([#77](https://github.com/lostb1t/remux/issues/77)) ([ec8226e](https://github.com/lostb1t/remux/commit/ec8226e07c5f83fa969c24bd2bc8a344ae64f5b1))
* **items:** implement metadata editor, item update, and content type endpoints ([284a0bf](https://github.com/lostb1t/remux/commit/284a0bf1f63631880c2839b38685085f3ee74288))
* **people:** skip episode credits.cast, add GuestStar API type, use TMDB order for cast weight ([94feffc](https://github.com/lostb1t/remux/commit/94feffc078ade0edd3885d3c81e918d2d67c9071))
* **popularity:** improve trending algorithm with weighted split-window scoring ([7ca73eb](https://github.com/lostb1t/remux/commit/7ca73ebd2ebe7abb247491f3c4f5922202b862cf))
* set streams_refreshed_at early in refresh to prevent date shifting when inserts are slow ([b7006f2](https://github.com/lostb1t/remux/commit/b7006f2038f50e19bd12164673d1828697211d0e))


### Features

* **migrations:** remove duplicate episode cast already present on series ([e0b21b1](https://github.com/lostb1t/remux/commit/e0b21b11bcbbb17e8c3eaf0d58ded412b44feadf))
* **tasks:** enum-driven task categories with consistent sort order ([f0a7e97](https://github.com/lostb1t/remux/commit/f0a7e978bd13e093c60656b19fc9b54b7104f62e))

# [0.11.0](https://github.com/lostb1t/remux/compare/v0.10.2...v0.11.0) (2026-07-01)


### Bug Fixes

* force meta refresh on catalog import so configured meta providers are always applied ([deb167e](https://github.com/lostb1t/remux/commit/deb167e24bf55a7af2df00b078394da98270062b))
* import local TV when source advertises an Episode catalog ([#64](https://github.com/lostb1t/remux/issues/64)) ([bce45dd](https://github.com/lostb1t/remux/commit/bce45ddcd481d55ee6f20c217a47049e1324264e))
* **opendal:** derive episode series title from directory when filename starts with episode code ([5af1f62](https://github.com/lostb1t/remux/commit/5af1f6206cf652735a162c06d42a1a2050420d24))
* refactor playback  ([#69](https://github.com/lostb1t/remux/issues/69)) ([5d96e80](https://github.com/lostb1t/remux/commit/5d96e8016f0b920e2aa82837225809e81285cdb9))
* **sessions:** populate SeriesName and SeasonName in NowPlayingItem ([#62](https://github.com/lostb1t/remux/issues/62)) ([d526ebd](https://github.com/lostb1t/remux/commit/d526ebd0c31fcc02df07a54dc8fdaab3870e7738))
* skip unreleased episodes when marking season/series played with release filter enabled ([#41](https://github.com/lostb1t/remux/issues/41)) ([#42](https://github.com/lostb1t/remux/issues/42)) ([e0ecd2d](https://github.com/lostb1t/remux/commit/e0ecd2d1363b6d8589a585d412137f010b0e49d2))
* **subtitles:** honor codec aliases in playback decisions ([#44](https://github.com/lostb1t/remux/issues/44)) ([5c72159](https://github.com/lostb1t/remux/commit/5c721595991341196da7443a310753ed523de7f1))
* **transcode:** only apply dovi_rpu bsf for confirmed Dolby Vision streams ([#50](https://github.com/lostb1t/remux/issues/50)) ([20a3071](https://github.com/lostb1t/remux/commit/20a30712500efc196e6d36a8896ecd1fdcef0542))
* **web:** strip Recently Added inu prefix from homescreen row titles ([4413464](https://github.com/lostb1t/remux/commit/4413464a9cb5239ac19c299ff3db3652ded21537))


### Features

* add destructive flag to Task trait with confirmation modal for purge tasks ([3541250](https://github.com/lostb1t/remux/commit/3541250efd451f6cef8633b2bd90a6d3e1d4fb59))
* add filter rule groups with AND/OR nesting ([#55](https://github.com/lostb1t/remux/issues/55)) ([3bbadb9](https://github.com/lostb1t/remux/commit/3bbadb9ec15086dfef3ce80b8949337d61da711f))
* add support for mixed (movie and shows) collections ([#54](https://github.com/lostb1t/remux/issues/54)) ([620c6c3](https://github.com/lostb1t/remux/commit/620c6c32c2750c28ccb1cbdcd7750b5106689ee6))
* add TMDB popular, top rated and trending catalogs ([f5c5820](https://github.com/lostb1t/remux/commit/f5c5820e05c1eb7bb7a8f5b6a1df8b96d85f909b))
* add TMDB watch provider tags to movie and series metadata ([737fb03](https://github.com/lostb1t/remux/commit/737fb0329b175b0b61c6d142f8847d86458908a9))
* **deezer:** surface playlists as real Jellyfin playlists ([#60](https://github.com/lostb1t/remux/issues/60)) ([906cc36](https://github.com/lostb1t/remux/commit/906cc367712ccd76e814a0763a207bf1e84825de))
* extend TMDB search addon to support Movie and Series kinds ([fc6e62e](https://github.com/lostb1t/remux/commit/fc6e62ef20ad2410dde6b70798acfeddd7fe0215))
* make tmdb addon an system addon ([13e4b24](https://github.com/lostb1t/remux/commit/13e4b24710d2fe07c450f627a4cd97a9c18a1613))
* **meta:** Added language, studios and production locations including filters ([#52](https://github.com/lostb1t/remux/issues/52)) ([9b779d4](https://github.com/lostb1t/remux/commit/9b779d4f7b08762052a53ce40e8aae8aeecb0e10))
* popularity metrics ([#57](https://github.com/lostb1t/remux/issues/57)) ([2b8df7b](https://github.com/lostb1t/remux/commit/2b8df7b1b9633b07ce8da472aacb09aeaa709c9b))
* trakt addon with metrics ([#65](https://github.com/lostb1t/remux/issues/65)) ([ed6ee58](https://github.com/lostb1t/remux/commit/ed6ee5834e0e347d6f046c99ed14c87bb5e49e85))


### Performance Improvements

* skip relations batch-load when Fields doesn't include People/Genres/Studios ([b5d6775](https://github.com/lostb1t/remux/commit/b5d6775ca46b804abd3f69baf0a981a03c74add6))

## [0.10.2](https://github.com/lostb1t/remux/compare/v0.10.1...v0.10.2) (2026-06-24)


### Bug Fixes

* **web:** fix stream loading flicker on playback ([e0e4cc0](https://github.com/lostb1t/remux/commit/e0e4cc06b55ab658562cab67b5fe8ed822701e22))
* **web:** race conditions in async stream handling ([5fd3f2f](https://github.com/lostb1t/remux/commit/5fd3f2ff6f1d79f1032b6671031a4ddf0497a1bc))

## [0.10.1](https://github.com/lostb1t/remux/compare/v0.10.0...v0.10.1) (2026-06-24)


### Bug Fixes

* **hls:** use EXT-X-START for resumed TS-HLS instead of ffmpeg playlist ([#51](https://github.com/lostb1t/remux/issues/51)) ([8ca8fd3](https://github.com/lostb1t/remux/commit/8ca8fd33150d82711b0e7a723117902ad8633165))


### Performance Improvements

* load streams async on item details page for web ([#47](https://github.com/lostb1t/remux/issues/47)) ([9fcbd8d](https://github.com/lostb1t/remux/commit/9fcbd8d69fb45d727f368c7493fe46e0d9374acc))

# [0.10.0](https://github.com/lostb1t/remux/compare/v0.9.0...v0.10.0) (2026-06-23)


### Bug Fixes

* apply release filter to nextup ([#35](https://github.com/lostb1t/remux/issues/35)) ([#38](https://github.com/lostb1t/remux/issues/38)) ([78472b3](https://github.com/lostb1t/remux/commit/78472b33ab47374035940ef08cd89d42638ec586))
* hide recent theatrical-only movies until digital release confirmed ([e4f7eb1](https://github.com/lostb1t/remux/commit/e4f7eb1bbf414fe112af21dae0285c453ce8d698))
* **hls:** serve ffmpeg playlist for resumed ts-hls ([#43](https://github.com/lostb1t/remux/issues/43)) ([66c1ed1](https://github.com/lostb1t/remux/commit/66c1ed14e41b5b2e52fb99fb35ca1e64245f010b))
* **images:** proxy external image URLs instead of redirecting ([6076c56](https://github.com/lostb1t/remux/commit/6076c56e64e9527c818ec65309037722465f3504))
* override collection sort when SortName appears anywhere in sort list ([c1231d4](https://github.com/lostb1t/remux/commit/c1231d42790d345d141bc498d37e82af6e4d0788))
* prevent squash migration from re-running on every restart ([#36](https://github.com/lostb1t/remux/issues/36)) ([7c80a12](https://github.com/lostb1t/remux/commit/7c80a124c592bd5c1dc7de5585beeb8d464f06b2))
* return empty when includeItemTypes doesn't match collection content type ([a7f0d5b](https://github.com/lostb1t/remux/commit/a7f0d5b9e550c646b5ac069758f3d463a5fa6830))


### Features

* intro support ([#32](https://github.com/lostb1t/remux/issues/32)) ([#39](https://github.com/lostb1t/remux/issues/39)) ([ba23b31](https://github.com/lostb1t/remux/commit/ba23b310be9719d3f9c941e81f3e25137ad9ac28))


### Performance Improvements

* **images:** use sized TMDB image variants and populate ImageTags.Thumb ([9f6c4a5](https://github.com/lostb1t/remux/commit/9f6c4a540c9e23be011125291a6edb7fd33e0c11))

# [0.9.0](https://github.com/lostb1t/remux/compare/v0.8.0...v0.9.0) (2026-06-21)


### Bug Fixes

* external subtitles for web ([aa335f1](https://github.com/lostb1t/remux/commit/aa335f10fa4817e827620fb847d76f2f18e0b904))
* force nextup active-series join order ([#26](https://github.com/lostb1t/remux/issues/26)) ([fefccdf](https://github.com/lostb1t/remux/commit/fefccdf7f6608513a47f44032eb42322a8e00c9c))
* handle progress reports without play session id ([#29](https://github.com/lostb1t/remux/issues/29)) ([5833a3f](https://github.com/lostb1t/remux/commit/5833a3f6679b7d0863cae8f57beea819fcb14539))
* inherit runtime from ([a7a53cb](https://github.com/lostb1t/remux/commit/a7a53cbf6b1ba401bf24b1f5b32d754f4eb3fa07))
* nextup was missing imported nedia [#14](https://github.com/lostb1t/remux/issues/14) ([5ec7471](https://github.com/lostb1t/remux/commit/5ec7471655db82523d1c37e1203423a6f23cd971))
* optimize iptv purge ([4c64a89](https://github.com/lostb1t/remux/commit/4c64a89d4ed50020252855585d79d2ab3999057e))
* order continue watching by play date ([#19](https://github.com/lostb1t/remux/issues/19)) ([17ac545](https://github.com/lostb1t/remux/commit/17ac5454fcb714df12a61b81819a8aef9e5d61a9))
* pass --repo to gh release create to avoid missing git context ([99ad721](https://github.com/lostb1t/remux/commit/99ad721477228dbec84a45c8f75c83f9109632e5))
* persist probe data between stream refresh ([f4212dd](https://github.com/lostb1t/remux/commit/f4212dd5b18696fcd72ac271566fd252642356ac))
* query paramaters wrongly encoded resulting in wrong tmdb calls ([ef0ef77](https://github.com/lostb1t/remux/commit/ef0ef77a2b731cc2b07724875c59870295821cef))
* respect enable_user_data and normalize NextUp cutoff handling ([#21](https://github.com/lostb1t/remux/issues/21)) ([9270125](https://github.com/lostb1t/remux/commit/9270125e869a68b0c6f3f53de6a133a9e1b8350b))
* set DeliveryUrl on subtitle streams, respect device profile ([ac6c83b](https://github.com/lostb1t/remux/commit/ac6c83bb45698f63f65648b1adfce8c79c232ae4))
* use source bitrate as encoding target, cap at max_streaming_bitrate ([d17203e](https://github.com/lostb1t/remux/commit/d17203e5617f9381386f3045a2b098ee9e541f51))
* wrongly returning zero on items list with results ([d1125f1](https://github.com/lostb1t/remux/commit/d1125f16de8d32d8042ff9e8ddb707d6b96e0385))


### Features

* force plezy to reload versions ([4855d56](https://github.com/lostb1t/remux/commit/4855d560d0aed6ce9e9d2b734e15e3d7c9d1b2ab))
* Implement AudioLanguagePreference and RememberAudioSelections user settings ([46d1284](https://github.com/lostb1t/remux/commit/46d1284f6def125332707c58bd9bd035cbe7130d))

## [0.9.1](https://github.com/lostb1t/remux/compare/v0.9.0...v0.9.1) (2026-06-21)


### Bug Fixes

* pass --repo to gh release create to avoid missing git context ([99ad721](https://github.com/lostb1t/remux/commit/99ad721477228dbec84a45c8f75c83f9109632e5))
* query paramaters wrongly encoded resulting in wrong tmdb calls ([ef0ef77](https://github.com/lostb1t/remux/commit/ef0ef77a2b731cc2b07724875c59870295821cef))

# [0.9.0](https://github.com/lostb1t/remux/compare/v0.8.0...v0.9.0) (2026-06-21)


### Bug Fixes

* external subtitles for web ([aa335f1](https://github.com/lostb1t/remux/commit/aa335f10fa4817e827620fb847d76f2f18e0b904))
* force nextup active-series join order ([#26](https://github.com/lostb1t/remux/issues/26)) ([fefccdf](https://github.com/lostb1t/remux/commit/fefccdf7f6608513a47f44032eb42322a8e00c9c))
* handle progress reports without play session id ([#29](https://github.com/lostb1t/remux/issues/29)) ([5833a3f](https://github.com/lostb1t/remux/commit/5833a3f6679b7d0863cae8f57beea819fcb14539))
* inherit runtime from ([a7a53cb](https://github.com/lostb1t/remux/commit/a7a53cbf6b1ba401bf24b1f5b32d754f4eb3fa07))
* nextup was missing imported nedia [#14](https://github.com/lostb1t/remux/issues/14) ([5ec7471](https://github.com/lostb1t/remux/commit/5ec7471655db82523d1c37e1203423a6f23cd971))
* optimize iptv purge ([4c64a89](https://github.com/lostb1t/remux/commit/4c64a89d4ed50020252855585d79d2ab3999057e))
* order continue watching by play date ([#19](https://github.com/lostb1t/remux/issues/19)) ([17ac545](https://github.com/lostb1t/remux/commit/17ac5454fcb714df12a61b81819a8aef9e5d61a9))
* persist probe data between stream refresh ([f4212dd](https://github.com/lostb1t/remux/commit/f4212dd5b18696fcd72ac271566fd252642356ac))
* respect enable_user_data and normalize NextUp cutoff handling ([#21](https://github.com/lostb1t/remux/issues/21)) ([9270125](https://github.com/lostb1t/remux/commit/9270125e869a68b0c6f3f53de6a133a9e1b8350b))
* set DeliveryUrl on subtitle streams, respect device profile ([ac6c83b](https://github.com/lostb1t/remux/commit/ac6c83bb45698f63f65648b1adfce8c79c232ae4))
* use source bitrate as encoding target, cap at max_streaming_bitrate ([d17203e](https://github.com/lostb1t/remux/commit/d17203e5617f9381386f3045a2b098ee9e541f51))
* wrongly returning zero on items list with results ([d1125f1](https://github.com/lostb1t/remux/commit/d1125f16de8d32d8042ff9e8ddb707d6b96e0385))


### Features

* force plezy to reload versions ([4855d56](https://github.com/lostb1t/remux/commit/4855d560d0aed6ce9e9d2b734e15e3d7c9d1b2ab))
* Implement AudioLanguagePreference and RememberAudioSelections user settings ([46d1284](https://github.com/lostb1t/remux/commit/46d1284f6def125332707c58bd9bd035cbe7130d))

# [0.8.0](https://github.com/lostb1t/remux-server/compare/v0.7.0...v0.8.0) (2026-06-15)


### Bug Fixes

* missing channel guides ([e9bf908](https://github.com/lostb1t/remux-server/commit/e9bf9081aeac9865b1ee8aff2827bfa33ac47ca6))
* stream group lookup ([34ecf5e](https://github.com/lostb1t/remux-server/commit/34ecf5ec4595bd2b10c87f3d9a03c80e3a3de90c))


### Features

* downloads uses filename if avaiable ([1afc5f9](https://github.com/lostb1t/remux-server/commit/1afc5f93951e27d3eea35234503d492c47bdd258))

# [0.7.0](https://github.com/lostb1t/remux-server/compare/v0.6.0...v0.7.0) (2026-06-14)


### Bug Fixes

* enable download flag ([3ddf38d](https://github.com/lostb1t/remux-server/commit/3ddf38d1ac73bd89a5554117951c68ac6f078437))
* implement tree trait to tmdb addon ([a56c8ba](https://github.com/lostb1t/remux-server/commit/a56c8ba171cc630e0258a257faecc09b5817a356))
* make sure to load streams on audio endpoints ([0865b82](https://github.com/lostb1t/remux-server/commit/0865b8290076e75cef32384dc8b74cfa826cbbd1))


### Features

* add Jellyfin SDK-compatible user config route ([#89](https://github.com/lostb1t/remux-server/issues/89)) ([02414e9](https://github.com/lostb1t/remux-server/commit/02414e9ea35fb204030fbbc5acc4ef416ef25a93))
* implement /Items/{id}/Similar endpoint ([#87](https://github.com/lostb1t/remux-server/issues/87)) ([e765b3e](https://github.com/lostb1t/remux-server/commit/e765b3ee205d7feaf866ade8c418765de4bf333d))
* set default internet quality for jellyfin web to auto ([4c7bc9c](https://github.com/lostb1t/remux-server/commit/4c7bc9c88c5e1bf5d5e8558a44165fce9523932a))

# [0.6.0](https://github.com/lostb1t/remux-server/compare/v0.5.0...v0.6.0) (2026-06-11)


### Bug Fixes

* auth for jellyfin desktop ([0f644e6](https://github.com/lostb1t/remux-server/commit/0f644e670676bfbba0aac1491e7ee9fae4ff2414))


### Features

* add recommendations endpoints ([#83](https://github.com/lostb1t/remux-server/issues/83)) ([57b8226](https://github.com/lostb1t/remux-server/commit/57b82267e2665aeca263250dd5e08998206e0228))

# [0.5.0](https://github.com/lostb1t/remux-server/compare/v0.4.0...v0.5.0) (2026-06-10)


### Bug Fixes

* add music kinds to the media refresh task ([d62f2ea](https://github.com/lostb1t/remux-server/commit/d62f2ea3c5c6ed23049dbae30a8da294c81694ba))
* deezer track numbers ([133f099](https://github.com/lostb1t/remux-server/commit/133f099bc371dc054c84ce7cdcd490861f3a5eb7))
* deleted segments regardless of extension ([7052375](https://github.com/lostb1t/remux-server/commit/7052375a7f06c727c1aa9414985b7c89a52c872c))
* missing streams for local episodes ([722244f](https://github.com/lostb1t/remux-server/commit/722244fb206f0dafbd16e211b1da62f4f5a3e3be))
* music genres  ([#78](https://github.com/lostb1t/remux-server/issues/78)) ([eaa88ec](https://github.com/lostb1t/remux-server/commit/eaa88ecf1bd0b132214b1137ecbdd6aaae1e7d62))
* playlist crud ([7bb0d7b](https://github.com/lostb1t/remux-server/commit/7bb0d7b98f87d83333a12840567a69e211922b21))
* remove country code from parental rating ([df88ea6](https://github.com/lostb1t/remux-server/commit/df88ea62dd6cd89ec482c620e1ee93346e6c842c))


### Features

* add clear image cache task ([62834be](https://github.com/lostb1t/remux-server/commit/62834be14353c103fd08ed7a399ff58264e424fc))
* Add eclipse spotiFLAC and Monochrome addons ([#77](https://github.com/lostb1t/remux-server/issues/77)) ([2cf26b8](https://github.com/lostb1t/remux-server/commit/2cf26b8aeda27ea98b98fe164e4f321cc8b15688))
* Add option to disable video transcoding ([#76](https://github.com/lostb1t/remux-server/issues/76)) ([8ea1f71](https://github.com/lostb1t/remux-server/commit/8ea1f7166cfe0d6806c392ef727efe65644dc3d6))
* add sort and filter options for latest endpoints ([#75](https://github.com/lostb1t/remux-server/issues/75)) ([424e3b0](https://github.com/lostb1t/remux-server/commit/424e3b03e725939c6b1b33d0ad51e81e7f044774))
* add support for rtsp streams ([19013f7](https://github.com/lostb1t/remux-server/commit/19013f7fe703714159ad3afc402702e4654caff2))
* adding remote control endpoints and subtitle search endpoints ([#82](https://github.com/lostb1t/remux-server/issues/82)) ([8c31373](https://github.com/lostb1t/remux-server/commit/8c313734418aa69b4fd969fae18ecf1fcc0ed88b))
* import media during jellyfin favorites sync ([#79](https://github.com/lostb1t/remux-server/issues/79)) ([bf3d44b](https://github.com/lostb1t/remux-server/commit/bf3d44bea23405997d6e4e162a4dd15e12d889db))
* set sane homescreen defaults ([9acb85d](https://github.com/lostb1t/remux-server/commit/9acb85ddc1245ff4802c54362c5211f4c76aa081))
* support multiple paths in opendal addons ([6e6995e](https://github.com/lostb1t/remux-server/commit/6e6995ebb39bc51edc539375aea59babec8ec6d7))


### Performance Improvements

* add composite index on media_relations(left_media_id, weight) ([0aa7077](https://github.com/lostb1t/remux-server/commit/0aa70776a1acd7266348d555eeb5aece28169ed1))

# [0.4.0](https://github.com/lostb1t/remux-server/compare/v0.3.0...v0.4.0) (2026-05-30)


### Bug Fixes

* duplicate persons ([ad35109](https://github.com/lostb1t/remux-server/commit/ad35109491ffa9898eab56d63f4994626672e35d))
* fix corrupted external_ids case ([15a7e40](https://github.com/lostb1t/remux-server/commit/15a7e4023bc6dee6db48038c9ec27b39f88e098f))
* force h264 for encoding ([2619ead](https://github.com/lostb1t/remux-server/commit/2619eadf21c1b28e3fd3f693500627de73bd5897))
* libraries not showing when a user has filters ([4422031](https://github.com/lostb1t/remux-server/commit/44220316fe388a7fb20b5c132bf3a92d6093cd86))
* missing intro endpoint ([11cf16d](https://github.com/lostb1t/remux-server/commit/11cf16dfdfed9e67614fae707b9ae25d75a50377))
* nextup images ([3426268](https://github.com/lostb1t/remux-server/commit/342626865242c7a4c337912a3730d751fba14b05))
* people metadata ([80738ab](https://github.com/lostb1t/remux-server/commit/80738ab1952faa1a601e3a461e4179dd1bd5303d))
* scheduler not triggering ([2d00040](https://github.com/lostb1t/remux-server/commit/2d000401c36a40d6317bc95a42ffa04739a178a5))
* several EPG fixes ([42ce21c](https://github.com/lostb1t/remux-server/commit/42ce21cb14b3acc81cb5971ebc73fd6ce672faab))


### Features

* add clear cache task ([afcff08](https://github.com/lostb1t/remux-server/commit/afcff08512c25d1c5b03b2105ee38885b4414c1b))
* add Deezer SDK to remux-sdks ([ae90995](https://github.com/lostb1t/remux-server/commit/ae9099517fca0ea478b2dfac0ad1d72429b8f8a5))
* add max stream and remote search settings to user ([cdfeb90](https://github.com/lostb1t/remux-server/commit/cdfeb90b571f124ec55b5e7f715f73452dc558b8))
* extend user filters form ([95bbc5a](https://github.com/lostb1t/remux-server/commit/95bbc5a762b081cda1addf49fc7e67f14c196375))
* fallback to tmdb id if imdb does not resolve for stremio ([12c6ac4](https://github.com/lostb1t/remux-server/commit/12c6ac47cf63c289bdd08f2ce64febc48f6a5aa7))
* Mark parents played if all episodes are played and vice versa ([#71](https://github.com/lostb1t/remux-server/issues/71)) ([9e515d4](https://github.com/lostb1t/remux-server/commit/9e515d42ec195103d5311148dbc6df54357e93e9))
* per user stream filter ([718135b](https://github.com/lostb1t/remux-server/commit/718135bd449a0397e5534e414e8a9735f9b2f0d8))

# [0.3.0](https://github.com/lostb1t/remux-server/compare/v0.2.0...v0.3.0) (2026-05-19)


### Bug Fixes

* add vaapi docker packages and give qsv higher prio then vaapi ([1be17ab](https://github.com/lostb1t/remux-server/commit/1be17abbc96abb4992cd0cb02f9eb05faf9dbcd8))
* delete shows ([073bc76](https://github.com/lostb1t/remux-server/commit/073bc7670a88a45fd0ed5c490ce88a7b22e4aa80))
* docker hw packages ([ab7ad5c](https://github.com/lostb1t/remux-server/commit/ab7ad5c670dfe2680fc1d06957bb6e96cc94334c))
* external id field serialization ([c314013](https://github.com/lostb1t/remux-server/commit/c31401311d20c5b2fbd38936da1ebe4f196de31d))
* give catalog filter its onw field ([9331d3f](https://github.com/lostb1t/remux-server/commit/9331d3fa0f2c5e6fd088b377c5cf4daa3de687fb))
* hide catalog tags ([7a04651](https://github.com/lostb1t/remux-server/commit/7a04651e574c09929b8ba9833db9d90d048ef611))
* infuse fixes ([4c0cf2e](https://github.com/lostb1t/remux-server/commit/4c0cf2ee116c97433404db2c1073f67de265002a))
* loosen up digital release date filter ([5662a85](https://github.com/lostb1t/remux-server/commit/5662a859aeaf7263309e82e304d0762a52569935))
* missing enum variants ([336f0f4](https://github.com/lostb1t/remux-server/commit/336f0f485621bd6be7084b5e5637c86d7ecf344e))
* nissing migrations ([26fb94e](https://github.com/lostb1t/remux-server/commit/26fb94ecbdd43d3b7e40c9e3d66e8714ce8f8e7c))
* quickconnect ([3e541a7](https://github.com/lostb1t/remux-server/commit/3e541a7aaac6cf94575082ab12ff6a5c6bdc0205))
* report transcode info for remux sessions ([4b9d640](https://github.com/lostb1t/remux-server/commit/4b9d64094f91ce12d56ce1280a54572908b2cc83))
* wrong timestamps for date fields ([865a189](https://github.com/lostb1t/remux-server/commit/865a189f33f92362ec1889339e53b21e3c21afe9))


### Features

* add tonemapping packages for intel and more robust hw device detection ([62df8f7](https://github.com/lostb1t/remux-server/commit/62df8f7c2bab0d177769396db549e07291e4453d))
* HW acceleration ([#61](https://github.com/lostb1t/remux-server/issues/61)) ([fe7c0ac](https://github.com/lostb1t/remux-server/commit/fe7c0ac57b46096cb299cfb894a47944033ceb31))
* image support including avatars and auto generated collection images ([#62](https://github.com/lostb1t/remux-server/issues/62)) ([6bee985](https://github.com/lostb1t/remux-server/commit/6bee9854f50fedc1c2bab1b32045b35b4f8063cc))
* implement client log endpoint ([b884edc](https://github.com/lostb1t/remux-server/commit/b884edccd1431d31bc208fdff61a267488b227a1))
* stream fallback ([#63](https://github.com/lostb1t/remux-server/issues/63)) ([dd9c1ad](https://github.com/lostb1t/remux-server/commit/dd9c1ad225d9b97860942e641afa86ee54220e33))
* stream groups ([#64](https://github.com/lostb1t/remux-server/issues/64)) ([1854c4a](https://github.com/lostb1t/remux-server/commit/1854c4a36662e8b406f8dc5b10b02dd35a9dd6ed))
* user avatar support ([dbb76f2](https://github.com/lostb1t/remux-server/commit/dbb76f2b9125714ff5255af787b9fd63a52766e0))

# [0.2.0](https://github.com/lostb1t/remux-server/compare/v0.1.0...v0.2.0) (2026-05-10)


### Features

* add descriptions to tasks ([2f4f655](https://github.com/lostb1t/remux-server/commit/2f4f655bb10d41d96b431c40de4c29f533647431))
* clear addon indexes on purge ([1985249](https://github.com/lostb1t/remux-server/commit/19852492b120c0ded851bc4f8340c3a2a9f158ca))
* use proper parsing library for local files and support external id markers ([b24162f](https://github.com/lostb1t/remux-server/commit/b24162f5c5d4d591dadee0bac6ec2dc71e76f3f1))

# [0.1.0](https://github.com/lostb1t/remux-server/compare/v0.0.0...v0.1.0) (2026-05-10)


### Bug Fixes

* add default tmdb key ([501e6b8](https://github.com/lostb1t/remux-server/commit/501e6b8146cab947268f76c9da6da2df9c7793e5))
* add playback percentage to userdata ([6ef206a](https://github.com/lostb1t/remux-server/commit/6ef206abe5f2b245911acc3e08aaebb1b722cda7))
* always re-encode audio to AAC in HLS transcoding ([aa1444e](https://github.com/lostb1t/remux-server/commit/aa1444ed1fca5b8f41553ab039b124b3826a72a2))
* android tv playback ([df23949](https://github.com/lostb1t/remux-server/commit/df239496fcf77912761a55b6db4e9eaf26ebe276))
* client fixes ([#12](https://github.com/lostb1t/remux-server/issues/12)) ([3dea5ec](https://github.com/lostb1t/remux-server/commit/3dea5ec06ca3d31d469b89c6e2cb15e44625d4bc))
* fix optional fields ([f970df4](https://github.com/lostb1t/remux-server/commit/f970df4eb12f4c53ec6f626345e792407d696256))
* fix userdata not saving correctly and implement resume endpoints ([1c3daef](https://github.com/lostb1t/remux-server/commit/1c3daefb2f59337929c748e525a3a18db204a7f5))
* lower upsert chunk limit ([3437d92](https://github.com/lostb1t/remux-server/commit/3437d92c110dcbd516b189cd3267ee116b4552b0))
* revert item creation to 0.25 ([5278589](https://github.com/lostb1t/remux-server/commit/5278589e544acf604e96668d018759214eec13fa))
* test ([9c336d3](https://github.com/lostb1t/remux-server/commit/9c336d3b48af25e9e6653ad36c1a7212047591da))
* wip ([28cd9b2](https://github.com/lostb1t/remux-server/commit/28cd9b2a7eee3e3e9fa6d3a6ed663686578ffff7))
* wip ([fda6e10](https://github.com/lostb1t/remux-server/commit/fda6e1043b554ff19beebfaecbd4c303cdc6a44d))
* wip ([328107f](https://github.com/lostb1t/remux-server/commit/328107f0b057cf3e14b8bacb1fd126c26fb1cd2b))
* wip ([a506219](https://github.com/lostb1t/remux-server/commit/a50621975563d4092e50bbbbf93fe1bf57bbcb6c))
* wip ([df3ba0f](https://github.com/lostb1t/remux-server/commit/df3ba0f9d6fa19b9d5c102654e2e1c86c6d6e932))
* wip ([bf2e817](https://github.com/lostb1t/remux-server/commit/bf2e817d918c1ad35fdc8bba9870d5ce37376bcc))
* wip ([22a3f2a](https://github.com/lostb1t/remux-server/commit/22a3f2a95dc197006f3021fba5c80028790f8445))
* wip ([0a4604d](https://github.com/lostb1t/remux-server/commit/0a4604de83485b920bceb2b6a93c8c233aa304a6))
* wip ([b33d11d](https://github.com/lostb1t/remux-server/commit/b33d11de6c1aeeed460a97275fa1310acf54fc24))
* wip ([9e25d89](https://github.com/lostb1t/remux-server/commit/9e25d896d4cf7ac47e8c1742168b88f300bcd032))
* wip ([5b6f649](https://github.com/lostb1t/remux-server/commit/5b6f64945e4fe6c8d125583e1923f08b6c9632f8))
* wip ([6af5e1a](https://github.com/lostb1t/remux-server/commit/6af5e1abeac8a0a1baee75d4f46e1209309d40c2))
* wip ([abc00df](https://github.com/lostb1t/remux-server/commit/abc00dfe342209ae83befd04b2e504184b8b9cd2))
* wip ([2a5f986](https://github.com/lostb1t/remux-server/commit/2a5f986531d5f40f95ef7ab85ed1421a179eea07))
* wip ([88b116e](https://github.com/lostb1t/remux-server/commit/88b116ef3dee9f2b6681d69300da02fa3e99fc23))
* wip ([3919ec3](https://github.com/lostb1t/remux-server/commit/3919ec3bcfb0aa9c2c22e2072e4d47bedd632977))
* wip ([041fa19](https://github.com/lostb1t/remux-server/commit/041fa19cbdea0a2aeb04d6ca570675bd4e3568fa))
* wip ([a16e0eb](https://github.com/lostb1t/remux-server/commit/a16e0eb8a263c70c2251bd9a43e56579d8699399))
* wip ([db0f091](https://github.com/lostb1t/remux-server/commit/db0f091c93e5463c2bbc94849e9bcc945f0e35c2))
* wip ([c0673b7](https://github.com/lostb1t/remux-server/commit/c0673b714ce6debad0eb7300ad0d039924a9227e))
* wip ([0b35965](https://github.com/lostb1t/remux-server/commit/0b35965dcf91f087e21d251bd8f2bd98a1f9a354))


### Features

* add dual web-client flow and Anfiteatro release installer ([#24](https://github.com/lostb1t/remux-server/issues/24)) ([a7fea9a](https://github.com/lostb1t/remux-server/commit/a7fea9abc5c75f1087a3666b45764fdfae7e0219))
* migrate to FFmpeg-based probing and transcoding, fix seeking ([b261008](https://github.com/lostb1t/remux-server/commit/b261008e9ec6c2ca8fd2bc7b248c751e8a1bf578))
* Music ([#26](https://github.com/lostb1t/remux-server/issues/26)) ([2729992](https://github.com/lostb1t/remux-server/commit/2729992bd97ed9c799a308e72f8d4045ae81660d))
* seek ([#19](https://github.com/lostb1t/remux-server/issues/19)) ([59667be](https://github.com/lostb1t/remux-server/commit/59667bedd664284ffce6228b5dfcfaefb6e71bbf))

# 1.0.0 (2026-05-10)


### Bug Fixes

* add default tmdb key ([501e6b8](https://github.com/lostb1t/remux-server/commit/501e6b8146cab947268f76c9da6da2df9c7793e5))
* add playback percentage to userdata ([6ef206a](https://github.com/lostb1t/remux-server/commit/6ef206abe5f2b245911acc3e08aaebb1b722cda7))
* always re-encode audio to AAC in HLS transcoding ([aa1444e](https://github.com/lostb1t/remux-server/commit/aa1444ed1fca5b8f41553ab039b124b3826a72a2))
* android tv playback ([df23949](https://github.com/lostb1t/remux-server/commit/df239496fcf77912761a55b6db4e9eaf26ebe276))
* client fixes ([#12](https://github.com/lostb1t/remux-server/issues/12)) ([3dea5ec](https://github.com/lostb1t/remux-server/commit/3dea5ec06ca3d31d469b89c6e2cb15e44625d4bc))
* fix optional fields ([f970df4](https://github.com/lostb1t/remux-server/commit/f970df4eb12f4c53ec6f626345e792407d696256))
* fix userdata not saving correctly and implement resume endpoints ([1c3daef](https://github.com/lostb1t/remux-server/commit/1c3daefb2f59337929c748e525a3a18db204a7f5))
* lower upsert chunk limit ([3437d92](https://github.com/lostb1t/remux-server/commit/3437d92c110dcbd516b189cd3267ee116b4552b0))
* revert item creation to 0.25 ([5278589](https://github.com/lostb1t/remux-server/commit/5278589e544acf604e96668d018759214eec13fa))
* test ([9c336d3](https://github.com/lostb1t/remux-server/commit/9c336d3b48af25e9e6653ad36c1a7212047591da))
* wip ([28cd9b2](https://github.com/lostb1t/remux-server/commit/28cd9b2a7eee3e3e9fa6d3a6ed663686578ffff7))
* wip ([fda6e10](https://github.com/lostb1t/remux-server/commit/fda6e1043b554ff19beebfaecbd4c303cdc6a44d))
* wip ([328107f](https://github.com/lostb1t/remux-server/commit/328107f0b057cf3e14b8bacb1fd126c26fb1cd2b))
* wip ([a506219](https://github.com/lostb1t/remux-server/commit/a50621975563d4092e50bbbbf93fe1bf57bbcb6c))
* wip ([df3ba0f](https://github.com/lostb1t/remux-server/commit/df3ba0f9d6fa19b9d5c102654e2e1c86c6d6e932))
* wip ([bf2e817](https://github.com/lostb1t/remux-server/commit/bf2e817d918c1ad35fdc8bba9870d5ce37376bcc))
* wip ([22a3f2a](https://github.com/lostb1t/remux-server/commit/22a3f2a95dc197006f3021fba5c80028790f8445))
* wip ([0a4604d](https://github.com/lostb1t/remux-server/commit/0a4604de83485b920bceb2b6a93c8c233aa304a6))
* wip ([b33d11d](https://github.com/lostb1t/remux-server/commit/b33d11de6c1aeeed460a97275fa1310acf54fc24))
* wip ([9e25d89](https://github.com/lostb1t/remux-server/commit/9e25d896d4cf7ac47e8c1742168b88f300bcd032))
* wip ([5b6f649](https://github.com/lostb1t/remux-server/commit/5b6f64945e4fe6c8d125583e1923f08b6c9632f8))
* wip ([6af5e1a](https://github.com/lostb1t/remux-server/commit/6af5e1abeac8a0a1baee75d4f46e1209309d40c2))
* wip ([abc00df](https://github.com/lostb1t/remux-server/commit/abc00dfe342209ae83befd04b2e504184b8b9cd2))
* wip ([2a5f986](https://github.com/lostb1t/remux-server/commit/2a5f986531d5f40f95ef7ab85ed1421a179eea07))
* wip ([88b116e](https://github.com/lostb1t/remux-server/commit/88b116ef3dee9f2b6681d69300da02fa3e99fc23))
* wip ([3919ec3](https://github.com/lostb1t/remux-server/commit/3919ec3bcfb0aa9c2c22e2072e4d47bedd632977))
* wip ([041fa19](https://github.com/lostb1t/remux-server/commit/041fa19cbdea0a2aeb04d6ca570675bd4e3568fa))
* wip ([a16e0eb](https://github.com/lostb1t/remux-server/commit/a16e0eb8a263c70c2251bd9a43e56579d8699399))
* wip ([db0f091](https://github.com/lostb1t/remux-server/commit/db0f091c93e5463c2bbc94849e9bcc945f0e35c2))
* wip ([c0673b7](https://github.com/lostb1t/remux-server/commit/c0673b714ce6debad0eb7300ad0d039924a9227e))
* wip ([0b35965](https://github.com/lostb1t/remux-server/commit/0b35965dcf91f087e21d251bd8f2bd98a1f9a354))


### Features

* add dual web-client flow and Anfiteatro release installer ([#24](https://github.com/lostb1t/remux-server/issues/24)) ([a7fea9a](https://github.com/lostb1t/remux-server/commit/a7fea9abc5c75f1087a3666b45764fdfae7e0219))
* migrate to FFmpeg-based probing and transcoding, fix seeking ([b261008](https://github.com/lostb1t/remux-server/commit/b261008e9ec6c2ca8fd2bc7b248c751e8a1bf578))
* Music ([#26](https://github.com/lostb1t/remux-server/issues/26)) ([2729992](https://github.com/lostb1t/remux-server/commit/2729992bd97ed9c799a308e72f8d4045ae81660d))
* seek ([#19](https://github.com/lostb1t/remux-server/issues/19)) ([59667be](https://github.com/lostb1t/remux-server/commit/59667bedd664284ffce6228b5dfcfaefb6e71bbf))

# 1.0.0 (2026-03-27)

### Bug Fixes

* always re-encode audio to AAC in HLS transcoding ([aa1444e](https://github.com/Remuxd/remux-server/commit/aa1444ed1fca5b8f41553ab039b124b3826a72a2))
* revert item creation to 0.25 ([5278589](https://github.com/Remuxd/remux-server/commit/5278589e544acf604e96668d018759214eec13fa))
* wip ([3919ec3](https://github.com/Remuxd/remux-server/commit/3919ec3bcfb0aa9c2c22e2072e4d47bedd632977))
* wip ([041fa19](https://github.com/Remuxd/remux-server/commit/041fa19cbdea0a2aeb04d6ca570675bd4e3568fa))
* wip ([a16e0eb](https://github.com/Remuxd/remux-server/commit/a16e0eb8a263c70c2251bd9a43e56579d8699399))
* wip ([db0f091](https://github.com/Remuxd/remux-server/commit/db0f091c93e5463c2bbc94849e9bcc945f0e35c2))
* wip ([c0673b7](https://github.com/Remuxd/remux-server/commit/c0673b714ce6debad0eb7300ad0d039924a9227e))
* wip ([0b35965](https://github.com/Remuxd/remux-server/commit/0b35965dcf91f087e21d251bd8f2bd98a1f9a354))


### Features

* migrate to FFmpeg-based probing and transcoding, fix seeking ([b261008](https://github.com/Remuxd/remux-server/commit/b261008e9ec6c2ca8fd2bc7b248c751e8a1bf578))

# 1.0.0 (2026-03-27)


### Bug Fixes

* always re-encode audio to AAC in HLS transcoding ([aa1444e](https://github.com/Remuxd/remux-server/commit/aa1444ed1fca5b8f41553ab039b124b3826a72a2))
* revert item creation to 0.25 ([5278589](https://github.com/Remuxd/remux-server/commit/5278589e544acf604e96668d018759214eec13fa))
* wip ([3919ec3](https://github.com/Remuxd/remux-server/commit/3919ec3bcfb0aa9c2c22e2072e4d47bedd632977))
* wip ([041fa19](https://github.com/Remuxd/remux-server/commit/041fa19cbdea0a2aeb04d6ca570675bd4e3568fa))
* wip ([a16e0eb](https://github.com/Remuxd/remux-server/commit/a16e0eb8a263c70c2251bd9a43e56579d8699399))
* wip ([db0f091](https://github.com/Remuxd/remux-server/commit/db0f091c93e5463c2bbc94849e9bcc945f0e35c2))
* wip ([c0673b7](https://github.com/Remuxd/remux-server/commit/c0673b714ce6debad0eb7300ad0d039924a9227e))
* wip ([0b35965](https://github.com/Remuxd/remux-server/commit/0b35965dcf91f087e21d251bd8f2bd98a1f9a354))


### Features

* migrate to FFmpeg-based probing and transcoding, fix seeking ([b261008](https://github.com/Remuxd/remux-server/commit/b261008e9ec6c2ca8fd2bc7b248c751e8a1bf578))
