# `boris://` URL scheme

So other apps can open something in Boris for macOS. The first caller is
notedeck: clicking a NIP-84 highlight (kind 9802) opens its source in Boris,
scrolled to that highlight. If no app claims `boris://`, notedeck falls back
to web Boris (`https://read.withboris.com/...`). This document is the
contract between the two.

## The URL

The routes mirror web Boris's routes (`src/App.tsx` in nostr-reader/boris),
so one source has the same path in both:

```
boris://r/<encodeURIComponent(url)>[?highlight=<64-hex event id>]
boris://a/<naddr>[?highlight=<64-hex event id>]
boris://e/<nevent | note | 64-hex id>[?highlight=<64-hex event id>]   (reserved, see below)
```

| Part | Meaning |
|---|---|
| `r/<encoded url>` | A web page. The whole URL is one percent-encoded path segment (JavaScript `encodeURIComponent`, Rust `urlencoding::encode`), so `/`, `?`, `&` and `#` inside it are escaped. |
| `a/<naddr>` | An addressable nostr event, as a NIP-19 `naddr`. Boris opens kind 30023 (long-form articles); notedeck only sends `a/` for kind 30023. Relay hints inside the `naddr` are used to find the article. |
| `e/<…>` | **Reserved** for a note (kind 1) by id, mirroring web Boris's `/e/:eventId`, for highlights whose source is a note (`e` tag). Senders shouldn't use it until Boris implements it; Boris treats it as unknown until then. |
| `highlight=<id>` | Optional. The id (hex) of the kind-9802 highlight that was clicked. Boris focuses and scrolls to it. |

Anything after `?` other than `highlight` is reserved: ignore unknown keys so
a newer sender doesn't break an older Boris.

### Web fallback

Web Boris only focuses a highlight when it navigates to it itself (React
Router state `{ highlightId, openHighlights: true }`, see
`HighlightItem.tsx` / `Bookmarks.tsx`); it doesn't read `?highlight=`. Until
it does, notedeck's fallback opens the right page without focusing the
highlight. The planned web change: `Bookmarks.tsx` also reads `?highlight=`
from the address, treats it like that navigation state, then removes it — so
`https://read.withboris.com/r/<encoded url>?highlight=<id>` and
`/a/<naddr>?highlight=<id>` behave like the `boris://` forms.

### Test vectors

These are produced by notedeck's tests
(`crates/notedeck/src/highlight.rs`, `boris_native_link_mirrors_the_web_route`):

```
boris://r/https%3A%2F%2Fexample.com%2Fa%20b?highlight=cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd
  → Web { url: "https://example.com/a b" } (exactly as decoded), focus highlight cdcd…cd

boris://a/naddr1…            (kind 30023, author <pk>, d "my-article")
  → Article { coordinate: "30023:<pk hex>:my-article" }
```

## What Boris needs to do

### 1. Claim the scheme

In `scripts/bundle.sh`, add to the generated `Info.plist`:

```xml
<key>CFBundleURLTypes</key>
<array>
  <dict>
    <key>CFBundleURLName</key><string>com.withboris.native</string>
    <key>CFBundleURLSchemes</key><array><string>boris</string></array>
  </dict>
</array>
```

macOS registers the claim when the app is launched or copied into an
Applications folder. A dev build in `target/` is registered the first time
it's launched. To register it without launching it, or to re-register it
after editing the plist:

```sh
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f target/Boris.app
```

notedeck finds the app through LaunchServices
(`NSWorkspace URLForApplicationToOpenURL:`), so the app's location doesn't
matter (`/Applications`, `~/Applications`, `target/`). If several copies are
registered, macOS picks one. Unregister stale copies with `lsregister -u`.

### 2. Receive the URL — the linked item always wins

Implement `application:openURLs:` on the `Controller` app delegate
(`crates/boris-mac/src/app.rs`, next to `applicationDidFinishLaunching:`):

```rust
#[unsafe(method(application:openURLs:))]
fn open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) { … }
```

AppKit calls this whether Boris is already running or is launched by the
URL. On a cold launch it can arrive while the sign-in prompt is showing,
before the session exists, or before the reading list loads
(`state.session`/`state.library` are `None`). Keep the most recent request
in the controller state as *pending*, and act on it as soon as the session
is ready (`Msg::Connected`).

**The linked item takes precedence over everything else:**

- `ensure_something_shown()` (reopen the last-read item when the first list
  arrives) must do nothing while a request is pending or being opened.
- A request replaces whatever item is open.
- Later list updates (sync, live updates) must not move the reader away
  from it.

Bring the window to the front either way.

### 3. Parse it (split across two crates)

