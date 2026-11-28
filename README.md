# Boris. Native macOS Nostr Reader.

A native macOS nostr reader, plus a browser extension
that turns any link into a nostr bookmark and is then easily readable from Boris. Compatible with web Boris (read.withboris.com): same event kinds and tags, so all three see the same list and highlights.

h/t **Gigi** for the seed:
https://github.com/nostr-reader/boris

## Fastest way to get started?

Download the binary from the releases page.

## Sign-in

Your `nsec` is stored in the macOS login Keychain (service `com.withboris.native`). It never leaves the machine.

The extension has its own copy of the key, encrypted with a passphrase
(NIP-49) and unlocked once per browser session (`chrome.storage.session`, memory only).

### Browser extension on LibreWolf / Firefox

LibreWolf (like Firefox) only installs signed add-ons permanently unless told
otherwise:

1. `about:config` → `xpinstall.signatures.required` → `false`
2. `about:addons` → ⚙︎ → Install Add-on From File… → `extension/dist/boris-browser-extension-firefox.xpi`
3. The options page opens: paste your nsec and choose a passphrase.
4. Shortcut: ⌥⇧B (change at `about:addons` → ⚙︎ → Manage Extension Shortcuts).

### Browser extension on Chrome / Brave / Edge / Arc

Chromium browsers only install store extensions directly, so load it unpacked:

1. Unzip `extension/dist/boris-browser-extension-chrome.zip` somewhere permanent (the browser
   loads it from that folder, so don't delete it).
2. `chrome://extensions` (Brave: `brave://extensions`) → turn on **Developer mode**
   → **Load unpacked** → pick the folder.
3. The options page opens: paste your nsec and choose a passphrase.
4. Shortcut: ⌥⇧B (change at `chrome://extensions/shortcuts`).

Same code as the Firefox build, publishing to the same relays.

## Shortcuts

⌘N save link · ⌘L light/dark · ⌥⌘P play/pause audio · ⌘R refresh · ⇧⌘O open original · ⌘⌫ remove ·
⌘F find · ⌘+ / ⌘- / ⌘0 text size · ⌃⌘S sidebar · ⌥⌘I highlights panel

The toolbar has buttons for the sidebar (left), light/dark, and the highlights
panel (right). The light/dark choice is remembered; until one is made, Boris
follows the system appearance.

### Relays

`relays.json` (repo root) is shared by the app and the extension, so they
can't drift apart; however relays are configurable.

In the app, write relays have READ+WRITE capability and everything else is
READ-only, so writes never go to indexers or paid relays. The user's own
relays follow their NIP-65 markers; other authors' relays (used to find their
articles) are read-only.

**When the app fetches:** at launch (local list instantly, then a progressive
sync), continuously via a live subscription to the user's bookmark events
(so links saved in the extension appear within seconds), after waking from
sleep, every 15 minutes as a safety net, and on ⌘R. File → Relay Status…
shows every relay's role and connection state.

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

## Build & run

```sh
cd extension && npm install && npm run build && npm test
# LibreWolf/Firefox: install extension/dist/boris-browser-extension-firefox.xpi (see below)
# Chrome/Brave/Arc:  chrome://extensions → Developer mode → Load unpacked → extension/dist/chrome
```

The extension test also writes `crates/boris-core/tests/fixtures/extension_bookmark.json`,
an event signed by the extension code, which the Rust interop test parses.