# Boris for macOS (native, Rust)

A native macOS nostr reader, plus a browser extension
that turns any link into a nostr bookmark and is then easily readable from Boris. Compatible with web Boris (read.withboris.com): same event kinds and tags, so all three see the same list and highlights.

h/t **Gigi** for the seed:
https://github.com/nostr-reader/boris

## Fastest way to get started?

Download the binary from the releases page.

## Sign-in

- **Primary:** your `nsec` is stored in the macOS login Keychain (service `com.withboris.native`). It never leaves the machine.

The extension has its own copy of the key, encrypted with a passphrase
(NIP-49) and unlocked once per browser session (`chrome.storage.session`, memory only).

## Events

| Kind  | Use |
|-------|-----|
| 39701 | Web bookmarks (NIP-B0): the main reading list. `d` = URL without scheme. |
| 10003 / 30003 / 30001 | NIP-51 bookmark lists (public + encrypted private items) |
| 30023 | Long-form articles |
| 9802  | Highlights (NIP-84), queried by `r` (URL) or `a` (article) |
| 5     | Deletions (NIP-09): removing a bookmark, or Undo in the extension |
| 10002 | Relay lists (NIP-65): your relays, plus authors' relays when fetching their articles |

## Layout

```
crates/
  boris-core     Document model, event types, highlight anchoring. Pure, unit-tested.
  boris-reader   Fetch + Readability (dom_smoothie) + HTML/markdown → Document.
  boris-nostr    Keychain key storage, local nostrdb store, relays (nostr-sdk), reading list I/O.
  boris-mac      AppKit UI via objc2: sidebar | reader (NSTextView) | highlights.
extension/       Chromium MV3 extension: ⌥⇧B saves the current tab as a kind 39701 bookmark.
scripts/bundle.sh  Builds target/Boris.app.
```

### Local-first storage

Every event received from any relay is written to a local **nostrdb** store
(`~/Library/Application Support/com.withboris.native/nostrdb`). Reads go to
the store first: the reading list loads in ~5 ms and stored notes, articles,
names and highlights open instantly. The network only syncs in the
background. After each sync the app prefetches every bookmarked note and
article (using relay hints), their authors' profiles, and the 15 newest web
articles (cached as extracted documents in `…/articles`, 7-day TTL).