`boris-core` has no Nostr dependency (it's pure and unit tested), so it can't
decode an `naddr`. Parsing is split:

**`boris-core`** — the scheme, route and parameters:

```rust
pub enum OpenTarget {
    Web { url: String },     // r/: percent-decoded, http(s) only, NOT normalised
    Naddr(String),           // a/: the raw naddr, decoded by boris-nostr
}

pub struct OpenRequest {
    pub target: OpenTarget,
    pub highlight: Option<String>, // 64-hex event id
}

pub fn parse_open_url(url: &str) -> Option<OpenRequest>;
```

- `r/…`: percent-decode the rest of the path into the page URL. Accept only
  `http`/`https`. Keep the decoded string **exactly** (see step 4).
- `a/…`: return the `naddr` string as-is.
- `e/…` and anything else: `None` for now.
- `highlight`: keep it only if it is 64 hex characters.
- Return `None` for a wrong host or a malformed value. Boris then just comes
  to the front and opens nothing.

The `r/` test vector is a `boris-core` test.

**`boris-nostr`** — resolve `Naddr` to an item target:

```rust
pub fn resolve_naddr(naddr: &str) -> Option<(ItemTarget, Vec<String> /* relay hints */)>;
```

Decode with `Nip19Coordinate`, accept only kind 30023, and return
`ItemTarget::Article { coordinate: "30023:<pk hex>:<d>" }` — the same
string `ReadingItem::key()` uses for articles — plus the `naddr`'s relay
hints. The `a/` test vector is a `boris-nostr` test.

### 4. Open the item, even one that isn't bookmarked

Two different comparisons, on purpose:

- **Finding the bookmarked row** uses `ReadingItem::key()`, which ignores
  `www.` and trailing slashes, so `https://x.com/post` finds a bookmark saved
  as `https://www.x.com/post/`.
- **Loading highlights** uses the decoded URL exactly as sent: highlights
  are looked up by their `r` tag, which is an exact string.

Then:

- If the reading list has an item with the request's key, select its row.
  That runs the existing path through `open_item`.
- Otherwise build a transient `ReadingItem` from the target (no title, no
  `web_bookmark`, not saved; an article carries the `naddr`'s first relay
  hint as `relay_hint`) and open it through the same code `open_item` uses
  (`library.cached`/`library.prepare`, then `load_highlights`). **Opening
  never bookmarks it.**
- For a transient item, the status line says "Not in your reading list" with
  a **Save** action. Save is the user's choice and publishes:
  - a web page: a kind 39701 web bookmark (as ⌥⇧B and the save field do);
  - an article: an `a` entry added to the user's kind 10003 bookmark list.

**Local-network safety.** Any web page can trigger a `boris://` link (the
browser asks first). For an `r/` URL that is **not** already bookmarked,
Boris refuses hosts that are, or resolve to, loopback, private (RFC 1918 /
unique-local), link-local or unspecified addresses, and says so instead of
fetching. Bookmarked URLs open as usual.

### 5. Focus the highlight

`load_highlights` delivers highlights twice: first from the local store,
then again after asking relays. On **each** delivery, look for the one whose
`event_id` equals `highlight`; when found, call `reveal_highlight(i)` (it
focuses the highlight, scrolls to its anchor and fades it back) and stop
looking, so a later delivery doesn't move the reader again.

If neither delivery contains it — not on Boris's relays yet, or its `r` tag
is a different spelling of the URL than the one opened — fetch the highlight
event itself by id (`Session::fetch_event`, which also tries the search
relays), add it to the item's highlights, and focus it. If it can't be
found at all, or its text isn't in this version of the page, open the item
at the top with nothing focused.

## Acceptance checks

With the app built (`scripts/bundle.sh`) and registered:

```sh
# a web page, not bookmarked: opens it, "Not in your reading list · Save", list unchanged
open 'boris://r/https%3A%2F%2Fexample.com%2F'

# a bookmarked page: selects its row (also with www./trailing-slash differences)
open "boris://r/$(python3 -c 'import urllib.parse,sys;print(urllib.parse.quote(sys.argv[1],safe=""))' '<a bookmarked url>')"

# an article by naddr, focusing a known highlight of it
open 'boris://a/<naddr>?highlight=<9802 event id>'

# a highlight that isn't on Boris's relays (or whose r tag spells the URL differently):
# still focused, via fetching the highlight by id
open 'boris://r/<encoded url>?highlight=<9802 id known only to other relays>'

# while Boris is not running: launches it; after sign-in the linked page opens,
# not the last-read item
osascript -e 'quit app "Boris"'; open 'boris://r/https%3A%2F%2Fexample.com%2F'

# same, with the sign-in prompt showing first (no key in the Keychain):
# after signing in, the linked page opens
open 'boris://r/https%3A%2F%2Fexample.com%2F'

# local network, not bookmarked: refused with a message, nothing fetched
open 'boris://r/http%3A%2F%2F192.168.1.1%2F'
open 'boris://r/http%3A%2F%2Flocalhost%3A8080%2F'

# malformed or reserved: comes to the front, opens nothing, doesn't crash
open 'boris://x/nonsense'
open 'boris://e/note1abc'
```

From notedeck, clicking a highlight with a web or article source should
open Boris (not the browser), scrolled to that highlight. Check what
notedeck will see with:

```sh
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -dump | grep -B2 -A2 'boris:'
```