**Startup is progressive.** The store opens and relays start connecting when
the app launches, before sign-in, so connections are warm when the session
starts (Primal's cache connection too). Each relay is asked for the list the
moment it connects; the sidebar shows the list as soon as any relay answers
(~0.3 s after signing in, in testing) and updates as more arrive. Two
background workers follow the latest list: one fetches titles for the visible
rows first (~1 s after sign-in), the other prepares contents for the top 50.
Rows still waiting show "Loading…".

Queries go only to relays that are already connected, so a lookup that finds
nothing costs one round trip instead of waiting out dead relays.

**License note:** nostrdb is GPL-3.0. It's used through nostr-sdk's
`NostrDatabase` trait (via `nostr-ndb`), so switching to the MIT-licensed
`nostr-lmdb` is a one-line change in `boris-nostr::open_db`. The one native
nostrdb query (`Session::local_referencing`, for `#e` tags) would then use the
generic filter.

`cargo run -p boris-nostr --example bench -- <npub> /tmp/db` times startup and
note opening; run it twice to compare a cold and a warm store.

### Audio

`<audio>` elements in articles (and audio files linked from notes) become an
inline player card. Decoding is in Rust (Symphonia via rodio) — Ogg Vorbis,
MP3, AAC/M4A, FLAC, WAV — so formats macOS can't play natively (Ogg) work.
Files are downloaded once into `…/audio`, then played from disk. Playback
continues while reading other items; ⌥⌘P plays/pauses.

### The reader pipeline

Every article (web page or NIP-23 long-form) becomes a `Document`, a tree of
blocks with inline spans. `Document::layout()` flattens it into **one canonical
string plus formatting ranges**. The AppKit renderer only applies attributes to
ranges, and highlight anchoring (`boris_core::anchor::find_quote`) searches the
same string. So highlight positions are pure, tested Rust, independent of the
UI, and a different renderer (e.g. GPUI) could reuse everything above it.

Anchoring tolerates whitespace, curly/straight quotes, dashes and case, and uses
a highlight's `context` tag to pick the right occurrence of a repeated phrase.

## Build & run

```sh
cargo test --workspace            # core, reader, nostr
cargo run -p boris-mac            # debug app
./scripts/bundle.sh               # target/Boris.app (ad-hoc signed)
BORIS_SIGN_IDENTITY="Developer ID Application: …" ./scripts/bundle.sh

cd extension && npm install && npm run build && npm test
# LibreWolf/Firefox: install extension/dist/boris-save-firefox.xpi (see below)
# Chrome/Brave/Arc:  chrome://extensions → Developer mode → Load unpacked → extension/dist/chrome
```

The extension test also writes `crates/boris-core/tests/fixtures/extension_bookmark.json`,
an event signed by the extension code, which the Rust interop test parses.

### Relays

`relays.json` (repo root) is shared by the app and the extension, so they
can't drift apart:

- **write** — open relays bookmarks, highlights and deletions are published to
  (plus the user's own NIP-65 write relays). The app reads from them too.
- **indexers** — profiles and relay lists only (read-only).
- **search** — extra places to look up notes by id (read-only; paid-to-write
  relays are fine here).

In the app, write relays have READ+WRITE capability and everything else is
READ-only, so writes never go to indexers or paid relays. The user's own
relays follow their NIP-65 markers; other authors' relays (used to find their
articles) are read-only.

**When the app fetches:** at launch (local list instantly, then a progressive
sync), continuously via a live subscription to the user's bookmark events
(so links saved in the extension appear within seconds), after waking from
sleep, every 15 minutes as a safety net, and on ⌘R.

**Relay settings** (⌘, or File → Relays…) are Boris-only: they never publish
a relay list (kind 10002). Each relay can be switched off, or read/write
toggled; relays can be added, removed one at a time or all at once, and the
defaults restored. Relay hints and other authors' relays are used read-only,
for that one lookup, and dropped after 5 idle minutes.

**Explore** (the screen Boris opens to; ✨ next to the sidebar button, or ⇧⌘E) is a feed of the newest 1,000
highlights from your read relays, in three levels: yours (cyan), people you
follow (orange) and everyone else (purple). "Trusted" limits everyone else to
authors the WoT relays (`wot.dergigi.com`, `wot.rejecttheframe.xyz`) carry;
if both are unreachable, people followed by people you follow count instead.

### Browser extension on LibreWolf / Firefox

LibreWolf (like Firefox) only installs signed add-ons permanently unless told
otherwise:

1. `about:config` → `xpinstall.signatures.required` → `false`
2. `about:addons` → ⚙︎ → Install Add-on From File… → `extension/dist/boris-save-firefox.xpi`
3. The options page opens: paste your nsec (or ncryptsec) and choose a passphrase.
4. Shortcut: ⌥⇧B (change at `about:addons` → ⚙︎ → Manage Extension Shortcuts).

### Development switches

| Env var | Effect |
|---|---|
| `BORIS_READONLY_NPUB=npub1…` | Browse any account read-only, without a key |
| `BORIS_DEV_SELECT=N` | Open row N when the list loads |
| `BORIS_DEV_SNAPSHOT=/tmp/x` | Write window PNGs (`/tmp/x-0.png` …) at 6s/14s/24s |
| `BORIS_DEBUG=1` | Log relay query counts and timings |
| `BORIS_DEV_FEED_SHOW=1111` | Explore levels for this run: mine, following, everyone, trusted |
| `BORIS_DEV_FEED_OPEN=N` | Open Explore card N at the first snapshot |
| `BORIS_DEV_RELAYS=1` | Open and snapshot the Relays window |
| `BORIS_DEV_MINE_COLOR=cyan\|teal\|#rrggbb` | Try another colour for your highlights |

Unsigned rebuilds change the binary's signature, so macOS may ask once per
build to let Boris read its Keychain item. A Developer ID build only asks once.

## Shortcuts

⇧⌘E Explore · ⌘, relays · ⌃⌘H cycle highlight display · ⌘N save link · ⌘L light/dark · ⌥⌘P play/pause audio · ⌘R refresh · ⇧⌘O open original · ⌘⌫ remove ·
⌘F find · ⌘+ / ⌘- / ⌘0 text size · ⌃⌘S sidebar · ⌥⌘I highlights panel

The toolbar has buttons for the sidebar (left), light/dark, and the highlights
panel (right). The light/dark choice is remembered; until one is made, Boris
follows the system appearance.

## Status

Done: reading list (web bookmarks + NIP-51 lists, private items, deletions,
offline cache), reader for web and long-form with images, highlights created,
shown and anchored (yours / people you follow), Explore highlight feed with
web-of-trust filter, archive, relay settings, save and remove links,
extension with shortcut, right-click save and Undo.

Next: Amber via nostrconnect, settings sync (NIP-78),
text-to-speech, removing NIP-51 list items, Firefox/Safari extension builds.
