//! The application controller: window, panes, menus, and all user actions.
//!
//! UI lives on the main thread. Network work runs on a Tokio runtime and
//! reports back through [`post`], which hops to the main queue and calls
//! [`Controller::handle`].

use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use boris_core::anchor::find_quote;
use boris_core::events::{web_bookmark_identifier, ItemTarget, ReadingItem};
use boris_core::{Document, Highlight};
use boris_nostr::{keychain, Keys, Session};
use boris_reader::Reader;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSUserInterfaceItemIdentification,
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSControlTextEditingDelegate, NSEventModifierFlags, NSFont,
    NSImage, NSLineBreakMode, NSMenu, NSMenuItem, NSScrollView, NSSplitViewController, NSSplitViewItem,
    NSTableColumn, NSTableView, NSTableViewDataSource, NSTableViewDelegate, NSTableViewStyle, NSTextField,
    NSTextFieldCell, NSTextView, NSTextViewDelegate, NSView, NSViewController, NSWindow, NSWindowStyleMask,
    NSWorkspace, NSTextDelegate, NSToolbarDelegate, NSMenuDelegate, NSTextFieldDelegate, NSSearchFieldDelegate,
};
use objc2_foundation::{
    NSAttributedString, NSData, NSInteger, NSMutableAttributedString, NSNotification, NSNotificationCenter, NSObject,
    NSObjectProtocol, NSPoint, NSRange, NSRect, NSSize, NSString, NSURL,
};

use crate::library::{Library, WARM_COUNT};
use crate::render::{self, ns, Rendered, COLUMN_WIDTH};

// ---------------------------------------------------------------------------
// Async plumbing
// ---------------------------------------------------------------------------

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime"))
}

fn spawn(f: impl Future<Output = ()> + Send + 'static) {
    runtime().spawn(f);
}

thread_local! {
    static CONTROLLER: OnceCell<Retained<Controller>> = const { OnceCell::new() };
}

/// Messages from background tasks to the UI.
enum Msg {
    Connected(Session, Library, ListFeed),
    Profile(String),
    List(Result<Vec<ReadingItem>, String>),
    Document { gen: u64, result: Result<crate::library::Prepared, String> },
    /// A highlight finished publishing (or failed); `pending` is its placeholder id.
    HighlightPublished { gen: u64, pending: String, result: Result<Highlight, String> },
    Highlights { gen: u64, list: Vec<Highlight> },
    Image { gen: u64, index: usize, bytes: Vec<u8> },
    Saved(Result<ReadingItem, String>),
    /// A deletion finished (or failed: the item is put back).
    Removed { item: ReadingItem, result: Result<boris_nostr::Removal, String> },
    /// An archive / unarchive finished (or failed: the flag is flipped back).
    Archived { item: ReadingItem, archived: bool, result: Result<(), String> },
    /// Something was put back by ⌘Z; the list is refreshed from the store.
    Restored(Result<String, String>),
    /// Development: write a PNG of the window to this path.
    Snapshot(String),
    /// Progress text for the status line.
    Status(String),
    /// Relay settings + connection states, for the Relays window.
    RelayRows(Vec<(boris_nostr::relays::RelaySetting, bool)>),
    /// A relay's NIP-11 limits, checked before adding it.
    RelayProbed { url: String, limits: Vec<String> },
    /// Re-sync the reading list (e.g. after waking from sleep).
    Refresh,
    /// Relay roles and states, for the status window.
    /// One step of a focused highlight fading back to soft.
    Fade { gen: u64, token: u64, strength: f64 },
    /// Development: select a row (as a click would).
    DevSelect(usize),
    /// A linked highlight fetched by id (it wasn't among the item's highlights).
    LinkedHighlight { gen: u64, highlight: Highlight },
    /// The last saved trust answer (shown until the fresh check finishes).
    FeedTrustCached(boris_nostr::Trust),
    /// The feed's highlights (and your circle), from the store or a sync.
    Feed { highlights: Vec<Highlight>, circle: HashSet<String> },
    FeedNames(std::collections::HashMap<String, String>),
    OpenFeedHighlight { highlight: Highlight, hint: Option<String> },
    FeedTrust(boris_nostr::Trust),
    /// Titles resolved in the background, merged into whatever list is shown.
    Titles(Vec<ReadingItem>),
    /// Development: flip light/dark.
    DevToggleTheme,
    /// Development: select reader text (UTF-16 location, length).
    DevSelectText(usize, usize),
    /// Someone's profile (see [`Viewing`]): their name, list, highlights.
    ProfileName { gen: u64, name: String },
    /// `done`: relays have answered (an empty list is then really empty).
    ProfileList { gen: u64, items: Vec<ReadingItem>, done: bool },
    ProfileHighlights { gen: u64, list: Vec<Highlight>, done: bool },
    /// Saving someone's item to your list finished (`key`: the item's key).
    SavedToMine { key: String, result: Result<ReadingItem, String> },
    /// A typed npub / NIP-05 resolved (or not) to a public key.
    ProfileResolved(Result<boris_nostr::PublicKey, String>),
    /// Development: Edit → Find… then search for this text.
    DevFind(String),
    /// Development: send this action (a selector name) up the responder chain.
    DevAction(String),
    /// Development: type into the save field and press Return.
    DevField(String),
    /// Development: scroll the open PDF a little.
    DevPdfScroll,
    /// Development: click highlight `i` in the highlights column.
    DevFocusHighlight(usize),
    /// Development: press play on audio player `i`.
    DevPlayAudio(usize),
    /// Development: click an in-document link to this anchor id.
    DevJump(String),
}

/// Where the local nostrdb store lives (separate from the Electron build's data).
fn data_dir() -> std::path::PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    std::path::Path::new(&home).join("Library/Application Support/com.withboris.native/nostrdb")
}

fn article_cache_dir() -> std::path::PathBuf {
    data_dir().with_file_name("articles")
}

/// Rows that fit on screen: their titles are fetched first.
const VISIBLE_ROWS: usize = 15;

/// Background work that follows the *latest* list: one worker resolves
/// titles for the visible rows, another prepares contents for the top
/// WARM_COUNT items. Each list update replaces what they work on next, so a
/// partial first answer never leaves them stuck on a stale list.
type ListFeed = tokio::sync::watch::Sender<Vec<ReadingItem>>;

fn start_workers(session: Session, library: Library) -> ListFeed {
    let (tx, rx) = tokio::sync::watch::channel(Vec::<ReadingItem>::new());
    let mut titles_rx = rx.clone();
    spawn(async move {
        while titles_rx.changed().await.is_ok() {
            let mut list = titles_rx.borrow_and_update().clone();
            let needs = list.iter().take(VISIBLE_ROWS).any(|i| i.title.is_none() && !i.missing && !matches!(i.target, ItemTarget::Web { .. }));
            if needs {
                session.prefetch_top(&mut list, VISIBLE_ROWS).await;
                post(Msg::Titles(list));
            }
        }
    });
    let mut warm_rx = rx;
    spawn(async move {
        while warm_rx.changed().await.is_ok() {
            let list = warm_rx.borrow_and_update().clone();
            if list.is_empty() {
                continue;
            }
            let n = list.len();
            let ready = library.warm(list).await;
            post(Msg::Status(format!("{n} to read \u{00B7} {ready} of the newest {} ready offline", WARM_COUNT.min(n))));
        }
    });
    tx
}

/// Syncs the list from relays, posting it as soon as any relay answers and
/// whenever it changes; the workers follow along. Then fetches the
/// remaining titles.
async fn sync_list(session: &Session, feed: &ListFeed) -> Vec<ReadingItem> {
    let t = std::time::Instant::now();
    let mut list = session
        .stream_reading_list(|list| {
            if list.is_empty() {
                return;
            }
            feed.send_replace(list.clone());
            post(Msg::List(Ok(list)));
        })
        .await;
    boris_nostr::log(|| format!("STAGE list synced: {} items in {:.2}s", list.len(), t.elapsed().as_secs_f64()));
    if list.is_empty() {
        post(Msg::Status("Nothing saved yet \u{2014} paste a link above to start".into()));
        return list;
    }
    feed.send_replace(list.clone());
    post(Msg::List(Ok(list.clone())));
    let t = std::time::Instant::now();
    session.prefetch(&mut list).await;
    boris_nostr::log(|| format!("STAGE titles: {:.2}s, {} still untitled", t.elapsed().as_secs_f64(), list.iter().filter(|i| i.title.is_none()).count()));
    post(Msg::Titles(list.clone()));
    list
}

fn library_dir() -> std::path::PathBuf {
    data_dir().parent().map(|p| p.to_path_buf()).unwrap_or_default()
}

/// Startup: the list straight from the local store (instant), then a
/// progressive relay sync. Workers resolve visible titles and prepare the
/// contents of the top items (documents, images, highlights) as the list
/// arrives, so opening them needs no network.
async fn load(session: Session) {
    let library = Library::new(session.clone(), Reader::new().with_cache(article_cache_dir()), library_dir());
    let feed = start_workers(session.clone(), library.clone());
    post(Msg::Connected(session.clone(), library.clone(), feed.clone()));
    let local = session.reading_list_local().await;
    boris_nostr::log(|| format!("STAGE local list: {} items ({} untitled)", local.len(), local.iter().filter(|i| i.title.is_none()).count()));
    if local.is_empty() {
        post(Msg::Status("Loading your reading list\u{2026}".into()));
    } else {
        post(Msg::List(Ok(local.clone())));
        feed.send_replace(local);
    }
    let profile_session = session.clone();
    spawn(async move {
        if let Some(name) = profile_session.profile(profile_session.public_key()).await.name {
            post(Msg::Profile(name));
        }
    });
    sync_list(&session, &feed).await;

    // Safety net: a quiet full re-sync every 15 minutes (the live subscription
    // covers new saves; this catches anything it missed, e.g. dropped connections).
    let (periodic, periodic_feed) = (session.clone(), feed.clone());
    spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15 * 60));
        tick.tick().await; // the first tick is immediate; we just synced
        loop {
            tick.tick().await;
            boris_nostr::log(|| "periodic re-sync".into());
            sync_list(&periodic, &periodic_feed).await;
        }
    });

    // Live: links saved elsewhere (e.g. the browser extension) appear right away.
    let (watcher, feed) = (session.clone(), feed.clone());
    let rt = runtime().handle().clone();
    session
        .watch_reading_list(move || {
            let (session, feed) = (watcher.clone(), feed.clone());
            rt.spawn(async move {
                let list = session.reading_list_local().await;
                if !list.is_empty() {
                    let n = list.len();
                    feed.send_replace(list.clone());
                    post(Msg::List(Ok(list)));
                    post(Msg::Status(format!("{n} to read \u{00B7} updated just now")));
                }
            });
        })
        .await;
}

/// Stored highlights at once, then whatever relays add.
async fn load_highlights(session: Session, target: ItemTarget, gen: u64) {
    post(Msg::Highlights { gen, list: session.highlights_local(&target).await });
    if let Ok(list) = session.highlights_for(&target).await {
        post(Msg::Highlights { gen, list });
    }
}

fn post(msg: Msg) {
    DispatchQueue::main().exec_async(move || {
        CONTROLLER.with(|c| {
            if let Some(c) = c.get() {
                c.handle(msg);
            }
        })
    });
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Ui {
    window: Retained<NSWindow>,
    table: Retained<NSTableView>,
    field: Retained<NSTextField>,
    /// Replaces the save field while viewing someone: "Viewing <name>",
    /// their highlights, back to your list.
    profile_bar: Retained<NSView>,
    profile_label: Retained<NSTextField>,
    /// Bookmark buttons at the end of each row (only while viewing someone).
    save_column: Retained<NSTableColumn>,
    /// Over the reader while viewing someone: back to them, and save.
    reader_bar: ReaderBar,
    /// A lone ‹ in the reader's corner after opening a highlight from Explore.
    feed_back: Retained<objc2_app_kit::NSButton>,
    status: Retained<NSTextField>,
    reader: Retained<NSTextView>,
    /// Shows a PDF's pages, in place of `reader`.
    pdf_view: Retained<objc2_pdf_kit::PDFView>,
    /// Tints the PDF pane to the reader's paper (see `pagetint`).
    pdf_tint: crate::pagetint::PaneTint,
    /// Find bar over the PDF (search field, "3 of 12", ‹ ›, Done).
    pdf_find: PdfFindBar,
    panel: Retained<NSTextView>,
    theme_item: Retained<objc2_app_kit::NSToolbarItem>,
    highlight_button: Retained<objc2_app_kit::NSBox>,
    sidebar_item: Retained<NSSplitViewItem>,
    filter_control: Retained<objc2_app_kit::NSSegmentedControl>,
    hl_nav_item: Retained<objc2_app_kit::NSToolbarItem>,
    hl_nav: Retained<objc2_app_kit::NSSegmentedControl>,
    hl_count_item: Retained<objc2_app_kit::NSToolbarItem>,
    hl_count: Retained<NSTextField>,
    hl_toggle_item: Retained<objc2_app_kit::NSToolbarItem>,
}

#[derive(Clone)]
struct ReaderBar {
    bar: Retained<NSView>,
    back: Retained<objc2_app_kit::NSButton>,
    save: Retained<objc2_app_kit::NSButton>,
    tint: Retained<objc2_app_kit::NSBox>,
}

/// Height of the bar over the reader while viewing someone.
const READER_BAR_HEIGHT: f64 = 38.0;

#[derive(Clone)]
struct PdfFindBar {
    bar: Retained<NSView>,
    field: Retained<objc2_app_kit::NSSearchField>,
    count: Retained<NSTextField>,
    nav: Retained<objc2_app_kit::NSSegmentedControl>,
}

/// Viewing someone else's profile is tinted this colour throughout: teal,
/// a cousin of your own blue, used by no highlight level.
fn viewing_color() -> Retained<NSColor> {
    NSColor::systemTealColor()
}

/// A tinted rounded backdrop filling `parent` (behind its other subviews).
fn tint_backdrop(mtm: MainThreadMarker, parent: &NSView, alpha: f64, radius: f64, border: bool) -> Retained<objc2_app_kit::NSBox> {
    let b = objc2_app_kit::NSBox::new(mtm);
    b.setBoxType(objc2_app_kit::NSBoxType::Custom);
    b.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
    b.setFillColor(&viewing_color().colorWithAlphaComponent(alpha));
    b.setBorderWidth(if border { 1.0 } else { 0.0 });
    b.setBorderColor(&viewing_color().colorWithAlphaComponent(0.55));
    b.setCornerRadius(radius);
    b.setFrame(parent.bounds());
    b.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
    parent.addSubview_positioned_relativeTo(&b, objc2_app_kit::NSWindowOrderingMode::Below, None);
    b
}

/// The reading list's column of save buttons.
const SAVE_COLUMN: &str = "save";

/// Height of the PDF find bar.
const FIND_BAR_HEIGHT: f64 = 34.0;

struct Current {
    item: ReadingItem,
    doc: Option<Document>,
    rendered: Option<Rendered>,
    highlights: Option<Vec<Highlight>>,
    /// Absolute reader ranges of anchored highlights, parallel to `highlights`.
    anchors: Vec<Option<NSRange>>,
    /// What new highlights attach to, and whose work it is (for the `p` tag).
    highlight_target: Option<ItemTarget>,
    source_author: Option<String>,
    /// Event id of the highlight being emphasised (others are soft), and how
    /// strongly (1.0 full → 0.0 soft) while it fades.
    focused: Option<String>,
    focus_strength: f64,
    /// Bumped on every new focus; fade steps from an older focus are ignored.
    fade_token: u64,
    /// Inline audio players in the reader.
    audio_cards: Vec<AudioCard>,
    /// Highlights opened by link (kept even if their author isn't followed).
    pinned: Vec<Highlight>,
    /// A PDF shown as its pages (then `anchors` are offsets in its text).
    pdf: Option<std::rc::Rc<crate::pdf::Pdf>>,
    /// PDF selections of anchored highlights, parallel to `highlights`.
    pdf_selections: Vec<Option<Retained<objc2_pdf_kit::PDFSelection>>>,
    /// Opened from a highlight in the Explore feed: the reader bar offers a
    /// way back to it.
    from_feed: bool,
    /// Find in the PDF: the query, its matches, and which one is current.
    pdf_find: Option<(String, Vec<Retained<objc2_pdf_kit::PDFSelection>>, usize)>,
}

/// An inline audio player laid over its placeholder in the reader text.
struct AudioCard {
    /// UTF-16 index of the placeholder character.
    index: usize,
    src: String,
    card: Retained<objc2_app_kit::NSBox>,
    button: Retained<objc2_app_kit::NSButton>,
    slider: Retained<objc2_app_kit::NSSlider>,
    time: Retained<NSTextField>,
}

#[derive(Default)]
struct State {
    ui: Option<Ui>,
    session: Option<Session>,
    reader: Reader,
    library: Option<Library>,
    feed: Option<ListFeed>,
    /// The full reading list.
    items: Vec<ReadingItem>,
    /// Indices into `items` of the rows shown (after the filter).
    view: Vec<usize>,
    /// `None` = all categories.
    filter: Option<boris_core::events::Category>,
    /// Highlights tinted in the reader ("all"), or not ("none").
    highlight_show: HighlightShow,
    explore: Explore,
    explore_ui: Option<ExploreUi>,
    /// Showing the Archive (finished items) instead of the reading list.
    show_archive: bool,
    /// What ⌘Z undoes, newest last.
    undo: Vec<UndoAction>,
    /// A boris:// link that arrived before the session was ready; it wins
    /// over reopening the last-read item.
    pending_link: Option<ReadingItem>,
    /// The Relays window, and its rows (settings + live status).
    relays_window: Option<RelaysWindow>,
    relay_rows: Vec<(boris_nostr::relays::RelaySetting, bool)>,
    /// From a link's `?highlight=`: (item key, highlight id, already fetched by id).
    focus_link: Option<(String, String, bool)>,
    current: Option<Current>,
    gen: u64,
    scale: f64,
    /// Someone else's profile, shown in place of your reading list.
    viewing: Option<Viewing>,
    /// Bumped per profile opened; late answers for an earlier one are dropped.
    profile_gen: u64,
    /// Your own display name (the window subtitle when not viewing someone).
    my_name: Option<String>,
    /// The next item opened comes from a highlight in the Explore feed.
    opening_from_feed: bool,
    /// Items being saved to your list while not viewing anyone (keys).
    saving_mine: HashSet<String>,
}

/// Viewing someone else: their public reading list in the sidebar (your
/// own is set aside meanwhile) and their highlights in the feed.
struct Viewing {
    /// Their public key (hex).
    pubkey: String,
    name: String,
    /// Your reading list, put back when you return to it.
    mine: Vec<ReadingItem>,
    highlights: Vec<Highlight>,
    /// Relays have answered for their highlights / their list.
    highlights_synced: bool,
    list_synced: bool,
    /// Items being saved to your list (keys).
    saving: HashSet<String>,
}

impl Viewing {
    /// Whether an item is in your own list already.
    fn in_mine(&self, key: &str) -> bool {
        self.mine.iter().any(|i| i.key() == key)
    }
}

/// The Relays window's views.
#[derive(Clone)]
struct RelaysWindow {
    window: Retained<NSWindow>,
    table: Retained<NSTableView>,
    field: Retained<NSTextField>,
    _delegate: Retained<RelaysTable>,
}

/// An action ⌘Z can undo.
enum UndoAction {
    /// Put back an item that was deleted.
    Restore { item: ReadingItem, removal: boris_nostr::Removal },
    /// Flip an item's archived state back.
    Archive { item: ReadingItem, was_archived: bool },
}

impl State {
    /// Recomputes the visible rows from the full list and the filter:
    /// the Archive view shows archived items; every other view hides them.
    fn rebuild_view(&mut self) {
        let (filter, archive) = (self.filter, self.show_archive);
        self.view = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| if archive { i.archived } else { !i.archived && filter.is_none_or(|f| i.category() == f) })
            .map(|(n, _)| n)
            .collect();
    }

    fn unread_count(&self) -> usize {
        self.items.iter().filter(|i| !i.archived).count()
    }

    fn at(&self, row: usize) -> Option<&ReadingItem> {
        self.items.get(*self.view.get(row)?)
    }

    fn row_of(&self, key: &str) -> Option<usize> {
        self.view.iter().position(|&n| self.items[n].key() == key)
    }
}

#[derive(Default)]
pub struct Ivars {
    state: RefCell<State>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BorisController"]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            // Open the store and start connecting to relays now, while the
            // window appears and the user signs in.
            spawn(async { boris_nostr::preconnect(&data_dir()).await; });
            self.build_ui();
            self.sign_in();
        }

        #[unsafe(method(application:openURLs:))]
        fn open_urls(&self, _app: &NSApplication, urls: &objc2_foundation::NSArray<NSURL>) {
            let last = urls.iter().last().and_then(|u| u.absoluteString()).map(|s| s.to_string());
            NSApplication::sharedApplication(mtm()).activate();
            if let Some(link) = last {
                self.open_link(&link);
            }
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _app: &NSApplication) -> bool {
            true
        }
    }

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, table: &NSTableView) -> NSInteger {
            let _ = table;
            self.ivars().state.borrow().view.len() as NSInteger
        }

        /// A row's save button was clicked.
        #[unsafe(method(tableView:setObjectValue:forTableColumn:row:))]
        fn set_object_value(&self, table: &NSTableView, _value: Option<&AnyObject>, col: Option<&NSTableColumn>, row: NSInteger) {
            if !col.is_some_and(|c| c.identifier().to_string() == SAVE_COLUMN) {
                return;
            }
            let item = self.ivars().state.borrow().at(row as usize).cloned();
            if let Some(item) = item {
                self.save_to_my_list(item);
            }
            // The button shows what's true (saving/saved), not the click's toggle.
            table.reloadData();
        }

        #[unsafe(method(tableView:objectValueForTableColumn:row:))]
        fn object_value(&self, table: &NSTableView, col: Option<&NSTableColumn>, row: NSInteger) -> *mut AnyObject {
            let _ = table;
            let state = self.ivars().state.borrow();
            if col.is_some_and(|c| c.identifier().to_string() == SAVE_COLUMN) {
                // On (filled bookmark) when it's in your list already.
                let on = match (state.at(row as usize), state.viewing.as_ref()) {
                    (Some(item), Some(v)) => v.in_mine(&item.key()),
                    _ => false,
                };
                let n: Retained<AnyObject> = Retained::into_super(Retained::into_super(Retained::into_super(objc2_foundation::NSNumber::new_bool(on))));
                return Retained::autorelease_return(n);
            }
            match state.at(row as usize) {
                Some(item) => {
                    let s: Retained<AnyObject> = Retained::into_super(Retained::into_super(Retained::into_super(row_string(item))));
                    Retained::autorelease_return(s)
                }
                None => std::ptr::null_mut(),
            }
        }

    }

    unsafe impl NSTableViewDelegate for Controller {
        /// Clicking a row's save button saves it without opening it.
        #[unsafe(method(tableView:shouldSelectRow:))]
        fn should_select_row(&self, table: &NSTableView, _row: NSInteger) -> objc2::runtime::Bool {
            let save_col = table.columnWithIdentifier(&ns(SAVE_COLUMN));
            objc2::runtime::Bool::new(!(save_col >= 0 && table.clickedColumn() == save_col))
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, n: &NSNotification) {
            let _ = n;
            let row = self.ui(|ui| ui.table.selectedRow());
            if let Some(row) = row.filter(|r| *r >= 0) {
                self.open_item(row as usize);
            }
        }
    }

    unsafe impl NSToolbarDelegate for Controller {
        #[unsafe(method(toolbarDefaultItemIdentifiers:))]
        fn toolbar_default_items(&self, _toolbar: &objc2_app_kit::NSToolbar) -> *mut objc2_foundation::NSArray<NSString> {
            Retained::autorelease_return(toolbar_identifiers())
        }

        #[unsafe(method(toolbarAllowedItemIdentifiers:))]
        fn toolbar_allowed_items(&self, _toolbar: &objc2_app_kit::NSToolbar) -> *mut objc2_foundation::NSArray<NSString> {
            Retained::autorelease_return(toolbar_identifiers())
        }

        #[unsafe(method(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn toolbar_item(
            &self,
            _toolbar: &objc2_app_kit::NSToolbar,
            identifier: &NSString,
            _will_insert: bool,
        ) -> *mut objc2_app_kit::NSToolbarItem {
            let id = identifier.to_string();
            let item = self.ui(|ui| match id.as_str() {
                THEME_ITEM => Some(ui.theme_item.clone()),
                HL_NAV_ITEM => Some(ui.hl_nav_item.clone()),
                HL_COUNT_ITEM => Some(ui.hl_count_item.clone()),
                HL_TOGGLE_ITEM => Some(ui.hl_toggle_item.clone()),
                EXPLORE_ITEM => Some(explore_toolbar_item(self)),
                _ => None,
            });
            match item.flatten() {
                Some(item) => Retained::autorelease_return(item),
                None => std::ptr::null_mut(),
            }
        }
    }

    unsafe impl NSMenuDelegate for Controller {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            let archived = self.context_item().map(|i| i.archived);
            if let Some(item) = menu.itemWithTag(3) {
                item.setTitle(&ns(if archived == Some(true) { "Move Back to Reading List" } else { "Archive" }));
            }
            let viewing = self.ivars().state.borrow().viewing.is_some();
            // Save: only on someone else's list; ticked off once it's in yours.
            if let Some(item) = menu.itemWithTag(5) {
                let saved = self.context_item().zip(self.ivars().state.borrow().viewing.as_ref().map(|v| v.mine.iter().map(|i| i.key()).collect::<HashSet<_>>())).is_some_and(|(i, mine)| mine.contains(&i.key()));
                item.setHidden(!viewing);
                item.setTitle(&ns(if saved { "In Your List" } else { "Save to My List" }));
                item.setEnabled(viewing && !saved && archived.is_some());
            }
            for tag in 1..=4 {
                if let Some(item) = menu.itemWithTag(tag) {
                    // Someone else's list is read-only.
                    item.setEnabled(archived.is_some() && !(viewing && tag >= 3));
                }
            }
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {
        /// In the PDF find field: Escape closes the bar, ⇧Return finds the previous match.
        #[unsafe(method(control:textView:doCommandBySelector:))]
        fn control_command(&self, control: &objc2_app_kit::NSControl, _tv: &NSTextView, command: Sel) -> objc2::runtime::Bool {
            let is_find = self.ui(|ui| std::ptr::eq(control, &**ui.pdf_find.field as &objc2_app_kit::NSControl)).unwrap_or(false);
            if !is_find {
                return objc2::runtime::Bool::NO;
            }
            if command == sel!(cancelOperation:) {
                self.close_pdf_find();
                return objc2::runtime::Bool::YES;
            }
            if command == sel!(insertNewline:) {
                self.pdf_find_search();
                return objc2::runtime::Bool::YES;
            }
            if command == sel!(insertBacktab:) || command == sel!(insertNewlineIgnoringFieldEditor:) {
                self.pdf_find_step(-1);
                return objc2::runtime::Bool::YES;
            }
            objc2::runtime::Bool::NO
        }
    }
    unsafe impl NSTextFieldDelegate for Controller {}
    unsafe impl NSSearchFieldDelegate for Controller {}
    unsafe impl NSTextDelegate for Controller {}

    unsafe impl NSTextViewDelegate for Controller {
        #[unsafe(method(textViewDidChangeSelection:))]
        fn selection_changed(&self, notification: &NSNotification) {
            let is_reader = self
                .ui(|ui| notification.object().is_some_and(|o| std::ptr::eq(&*o as *const AnyObject as *const NSTextView, &*ui.reader)))
                .unwrap_or(false);
            if is_reader {
                self.update_highlight_button();
            }
        }

        #[unsafe(method(textView:menu:forEvent:atIndex:))]
        fn context_menu(&self, text_view: &NSTextView, menu: &NSMenu, _event: &objc2_app_kit::NSEvent, _index: usize) -> *mut NSMenu {
            let is_reader = self.ui(|ui| std::ptr::eq(&*ui.reader, text_view)).unwrap_or(false);
            if is_reader && self.selection_to_highlight().is_some() {
                let mtm = mtm();
                let item = |title: &str, action: Sel| {
                    let i = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(title), Some(action), &ns("")) };
                    unsafe { i.setTarget(Some(self)) };
                    i
                };
                menu.insertItem_atIndex(&item("Highlight", sel!(highlightSelection:)), 0);
                menu.insertItem_atIndex(&item("Highlight with Comment\u{2026}", sel!(highlightWithComment:)), 1);
                menu.insertItem_atIndex(&NSMenuItem::separatorItem(mtm), 2);
            }
            // The open item isn't in your list (someone else's, or from Explore): offer to save it.
            if is_reader && self.current_not_in_my_list() {
                let mtm = mtm();
                let save = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns("Save to My List"), Some(sel!(saveToMyList:)), &ns("")) };
                unsafe { save.setTarget(Some(self)) };
                menu.addItem(&NSMenuItem::separatorItem(mtm));
                menu.addItem(&save);
            }
            menu as *const NSMenu as *mut NSMenu
        }

        #[unsafe(method(textView:clickedOnLink:atIndex:))]
        fn clicked_on_link(&self, text_view: &NSTextView, link: &AnyObject, _index: usize) -> objc2::runtime::Bool {
            let is_panel = self.ui(|ui| std::ptr::eq(&*ui.panel, text_view)).unwrap_or(false);
            let s = if let Some(u) = link.downcast_ref::<NSURL>() {
                u.absoluteString().map(|s| s.to_string()).unwrap_or_default()
            } else {
                link.downcast_ref::<NSString>().map(|s| s.to_string()).unwrap_or_default()
            };
            if let Some(i) = s.strip_prefix("boris-feed:").and_then(|n| n.parse::<usize>().ok()) {
                self.open_feed_highlight(i);
                return objc2::runtime::Bool::YES;
            }
            if let Some(i) = s.strip_prefix("boris-save:").and_then(|n| n.parse::<usize>().ok()) {
                let h = {
                    let state = self.ivars().state.borrow();
                    match (&state.viewing, state.explore.person) {
                        (Some(v), true) => v.highlights.get(i).cloned(),
                        _ => state.explore.highlights.get(i).cloned(),
                    }
                };
                if let Some(item) = h.as_ref().and_then(|h| item_for_source(&h.source)) {
                    self.save_to_my_list(item);
                }
                return objc2::runtime::Bool::YES;
            }
            if let Some(pk) = s.strip_prefix("boris-person:").and_then(boris_nostr::parse_public_key) {
                self.view_profile(pk);
                return objc2::runtime::Bool::YES;
            }
            if !is_panel {
                // Footnotes and other in-page links jump within the reader;
                // everything else opens in the browser (default behaviour).
                if let Some(id) = s.strip_prefix(boris_core::document::JUMP_PREFIX) {
                    self.jump_to_anchor(id);
                    return objc2::runtime::Bool::YES;
                }
                return objc2::runtime::Bool::NO;
            }
            if let Some(i) = s.strip_prefix("boris-highlight:").and_then(|n| n.parse::<usize>().ok()) {
                self.reveal_highlight(i);
            }
            objc2::runtime::Bool::YES
        }
    }

    impl Controller {
        #[unsafe(method(saveLink:))]
        fn action_save_link(&self, _sender: Option<&AnyObject>) {
            self.save_link();
        }

        #[unsafe(method(focusSaveField:))]
        fn action_focus_save(&self, _sender: Option<&AnyObject>) {
            self.ui(|ui| ui.window.makeFirstResponder(Some(&ui.field)));
        }

        #[unsafe(method(refresh:))]
        fn action_refresh(&self, _sender: Option<&AnyObject>) {
            self.refresh();
        }

        #[unsafe(method(deleteBookmark:))]
        fn action_delete(&self, _sender: Option<&AnyObject>) {
            self.delete_selected();
        }

        #[unsafe(method(openOriginal:))]
        fn action_open_original(&self, _sender: Option<&AnyObject>) {
            self.open_original();
        }

        #[unsafe(method(biggerText:))]
        fn action_bigger(&self, _sender: Option<&AnyObject>) {
            self.zoom(0.1);
        }

        #[unsafe(method(smallerText:))]
        fn action_smaller(&self, _sender: Option<&AnyObject>) {
            self.zoom(-0.1);
        }

        #[unsafe(method(actualSizeText:))]
        fn action_actual(&self, _sender: Option<&AnyObject>) {
            // A PDF goes back to fitting the pane.
            if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some()) {
                self.ui(|ui| unsafe { ui.pdf_view.setAutoScales(true) });
                return;
            }
            let delta = 1.0 - self.ivars().state.borrow().scale;
            self.zoom(delta);
        }

        #[unsafe(method(audioToggle:))]
        fn action_audio_toggle(&self, sender: Option<&AnyObject>) {
            let tag = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSButton>()).map(|b| b.tag()).unwrap_or(0);
            self.toggle_audio(tag as usize);
        }

        #[unsafe(method(audioSeek:))]
        fn action_audio_seek(&self, sender: Option<&AnyObject>) {
            let Some(slider) = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSSlider>()) else { return };
            let src = self.ivars().state.borrow().current.as_ref().and_then(|c| c.audio_cards.get(slider.tag() as usize).map(|a| a.src.clone()));
            if src.is_some() && crate::audio::status().src == src {
                crate::audio::seek_fraction(slider.doubleValue());
            }
        }

        #[unsafe(method(playPauseAudio:))]
        fn action_play_pause_audio(&self, _sender: Option<&AnyObject>) {
            if !crate::audio::toggle_current() {
                self.toggle_audio(0);
            }
        }

        #[unsafe(method(audioTick:))]
        fn action_audio_tick(&self, _timer: Option<&AnyObject>) {
            self.update_audio_cards();
            // Keep the Relays window's connection dots current (every ~2s).
            let visible = self.ivars().state.borrow().relays_window.as_ref().is_some_and(|w| w.window.isVisible());
            let feed_due = {
                let e = &self.ivars().state.borrow().explore;
                e.visible && !e.syncing && boris_nostr::now() - e.last_sync >= FEED_RESYNC_SECS
            };
            if feed_due {
                self.sync_feed();
            }
            static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
            let now = boris_nostr::now();
            if visible && now >= LAST.load(std::sync::atomic::Ordering::Relaxed) + 2 {
                LAST.store(now, std::sync::atomic::Ordering::Relaxed);
                self.refresh_relay_rows();
            }
        }

        #[unsafe(method(didWake:))]
        fn action_did_wake(&self, _n: &NSNotification) {
            // Connections drop during sleep: re-sync once the network is back.
            boris_nostr::log(|| "woke from sleep: re-sync in 5s".into());
            spawn(async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                post(Msg::Refresh);
            });
        }

        #[unsafe(method(relayStatus:))]
        fn action_relay_status(&self, _sender: Option<&AnyObject>) {
            self.show_relays_window();
        }

        /// A switch in the Relays window: On, Read or Write for one relay.
        #[unsafe(method(relaySwitch:))]
        fn action_relay_switch(&self, sender: Option<&AnyObject>) {
            let Some(switch) = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSSwitch>()) else { return };
            let on = switch.state() == objc2_app_kit::NSControlStateValueOn;
            let column = switch.identifier().map(|i| i.to_string()).unwrap_or_default();
            let Some((setting, _)) = self.ivars().state.borrow().relay_rows.get(switch.tag() as usize).cloned() else { return };
            match column.as_str() {
                "enabled" => self.edit_relays(move |s| s.set_enabled(&setting.url, on)),
                "read" => self.edit_relays(move |s| s.set(&setting.url, on, setting.write)),
                "write" => self.edit_relays(move |s| s.set(&setting.url, setting.read, on)),
                _ => {}
            }
        }

        #[unsafe(method(showExplore:))]
        fn action_show_explore(&self, _sender: Option<&AnyObject>) {
            self.ivars().state.borrow_mut().explore.person = false;
            self.show_feed();
        }

        #[unsafe(method(feedLevels:))]
        fn action_feed_levels(&self, sender: Option<&AnyObject>) {
            let i = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSButton>()).map(|b| b.tag()).unwrap_or(-1);
            let Some(chips) = self.ivars().state.borrow().explore_ui.as_ref().map(|e| e.levels.clone()) else { return };
            let show = {
                let mut state = self.ivars().state.borrow_mut();
                let show = &mut state.explore.show;
                match i {
                    0 => show.mine = !show.mine,
                    1 => show.following = !show.following,
                    2 => show.everyone = !show.everyone,
                    _ => return,
                }
                *show
            };
            mark_feed_levels(&chips, show);
            show.save();
            self.render_feed();
        }

        #[unsafe(method(feedTrusted:))]
        fn action_feed_trusted(&self, sender: Option<&AnyObject>) {
            let on = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSSwitch>()).is_none_or(|s| s.state() == objc2_app_kit::NSControlStateValueOn);
            let show = {
                let mut state = self.ivars().state.borrow_mut();
                state.explore.show.trusted = on;
                state.explore.show
            };
            show.save();
            self.render_feed();
        }

        #[unsafe(method(relayAdd:))]
        fn action_relay_add(&self, _sender: Option<&AnyObject>) {
            self.start_add_relay();
        }

        #[unsafe(method(relayRemove:))]
        fn action_relay_remove(&self, _sender: Option<&AnyObject>) {
            let row = self.ivars().state.borrow().relays_window.as_ref().map(|w| w.table.selectedRow()).unwrap_or(-1);
            let url = usize::try_from(row).ok().and_then(|r| self.ivars().state.borrow().relay_rows.get(r).map(|(s, _)| s.url.clone()));
            if let Some(url) = url {
                self.edit_relays(move |s| s.remove(&url));
            }
        }

        #[unsafe(method(relayRemoveAll:))]
        fn action_relay_remove_all(&self, _sender: Option<&AnyObject>) {
            if confirm(mtm(), "Remove all relays?", "Boris won't be able to load or publish anything until you add relays or restore the defaults.", "Remove All") {
                self.edit_relays(|s| s.remove_all());
            }
        }

        #[unsafe(method(relayRestore:))]
        fn action_relay_restore(&self, _sender: Option<&AnyObject>) {
            self.edit_relays(|s| s.restore_defaults());
        }

        #[unsafe(method(rowOpen:))]
        fn action_row_open(&self, _sender: Option<&AnyObject>) {
            if let Some(item) = self.context_item() {
                open_item_in_browser(&item);
            }
        }

        #[unsafe(method(rowSave:))]
        fn action_row_save(&self, _sender: Option<&AnyObject>) {
            if let Some(item) = self.context_item() {
                self.save_to_my_list(item);
            }
        }

        #[unsafe(method(rowCopy:))]
        fn action_row_copy(&self, _sender: Option<&AnyObject>) {
            if let Some(item) = self.context_item() {
                let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
                pb.clearContents();
                unsafe { pb.setString_forType(&ns(&item_link(&item)), objc2_app_kit::NSPasteboardTypeString) };
                self.set_status("Link copied");
            }
        }

        #[unsafe(method(rowArchive:))]
        fn action_row_archive(&self, _sender: Option<&AnyObject>) {
            if let Some(item) = self.context_item() {
                self.toggle_archive(item);
            }
        }

        #[unsafe(method(rowDelete:))]
        fn action_row_delete(&self, _sender: Option<&AnyObject>) {
            if let Some(item) = self.context_item() {
                self.delete_item(item);
            }
        }

        #[unsafe(method(archiveSelected:))]
        fn action_archive_selected(&self, _sender: Option<&AnyObject>) {
            if let Some(item) = self.selected_item() {
                self.toggle_archive(item);
            }
        }

        #[unsafe(method(undoLastChange:))]
        fn action_undo_last(&self, _target: Option<&AnyObject>) {
            self.undo_last_change();
        }

        /// Edit → Find…, Find Next/Previous. Reaches here when nothing in the
        /// responder chain took it (e.g. focus is on the reading list, or a
        /// PDF is shown): sends it to whatever is open in the middle.
        #[unsafe(method(performTextFinderAction:))]
        fn action_find(&self, sender: Option<&AnyObject>) {
            let tag = sender.and_then(|s| s.downcast_ref::<NSMenuItem>()).map(|m| m.tag()).unwrap_or(1);
            self.find(tag, sender);
        }

        #[unsafe(method(viewProfile:))]
        fn action_view_profile(&self, _sender: Option<&AnyObject>) {
            self.prompt_view_profile();
        }

        #[unsafe(method(backToMyList:))]
        fn action_back_to_my_list(&self, _sender: Option<&AnyObject>) {
            self.exit_profile();
        }

        #[unsafe(method(showProfileHighlights:))]
        fn action_show_profile_highlights(&self, _sender: Option<&AnyObject>) {
            self.show_profile_highlights();
        }

        #[unsafe(method(profileBack:))]
        fn action_profile_back(&self, _sender: Option<&AnyObject>) {
            let (viewing, from_feed, person) = {
                let state = self.ivars().state.borrow();
                (state.viewing.is_some(), state.current.as_ref().is_some_and(|c| c.from_feed), state.explore.person)
            };
            self.ui(|ui| unsafe { ui.table.deselectAll(None) });
            if viewing && (!from_feed || person) {
                self.show_profile_highlights();
            } else if from_feed {
                // Back to the feed, where you were (it was only hidden).
                self.ivars().state.borrow_mut().explore.person = false;
                self.show_feed();
            }
        }

        #[unsafe(method(saveToMyList:))]
        fn action_save_to_my_list(&self, _sender: Option<&AnyObject>) {
            let item = self.ivars().state.borrow().current.as_ref().map(|c| c.item.clone());
            if let Some(item) = item {
                self.save_to_my_list(item);
            }
        }

        #[unsafe(method(pdfFind:))]
        fn action_pdf_find(&self, _sender: Option<&AnyObject>) {
            self.pdf_find_search();
        }

        #[unsafe(method(pdfFindNav:))]
        fn action_pdf_find_nav(&self, sender: Option<&AnyObject>) {
            let seg = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSSegmentedControl>()).map(|c| c.selectedSegment()).unwrap_or(1);
            self.pdf_find_step(if seg == 0 { -1 } else { 1 });
        }

        #[unsafe(method(pdfFindDone:))]
        fn action_pdf_find_done(&self, _sender: Option<&AnyObject>) {
            self.close_pdf_find();
        }

        #[unsafe(method(pdfScrolled:))]
        fn action_pdf_scrolled(&self, _n: &NSNotification) {
            let shown = self.ui(|ui| !ui.highlight_button.isHidden() || unsafe { ui.pdf_view.currentSelection() }.is_some()).unwrap_or(false);
            if shown {
                self.update_highlight_button();
            }
        }

        #[unsafe(method(pdfSelectionChanged:))]
        fn action_pdf_selection_changed(&self, _n: &NSNotification) {
            self.update_highlight_button();
        }

        #[unsafe(method(highlightNav:))]
        fn action_highlight_nav(&self, sender: Option<&AnyObject>) {
            let seg = sender.and_then(|s| s.downcast_ref::<objc2_app_kit::NSSegmentedControl>()).map(|c| c.selectedSegment()).unwrap_or(1);
            self.step_highlight(if seg == 0 { -1 } else { 1 });
        }

        #[unsafe(method(nextHighlight:))]
        fn action_next_highlight(&self, _sender: Option<&AnyObject>) {
            self.step_highlight(1);
        }

        #[unsafe(method(previousHighlight:))]
        fn action_previous_highlight(&self, _sender: Option<&AnyObject>) {
            self.step_highlight(-1);
        }

        /// ⌃⌘H: All → Mine → Following → None → All.
        #[unsafe(method(toggleHighlights:))]
        fn action_toggle_highlights(&self, _sender: Option<&AnyObject>) {
            let show = self.ivars().state.borrow().highlight_show;
            self.set_highlight_show(HighlightShow::from_tag((show.tag() + 1) % 4));
        }

        #[unsafe(method(setHighlightShow:))]
        fn action_set_highlight_show(&self, sender: Option<&AnyObject>) {
            let tag = sender.and_then(|s| s.downcast_ref::<NSMenuItem>()).map(|i| i.tag()).unwrap_or(0);
            self.set_highlight_show(HighlightShow::from_tag(tag));
        }

        #[unsafe(method(filterChanged:))]
        fn action_filter_changed(&self, _sender: Option<&AnyObject>) {
            let segment = self.ui(|ui| ui.filter_control.selectedSegment()).unwrap_or(0);
            if segment == ARCHIVE_SEGMENT {
                self.set_view(None, true);
            } else {
                self.set_filter(segment_filter(segment));
            }
        }

        #[unsafe(method(highlightSelection:))]
        fn action_highlight(&self, _sender: Option<&AnyObject>) {
            self.create_highlight(false);
        }

        #[unsafe(method(highlightWithComment:))]
        fn action_highlight_comment(&self, _sender: Option<&AnyObject>) {
            self.create_highlight(true);
        }

        #[unsafe(method(systemThemeChanged:))]
        fn action_system_theme_changed(&self, _n: &NSNotification) {
            // The effective appearance updates just after this notification.
            DispatchQueue::main().exec_async(|| {
                CONTROLLER.with(|c| {
                    if let Some(c) = c.get() {
                        c.apply_paper();
                    }
                })
            });
        }

        #[unsafe(method(toggleTheme:))]
        fn action_toggle_theme(&self, _sender: Option<&AnyObject>) {
            self.set_dark(!is_dark(mtm()));
        }

        #[unsafe(method(signOut:))]
        fn action_sign_out(&self, _sender: Option<&AnyObject>) {
            self.sign_out();
        }

        #[unsafe(method(readerResized:))]
        fn action_reader_resized(&self, _n: &NSNotification) {
            self.center_column();
        }
    }
);

// Data source and delegate of the Relays window's table. It's view-based
// (switches and coloured lights); the reading list's table stays cell-based,
// which is why this isn't the controller.
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BorisRelaysTable"]
    struct RelaysTable;

    unsafe impl NSObjectProtocol for RelaysTable {}
    unsafe impl NSControlTextEditingDelegate for RelaysTable {}

    unsafe impl NSTableViewDataSource for RelaysTable {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table: &NSTableView) -> NSInteger {
            with_controller(|c| c.ivars().state.borrow().relay_rows.len()).unwrap_or(0) as NSInteger
        }
    }

    unsafe impl NSTableViewDelegate for RelaysTable {
        #[unsafe(method(tableView:viewForTableColumn:row:))]
        fn view_for(&self, table: &NSTableView, col: Option<&NSTableColumn>, row: NSInteger) -> *mut NSView {
            let Some(col) = col else { return std::ptr::null_mut() };
            let data = with_controller(|c| c.ivars().state.borrow().relay_rows.get(row as usize).cloned()).flatten();
            let Some((setting, connected)) = data else { return std::ptr::null_mut() };
            let view = relay_cell_view(&setting, connected, &col.identifier().to_string(), col.width(), table.rowHeight(), row);
            Retained::autorelease_return(view)
        }
    }
);

impl RelaysTable {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

fn with_controller<R>(f: impl FnOnce(&Controller) -> R) -> Option<R> {
    CONTROLLER.with(|c| c.get().map(|c| f(c)))
}

/// One cell of the Relays table: a traffic light, a label, or a switch.
fn relay_cell_view(
    setting: &boris_nostr::relays::RelaySetting,
    connected: bool,
    column: &str,
    width: f64,
    height: f64,
    row: NSInteger,
) -> Retained<NSView> {
    let mtm = mtm();
    let cell = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, width, height));
    match column {
        "enabled" | "read" | "write" => {
            let switch = objc2_app_kit::NSSwitch::new(mtm);
            switch.setControlSize(objc2_app_kit::NSControlSize::Small);
            switch.sizeToFit();
            let size = switch.frame().size;
            switch.setFrame(rect(((width - size.width) / 2.0).max(0.0), ((height - size.height) / 2.0).max(0.0), size.width, size.height));
            let on = match column {
                "enabled" => setting.enabled,
                "read" => setting.read,
                _ => setting.write,
            };
            switch.setState(if on { objc2_app_kit::NSControlStateValueOn } else { objc2_app_kit::NSControlStateValueOff });
            // Read/write roles are kept while a relay is off, but can't be changed.
            switch.setEnabled(column == "enabled" || setting.enabled);
            switch.setTag(row);
            switch.setIdentifier(Some(&ns(column)));
            with_controller(|c| unsafe {
                let target: &AnyObject = c;
                switch.setTarget(Some(target));
                switch.setAction(Some(sel!(relaySwitch:)));
            });
            cell.addSubview(&switch);
        }
        _ => {
            let (text, color, tip): (String, Retained<NSColor>, Option<&str>) = match column {
                // Traffic light: green connected, red not connected, grey off.
                "status" => match (setting.enabled, connected) {
                    (false, _) => ("\u{25CF}".into(), NSColor::tertiaryLabelColor(), Some("Off")),
                    (true, true) => ("\u{25CF}".into(), NSColor::systemGreenColor(), Some("Connected")),
                    (true, false) => ("\u{25CF}".into(), NSColor::systemRedColor(), Some("Not connected")),
                },
                "source" => (
                    match setting.source {
                        boris_nostr::relays::RelaySource::Default => "Default",
                        boris_nostr::relays::RelaySource::YourList => "Your list",
                        boris_nostr::relays::RelaySource::Added => "Added",
                    }
                    .into(),
                    if setting.enabled { NSColor::secondaryLabelColor() } else { NSColor::tertiaryLabelColor() },
                    None,
                ),
                _ => (
                    setting.url.trim_start_matches("wss://").to_string(),
                    if setting.enabled { NSColor::labelColor() } else { NSColor::tertiaryLabelColor() },
                    None,
                ),
            };
            let label = NSTextField::labelWithString(&ns(&text), mtm);
            label.setTextColor(Some(&color));
            label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            if column == "status" {
                label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
                label.setAlignment(objc2_app_kit::NSTextAlignment::Center);
            }
            label.setToolTip(tip.map(ns).as_deref());
            label.sizeToFit();
            let h = label.frame().size.height;
            label.setFrame(rect(2.0, ((height - h) / 2.0).max(0.0), (width - 4.0).max(0.0), h));
            label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
            cell.addSubview(&label);
        }
    }
    cell
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("main thread")
}

// ---------------------------------------------------------------------------
// Explore: the highlight feed
// ---------------------------------------------------------------------------

impl Controller {
    /// The middle column: the reader, with the feed stacked over it (hidden
    /// until shown).
    fn build_explore(&self, mtm: MainThreadMarker, reader_scroll: &NSScrollView) -> Retained<NSView> {
        let (w, h) = (640.0, 720.0);
        let middle = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, w, h));
        reader_scroll.setFrame(rect(0.0, 0.0, w, h));
        reader_scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        middle.addSubview(reader_scroll);

        let feed = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, w, h));
        feed.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        feed.setHidden(true);
        let header_h = 44.0;
        let scroll = NSTextView::scrollableTextView(mtm);
        scroll.setFrame(rect(0.0, 0.0, w, h - header_h));
        scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        let text = scroll.documentView().and_then(|v| v.downcast::<NSTextView>().ok()).expect("text view");
        text.setEditable(false);
        text.setSelectable(true);
        text.setUsesFindBar(true);
        text.setIncrementalSearchingEnabled(true);
        text.setTextContainerInset(NSSize::new(48.0, 20.0));
        unsafe {
            let keys: [&objc2_foundation::NSAttributedStringKey; 1] = [objc2_app_kit::NSCursorAttributeName];
            let values: [&AnyObject; 1] = [&objc2_app_kit::NSCursor::pointingHandCursor()];
            text.setLinkTextAttributes(Some(&objc2_foundation::NSDictionary::from_slices(&keys, &values)));
            text.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        feed.addSubview(&scroll);

        // Header: level toggles, "Trusted", and a summary.
        let header = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, h - header_h, w, header_h));
        header.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
        let target: &AnyObject = self;
        let show = FeedShow::saved();
        // Level filters: three chips, each on (tinted pill) or off (outline).
        let mut levels: Vec<LevelChip> = Vec::new();
        let mut x = 20.0;
        for (i, (_, label)) in FEED_LEVELS.into_iter().enumerate() {
            let button = unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns(label), Some(target), Some(sel!(feedLevels:)), mtm) };
            button.setBordered(false);
            button.setTag(i as NSInteger);
            button.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);
            button.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, unsafe { objc2_app_kit::NSFontWeightMedium })));
            button.setImage(dot_image(&NSColor::labelColor(), label, true).as_deref());
            button.sizeToFit();
            let bw = button.frame().size.width + 18.0;
            let chip = objc2_app_kit::NSBox::initWithFrame(objc2_app_kit::NSBox::alloc(mtm), rect(x, 10.0, bw, 24.0));
            chip.setBoxType(objc2_app_kit::NSBoxType::Custom);
            chip.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
            chip.setCornerRadius(12.0);
            chip.setBorderWidth(1.0);
            chip.setContentViewMargins(NSSize::new(0.0, 0.0));
            button.setFrame(rect(0.0, 0.0, bw, 24.0));
            chip.addSubview(&button);
            header.addSubview(&chip);
            levels.push(LevelChip { chip, button });
            x += bw + 6.0;
        }
        mark_feed_levels(&levels, show);
        let lw = x - 6.0 - 20.0;

        let trusted = objc2_app_kit::NSSwitch::new(mtm);
        trusted.setControlSize(objc2_app_kit::NSControlSize::Small);
        trusted.sizeToFit();
        let sw = trusted.frame().size;
        trusted.setFrameOrigin(NSPoint::new(20.0 + lw + 18.0, (header_h - sw.height) / 2.0));
        trusted.setState(if show.trusted { objc2_app_kit::NSControlStateValueOn } else { objc2_app_kit::NSControlStateValueOff });
        unsafe {
            trusted.setTarget(Some(target));
            trusted.setAction(Some(sel!(feedTrusted:)));
        }
        trusted.setToolTip(Some(&ns("Only show highlights from people in the web of trust (checked with WoT relays)")));
        header.addSubview(&trusted);
        let trusted_label = NSTextField::labelWithString(&ns("Trusted"), mtm);
        trusted_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        trusted_label.sizeToFit();
        let tl = trusted_label.frame().size;
        trusted_label.setFrameOrigin(NSPoint::new(20.0 + lw + 18.0 + sw.width + 6.0, (header_h - tl.height) / 2.0));
        header.addSubview(&trusted_label);

        let info = NSTextField::labelWithString(&ns(""), mtm);
        info.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        info.setTextColor(Some(&NSColor::secondaryLabelColor()));
        info.setAlignment(objc2_app_kit::NSTextAlignment::Right);
        info.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        let info_x = 20.0 + lw + 18.0 + sw.width + 6.0 + tl.width + 12.0;
        info.setFrame(rect(info_x, (header_h - 16.0) / 2.0, (w - info_x - 20.0).max(40.0), 16.0));
        info.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        header.addSubview(&info);
        let line = objc2_app_kit::NSBox::initWithFrame(objc2_app_kit::NSBox::alloc(mtm), rect(0.0, 0.0, w, 1.0));
        line.setBoxType(objc2_app_kit::NSBoxType::Separator);
        line.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        header.addSubview(&line);
        feed.addSubview(&header);
        middle.addSubview(&feed);

        let mut state = self.ivars().state.borrow_mut();
        state.explore.show = show;
        state.explore_ui = Some(ExploreUi { reader_scroll: reader_scroll.retain(), feed, text, levels, trusted, trusted_label, info });
        middle
    }

    fn explore_ui(&self) -> Option<ExploreUi> {
        self.ivars().state.borrow().explore_ui.clone()
    }

    // -----------------------------------------------------------------------
    // Other people's profiles
    // -----------------------------------------------------------------------

    /// File → View Profile…: asks for an npub, nprofile or NIP-05 address.
    fn prompt_view_profile(&self) {
        let Some(input) = prompt_profile(mtm()) else { return };
        let input = input.trim().to_string();
        if input.is_empty() || self.open_profile_input(&input, true) {
            return;
        }
        alert(mtm(), "That isn't a profile", "Paste an npub (npub1…), an nprofile, or a NIP-05 address like name@example.com.");
    }

    /// Opens the profile `input` names, if it names one: an npub or
    /// nprofile (optionally `nostr:`), or a NIP-05 address (`name@domain`;
    /// a bare `domain` too when `bare_domain`). Returns whether it did.
    fn open_profile_input(&self, input: &str, bare_domain: bool) -> bool {
        let input = input.trim().trim_start_matches("nostr:");
        let lower = input.to_ascii_lowercase();
        if lower.starts_with("npub1") || lower.starts_with("nprofile1") {
            match boris_nostr::parse_public_key(input) {
                Some(pk) => self.view_profile(pk),
                None => alert(mtm(), "That npub isn't valid", "Check that the whole npub was pasted."),
            }
            return true;
        }
        if looks_like_nip05(input) || (bare_domain && !input.contains(' ') && input.contains('.') && !input.contains('/')) {
            self.set_status(&format!("Looking up {input}\u{2026}"));
            let http = self.ivars().state.borrow().reader.http().clone();
            let address = input.to_string();
            spawn(async move { post(Msg::ProfileResolved(resolve_nip05(&http, &address).await)) });
            return true;
        }
        false
    }

    /// Shows someone's public reading list (in the sidebar, in place of
    /// yours) and their highlights. Your own key: back to your list.
    fn view_profile(&self, pk: boris_nostr::PublicKey) {
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        if pk == session.public_key() {
            self.exit_profile();
            return;
        }
        let hex = pk.to_hex();
        if self.ivars().state.borrow().viewing.as_ref().is_some_and(|v| v.pubkey == hex) {
            self.show_profile_highlights();
            return;
        }
        let short = short_npub(&pk);
        let gen = {
            let mut state = self.ivars().state.borrow_mut();
            state.profile_gen += 1;
            let mine = match state.viewing.take() {
                Some(v) => v.mine,
                None => std::mem::take(&mut state.items),
            };
            let name = state.explore.names.get(&hex).cloned().unwrap_or(short);
            state.viewing = Some(Viewing { pubkey: hex, name, mine, highlights: Vec::new(), highlights_synced: false, list_synced: false, saving: HashSet::new() });
            state.items = Vec::new();
            // Their whole list, not your filter's slice of it.
            state.filter = None;
            state.show_archive = false;
            state.rebuild_view();
            state.profile_gen
        };
        self.ui(|ui| {
            ui.filter_control.setSelectedSegment(filter_segment(None));
            ui.table.reloadData();
            ui.field.setHidden(true);
            ui.profile_bar.setHidden(false);
            if ui.sidebar_item.isCollapsed() {
                ui.sidebar_item.setCollapsed(false);
            }
        });
        self.set_save_column(true);
        self.update_profile_bar();
        self.show_profile_highlights();
        spawn(load_profile(session.view_of(pk), gen));
    }

    /// Back to your own reading list.
    fn exit_profile(&self) {
        let (n, was_person_feed) = {
            let mut state = self.ivars().state.borrow_mut();
            let Some(v) = state.viewing.take() else { return };
            state.profile_gen += 1;
            state.items = v.mine;
            state.rebuild_view();
            let person = std::mem::replace(&mut state.explore.person, false);
            (state.unread_count(), person && state.explore.visible)
        };
        self.ui(|ui| {
            ui.table.reloadData();
            ui.profile_bar.setHidden(true);
            ui.field.setHidden(false);
        });
        self.set_save_column(false);
        self.update_reader_bar();
        let me = self.ivars().state.borrow().my_name.clone().unwrap_or_default();
        self.ui(|ui| ui.window.setSubtitle(&ns(&me)));
        self.set_status(&format!("{n} to read"));
        if was_person_feed {
            self.show_feed();
        }
    }

    /// Saves an item (someone else's) to your reading list; you stay where you are.
    fn save_to_my_list(&self, item: ReadingItem) {
        let key = item.key();
        let session = {
            let mut state = self.ivars().state.borrow_mut();
            let Some(session) = state.session.clone() else { return };
            if let Some(v) = state.viewing.as_mut() {
                if v.in_mine(&key) || !v.saving.insert(key.clone()) {
                    return; // already there, or on its way
                }
            } else if state.items.iter().any(|i| i.key() == key) || !state.saving_mine.insert(key.clone()) {
                return;
            }
            session
        };
        if !session.can_sign() {
            {
                let mut state = self.ivars().state.borrow_mut();
                if let Some(v) = state.viewing.as_mut() {
                    v.saving.remove(&key);
                }
                state.saving_mine.remove(&key);
            }
            alert(mtm(), "Sign in to save", "This session is read-only. Sign in with your key to save to your list.");
            return;
        }
        self.update_reader_bar();
        self.ui(|ui| ui.table.reloadData());
        self.render_feed_if_visible();
        self.set_status("Saving to your reading list\u{2026}");
        spawn(async move {
            let result = session.save_item(&item).await.map_err(|e| e.to_string());
            post(Msg::SavedToMine { key, result });
        });
    }

    /// The open item isn't in your reading list (nor being saved to it).
    fn current_not_in_my_list(&self) -> bool {
        let state = self.ivars().state.borrow();
        let Some(key) = state.current.as_ref().map(|c| c.item.key()) else { return false };
        match &state.viewing {
            Some(v) => !v.in_mine(&key) && !v.saving.contains(&key),
            None => !state.items.iter().any(|i| i.key() == key) && !state.saving_mine.contains(&key),
        }
    }

    fn render_feed_if_visible(&self) {
        if self.ivars().state.borrow().explore.visible {
            self.render_feed();
        }
    }

    /// The bar over the reader while viewing someone: "‹ <name>" and Save.
    fn update_reader_bar(&self) {
        let (show, name, state_of_save, viewing, chevron) = {
            let state = self.ivars().state.borrow();
            let v = state.viewing.as_ref();
            let cur = state.current.as_ref();
            let from_feed = cur.is_some_and(|c| c.from_feed);
            let reading = cur.is_some() && !state.explore.visible;
            // Not viewing anyone: just the corner chevron back to Explore.
            let chevron = reading && from_feed && v.is_none();
            let show = reading && v.is_some();
            let key = cur.map(|c| c.item.key()).unwrap_or_default();
            let save = match v {
                Some(v) if v.in_mine(&key) => 2,
                Some(v) if v.saving.contains(&key) => 1,
                Some(_) => 0,
                // Your own list: in it already, or not.
                None if state.items.iter().any(|i| i.key() == key) => 2,
                None if state.saving_mine.contains(&key) => 1,
                None => 0,
            };
            let back = match v {
                Some(v) if !from_feed || state.explore.person => format!("{}'s highlights", v.name),
                _ => "Explore".to_string(),
            };
            (show, back, save, v.is_some(), chevron)
        };
        let changed = self
            .ui(|ui| {
                ui.feed_back.setHidden(!chevron);
                let rb = &ui.reader_bar;
                let changed = rb.bar.isHidden() == show;
                rb.bar.setHidden(!show);
                rb.back.setTitle(&ns(&name));
                rb.tint.setHidden(!viewing);
                let (title, symbol, enabled) = match state_of_save {
                    2 => ("In Your List", "bookmark.fill", false),
                    1 => ("Saving\u{2026}", "bookmark", false),
                    _ => ("Save to My List", "bookmark", true),
                };
                rb.save.setTitle(&ns(title));
                rb.save.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(title))).as_deref());
                rb.save.setEnabled(enabled);
                changed
            })
            .unwrap_or(false);
        if changed {
            self.layout_middle();
        }
    }

    /// Shows the save-button column (viewing someone) or hides it.
    fn set_save_column(&self, visible: bool) {
        self.ui(|ui| {
            if ui.save_column.isHidden() == !visible {
                return;
            }
            ui.save_column.setHidden(!visible);
            // Fit the columns to the sidebar again: the title column gives way.
            ui.table.sizeToFit();
            ui.table.reloadData();
        });
    }

    /// Their highlights, in the feed's place (`load_profile` fetches them).
    fn show_profile_highlights(&self) {
        {
            let mut state = self.ivars().state.borrow_mut();
            if state.viewing.is_none() {
                return;
            }
            state.explore.person = true;
        }
        self.show_feed();
    }

    /// "Viewing <name>" and a count, in the sidebar's profile bar and status line.
    fn update_profile_bar(&self) {
        let (name, items, highlights, list_synced, hl_synced) = {
            let state = self.ivars().state.borrow();
            let Some(v) = state.viewing.as_ref() else { return };
            (v.name.clone(), state.items.len(), v.highlights.len(), v.list_synced, v.highlights_synced)
        };
        self.ui(|ui| {
            let text = NSMutableAttributedString::new();
            append(&text, "Viewing ", &NSFont::systemFontOfSize(13.0), &NSColor::secondaryLabelColor(), None);
            append(&text, &name, &NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightBold }), &NSColor::labelColor(), None);
            ui.profile_label.setAttributedStringValue(&text);
            ui.profile_label.setToolTip(Some(&ns(&format!("Viewing {name}'s public reading list"))));
            ui.window.setSubtitle(&ns(&format!("Viewing {name}'s profile")));
        });
        let saved = match (items, list_synced) {
            (0, false) => "loading list\u{2026}".to_string(),
            (0, true) => "nothing saved publicly".to_string(),
            (n, _) => format!("{n} saved"),
        };
        let marks = match (highlights, hl_synced) {
            (0, false) => "loading highlights\u{2026}".to_string(),
            (n, _) => format!("{n} highlight{}", if n == 1 { "" } else { "s" }),
        };
        self.set_status(&format!("{name}: {saved} \u{00B7} {marks}"));
    }

    /// Shows the feed in the middle column (the reader steps aside).
    fn show_feed(&self) {
        // The article is closed: its players and highlight state go with it.
        self.clear_audio_cards();
        {
            let mut state = self.ivars().state.borrow_mut();
            state.explore.visible = true;
            state.current = None;
            state.gen += 1;
        }
        self.update_reader_bar();
        if let Some(e) = self.explore_ui() {
            e.reader_scroll.setHidden(true);
            e.feed.setHidden(false);
        }
        self.ui(|ui| {
            ui.pdf_view.setHidden(true);
            ui.pdf_tint.show(false, false);
        });
        self.ui(|ui| {
            unsafe { ui.table.deselectAll(None) };
            ui.highlight_button.setHidden(true);
            ui.window.makeFirstResponder(None);
        });
        self.update_highlight_count();
        self.show_feed_panel();
        self.center_column();
        self.render_feed();
        let person = self.ivars().state.borrow().explore.person;
        if let Some(e) = self.explore_ui() {
            // The level and trust toggles are about the general feed.
            for c in &e.levels {
                c.chip.setHidden(person);
            }
            e.trusted.setHidden(person);
            e.trusted_label.setHidden(person);
        }
        if person {
            return;
        }
        let (empty, syncing) = {
            let e = &self.ivars().state.borrow().explore;
            (e.highlights.is_empty(), e.syncing)
        };
        if !syncing && (empty || boris_nostr::now() - self.ivars().state.borrow().explore.last_sync >= FEED_RESYNC_SECS) {
            self.sync_feed();
        }
    }

    /// Back to the reader (called whenever something is opened).
    fn hide_feed(&self) {
        let was = std::mem::replace(&mut self.ivars().state.borrow_mut().explore.visible, false);
        if !was {
            return;
        }
        if let Some(e) = self.explore_ui() {
            e.feed.setHidden(true);
        }
        let pdf = self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some());
        self.show_pdf_pane(pdf);
    }

    /// Shows the PDF pane (`true`) or the text reader in the middle column.
    fn show_pdf_pane(&self, pdf: bool) {
        self.close_pdf_find();
        if let Some(e) = self.explore_ui() {
            e.reader_scroll.setHidden(pdf);
        }
        self.ui(|ui| {
            ui.pdf_view.setHidden(!pdf);
            ui.pdf_tint.show(pdf, is_dark(mtm()));
            if !pdf {
                unsafe { ui.pdf_view.setDocument(None) };
            }
            ui.highlight_button.setHidden(true);
        });
    }

    /// Stored feed at once, then relays (only what's new after the first
    /// sync), then names, then who's trusted.
    fn sync_feed(&self) {
        let (session, newest, first) = {
            let mut state = self.ivars().state.borrow_mut();
            let Some(session) = state.session.clone() else { return };
            if state.explore.syncing {
                return;
            }
            // Read before it's set: the first sync of a launch shows the
            // stored feed straight away.
            let first = !state.explore.synced_once;
            state.explore.syncing = true;
            state.explore.synced_once = true;
            state.explore.last_sync = boris_nostr::now();
            let newest = state.explore.highlights.first().map(|h| h.created_at);
            (session, newest, first)
        };
        spawn(async move {
            let t = std::time::Instant::now();
            let circle: HashSet<String> = session.circle().await.iter().map(|pk| pk.to_hex()).collect();
            // The first sync of a launch pulls the newest FEED_LIMIT (the store
            // may hold only a few); later ones only what's new, with a little
            // overlap because relays don't all have every event at once.
            let since = if first { None } else { newest.map(|s| s - 600) };
            if first {
                // Everything already on this Mac, at once: the last trust
                // answer (so "Trusted" hides nothing it shouldn't while the
                // fresh check runs), the stored highlights, and stored names.
                if let Some(trust) = session.trust_cached() {
                    post(Msg::FeedTrustCached(trust));
                }
                let stored = session.highlight_feed_local().await;
                let authors: Vec<String> = {
                    let mut seen = HashSet::new();
                    stored.iter().map(|h| h.pubkey.clone()).filter(|p| seen.insert(p.clone())).collect()
                };
                let names = session.names_stored(&authors).await;
                boris_nostr::log(|| format!("STAGE feed (stored): {} highlights, {} names in {:.0}ms", stored.len(), names.len(), t.elapsed().as_secs_f64() * 1000.0));
                post(Msg::FeedNames(names));
                post(Msg::Feed { highlights: stored, circle: circle.clone() });
            }
            let highlights = match session.sync_highlight_feed(since).await {
                Ok(h) => h,
                Err(_) => session.highlight_feed_local().await,
            };
            boris_nostr::log(|| format!("STAGE feed: {} highlights in {:.1}s", highlights.len(), t.elapsed().as_secs_f64()));
            let authors: Vec<String> = {
                let mut seen = HashSet::new();
                highlights.iter().map(|h| h.pubkey.clone()).filter(|p| seen.insert(p.clone())).collect()
            };
            post(Msg::Feed { highlights, circle });
            // Names (in batches: relays cap how many authors one request may
            // name) and trust, side by side.
            let names = async {
                for chunk in authors.chunks(100).take(FEED_RENDER / 100) {
                    post(Msg::FeedNames(session.names(chunk).await));
                }
            };
            let (_, trust) = tokio::join!(names, session.trusted_authors(&authors));
            boris_nostr::log(|| format!("STAGE feed trust: {:?}, {} trusted, {:.1}s", trust.source, trust.pubkeys.len(), t.elapsed().as_secs_f64()));
            session.save_trust(&trust);
            post(Msg::FeedTrust(trust));
        });
    }

    /// Renders the feed's cards: quote, comment, who · when · where.
    fn render_feed(&self) {
        let Some(e) = self.explore_ui() else { return };
        let started = std::time::Instant::now();
        let me = self.ivars().state.borrow().session.as_ref().map(|s| s.public_key().to_hex());
        let text = NSMutableAttributedString::new();
        let (shown, total, hidden_untrusted, summary) = {
            let state = self.ivars().state.borrow();
            let x = &state.explore;
            // Viewing someone: their highlights, unfiltered.
            let person = state.viewing.as_ref().filter(|_| x.person);
            let source: &[Highlight] = match person {
                Some(v) => &v.highlights,
                None => &x.highlights,
            };
            let checking = x.trust.source == boris_nostr::TrustSource::Unknown;
            let mut shown = 0;
            let mut hidden_untrusted = 0;
            let para = objc2_app_kit::NSMutableParagraphStyle::new();
            para.setHeadIndent(16.0);
            para.setParagraphSpacing(3.0);
            // Comment and who · when · where line up under the quote.
            let under = objc2_app_kit::NSMutableParagraphStyle::new();
            under.setFirstLineHeadIndent(16.0);
            under.setHeadIndent(16.0);
            under.setParagraphSpacing(3.0);
            for (idx, h) in source.iter().enumerate() {
                let level = level_of(&h.pubkey, me.as_deref(), &x.circle);
                if person.is_none() && !x.show.shows(level) {
                    continue;
                }
                if person.is_none() && level == render::Level::Everyone && x.show.trusted && (checking || !x.trust.pubkeys.contains(&h.pubkey)) {
                    hidden_untrusted += 1;
                    continue;
                }
                if shown >= FEED_RENDER {
                    break;
                }
                shown += 1;
                let start = text.length();
                let link = format!("boris-feed:{idx}");
                append(&text, "\u{258D} ", &render::body_font(16.0), &level.color(), None);
                let quote = h.text.split_whitespace().collect::<Vec<_>>().join(" ");
                append(&text, &format!("{quote}\n"), &render::body_font(16.0), &NSColor::labelColor(), Some(&link));
                let quote_end = text.length();
                if let Some(c) = h.comment.as_deref().filter(|c| !c.trim().is_empty()) {
                    append(&text, &format!("{}\n", c.trim()), &NSFont::systemFontOfSize(13.0), &NSColor::secondaryLabelColor(), None);
                }
                let who = match (level, person) {
                    (render::Level::Mine, _) => "You".to_string(),
                    (_, Some(v)) => v.name.clone(),
                    _ => x.names.get(&h.pubkey).cloned().unwrap_or_else(|| format!("{}\u{2026}", &h.pubkey[..8.min(h.pubkey.len())])),
                };
                let mut meta = vec![age(h.created_at)];
                let source = source_label(&h.source);
                if !source.is_empty() {
                    meta.push(source);
                }
                // The name opens their profile; the rest of the line, the highlight.
                let small = NSFont::systemFontOfSize(11.0);
                let person_link = (level != render::Level::Mine && person.is_none()).then(|| format!("boris-person:{}", h.pubkey));
                append(&text, &who, &small, &NSColor::secondaryLabelColor(), person_link.as_deref().or(Some(&link)));
                append(&text, &format!(" \u{00B7} {}", meta.join(" \u{00B7} ")), &small, &NSColor::tertiaryLabelColor(), Some(&link));
                // Save the highlight's source to your list (filled once it's there).
                if let Some(item) = item_for_source(&h.source) {
                    let key = item.key();
                    let (saved, saving) = match &state.viewing {
                        Some(v) => (v.in_mine(&key), v.saving.contains(&key)),
                        None => (state.items.iter().any(|i| i.key() == key), state.saving_mine.contains(&key)),
                    };
                    // Just the bookmark: filled once it's in your list.
                    let (symbol, label) = match (saved, saving) {
                        (true, _) => ("bookmark.fill", "In your list"),
                        (_, true) => ("bookmark", "Saving\u{2026}"),
                        _ => ("bookmark", "Save to My List"),
                    };
                    let save_link = (!saved && !saving).then(|| format!("boris-save:{idx}"));
                    append(&text, "   ", &small, &NSColor::tertiaryLabelColor(), None);
                    let at = text.length();
                    append_symbol(&text, symbol, label, 12.0, &NSColor::secondaryLabelColor(), save_link.as_deref());
                    unsafe { text.addAttribute_value_range(objc2_app_kit::NSToolTipAttributeName, &*ns(label), NSRange::new(at, text.length() - at)) };
                }
                append(&text, "\n\n", &small, &NSColor::tertiaryLabelColor(), None);
                unsafe {
                    text.addAttribute_value_range(objc2_app_kit::NSParagraphStyleAttributeName, &para, NSRange::new(start, quote_end - start));
                    text.addAttribute_value_range(objc2_app_kit::NSParagraphStyleAttributeName, &under, NSRange::new(quote_end, text.length() - quote_end));
                }
            }
            let summary = match x.trust.source {
                _ if !x.show.everyone || !x.show.trusted => String::new(),
                boris_nostr::TrustSource::Unknown => "checking trust\u{2026}".into(),
                boris_nostr::TrustSource::WotRelays(n) => format!("trusted via {n} WoT relay{}", if n == 1 { "" } else { "s" }),
                boris_nostr::TrustSource::FollowsOfFollows => "trusted via follows of follows (WoT relays down)".into(),
            };
            let summary = if let Some(v) = person { format!("{}'s highlights", v.name) } else { summary };
            (shown, source.len(), hidden_untrusted, summary)
        };
        if shown == 0 {
            let syncing = self.ivars().state.borrow().explore.syncing;
            let person = self.ivars().state.borrow().viewing.as_ref().filter(|_| self.ivars().state.borrow().explore.person).map(|v| v.highlights_synced);
            let msg = if person == Some(false) || (person.is_none() && syncing) {
                "Loading highlights\u{2026}"
            } else if person.is_some() {
                "No highlights from them yet."
            } else if hidden_untrusted > 0 {
                "No trusted highlights to show yet."
            } else {
                "No highlights to show. Try turning on more of Mine \u{00B7} Following \u{00B7} Everyone."
            };
            append(&text, msg, &NSFont::systemFontOfSize(13.0), &NSColor::secondaryLabelColor(), None);
        }
        let person_mode = self.ivars().state.borrow().explore.person && self.ivars().state.borrow().viewing.is_some();
        let mut info = if person_mode && total > shown {
            format!("{shown} of {total} highlights")
        } else {
            format!("{shown} highlight{}", if shown == 1 { "" } else { "s" })
        };
        if hidden_untrusted > 0 {
            info.push_str(&format!(" \u{00B7} {hidden_untrusted} untrusted hidden"));
        }
        if !summary.is_empty() {
            info.push_str(&format!(" \u{00B7} {summary}"));
        }
        // Keep the scroll position across refreshes.
        let origin = e.text.enclosingScrollView().map(|s| s.contentView().bounds().origin);
        if let Some(storage) = unsafe { e.text.textStorage() } {
            storage.setAttributedString(&text);
        }
        if let (Some(origin), Some(scroll)) = (origin, e.text.enclosingScrollView()) {
            scroll.contentView().scrollToPoint(origin);
            scroll.reflectScrolledClipView(&scroll.contentView());
        }
        e.info.setStringValue(&ns(&info));
        e.info.setToolTip(Some(&ns(&info)));
        boris_nostr::log(|| format!("feed drawn: {shown} shown in {:.0}ms", started.elapsed().as_secs_f64() * 1000.0));
    }

    /// The right-hand column while the feed is up: what the colours mean.
    fn show_feed_panel(&self) {
        let text = NSMutableAttributedString::new();
        let heading = NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightSemibold });
        let person = {
            let state = self.ivars().state.borrow();
            state.viewing.as_ref().filter(|_| state.explore.person).map(|v| (v.name.clone(), v.pubkey.clone(), state.items.len(), v.highlights.len()))
        };
        if let Some((name, hex, items, highlights)) = person {
            append(&text, &format!("{name}\n"), &heading, &NSColor::labelColor(), None);
            let npub = boris_nostr::parse_public_key(&hex).map(|pk| short_npub(&pk)).unwrap_or_default();
            append(&text, &format!("{npub}\n\n"), &NSFont::monospacedSystemFontOfSize_weight(11.0, unsafe { objc2_app_kit::NSFontWeightRegular }), &NSColor::tertiaryLabelColor(), None);
            append(
                &text,
                &format!("{items} saved \u{00B7} {highlights} highlights\n\nTheir public reading list is in the sidebar; click an item to read it. Click a highlight to read it in place.\n\nPrivate bookmarks stay private. Their list is read-only here.\n"),
                &NSFont::systemFontOfSize(12.0),
                &NSColor::secondaryLabelColor(),
                None,
            );
            self.ui(|ui| {
                if let Some(storage) = unsafe { ui.panel.textStorage() } {
                    storage.setAttributedString(&text);
                }
            });
            return;
        }
        append(&text, "Explore\n\n", &heading, &NSColor::secondaryLabelColor(), None);
        for (level, label) in [(render::Level::Mine, "Yours"), (render::Level::Following, "People you follow"), (render::Level::Everyone, "Everyone else")] {
            append(&text, "\u{258D} ", &NSFont::systemFontOfSize(14.0), &level.color(), None);
            append(&text, &format!("{label}\n"), &NSFont::systemFontOfSize(13.0), &NSColor::labelColor(), None);
        }
        let source = self.ivars().state.borrow().explore.trust.source;
        let how = match source {
            boris_nostr::TrustSource::FollowsOfFollows => "The WoT relays can't be reached right now, so people followed by people you follow count as trusted.",
            _ => "Trusted means the WoT relays (wot.dergigi.com, wot.rejecttheframe.xyz) carry the author's posts. If both are down, people followed by people you follow count instead.",
        };
        append(
            &text,
            &format!("\nClick a highlight to read it in place.\n\n{how}\n"),
            &NSFont::systemFontOfSize(12.0),
            &NSColor::secondaryLabelColor(),
            None,
        );
        self.ui(|ui| {
            if let Some(storage) = unsafe { ui.panel.textStorage() } {
                storage.setAttributedString(&text);
            }
        });
    }

    /// Opens a feed highlight's source, scrolled to the quote and focused.
    /// The source is looked for on the highlight's relay hint; a note with no
    /// hint is looked for on its author's relays too.
    fn open_feed_highlight(&self, idx: usize) {
        let h = {
            let state = self.ivars().state.borrow();
            match (&state.viewing, state.explore.person) {
                (Some(v), true) => v.highlights.get(idx).cloned(),
                _ => state.explore.highlights.get(idx).cloned(),
            }
        };
        let Some(h) = h else { return };
        let needs_author_hint = h.source_hint.is_none() && matches!(h.source, boris_core::events::HighlightSource::Event(_));
        let session = self.ivars().state.borrow().session.clone();
        if let (true, Some(author), Some(session)) = (needs_author_hint, h.authors.first().cloned(), session) {
            self.set_status("Finding the note\u{2026}");
            spawn(async move {
                let hint = session.hint_for_author(&author).await;
                post(Msg::OpenFeedHighlight { highlight: h, hint });
            });
            return;
        }
        let hint = h.source_hint.clone();
        self.open_highlight_source(h, hint);
    }

    fn open_highlight_source(&self, h: Highlight, hint: Option<String>) {
        let Some(mut item) = item_for_source(&h.source) else {
            self.set_status("This highlight doesn't say where it's from");
            return;
        };
        // From the general feed (a profile's feed has its own way back).
        {
            let mut state = self.ivars().state.borrow_mut();
            state.opening_from_feed = state.explore.visible && !state.explore.person;
        }
        item.relay_hint = hint;
        // Already have the event: no need to fetch it by id.
        self.ivars().state.borrow_mut().focus_link = Some((item.key(), h.event_id.clone(), true));
        self.open_linked_item(item);
        let gen = self.ivars().state.borrow().gen;
        self.handle(Msg::LinkedHighlight { gen, highlight: h });
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

impl Controller {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars::default());
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        {
            let mut state = this.ivars().state.borrow_mut();
            state.scale = 1.0;
            state.reader = Reader::new().with_cache(article_cache_dir());
        }
        CONTROLLER.with(|c| {
            let _ = c.set(this.clone());
        });
        this
    }

    /// Runs `f` with the views. The state borrow is released first: AppKit
    /// calls back into the controller synchronously (selection changes,
    /// data source queries), so no borrow may be held across AppKit calls.
    fn ui<R>(&self, f: impl FnOnce(&Ui) -> R) -> Option<R> {
        let ui = self.ivars().state.borrow().ui.clone()?;
        Some(f(&ui))
    }

    fn set_status(&self, text: &str) {
        self.ui(|ui| ui.status.setStringValue(&ns(text)));
    }

    fn build_ui(&self) {
        let mtm = mtm();
        let app = NSApplication::sharedApplication(mtm);
        app.setMainMenu(Some(&build_menu(mtm)));

        // Sidebar: save field (front and centre), reading list, status line.
        let sidebar = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, 320.0, 720.0));
        let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(12.0, 680.0, 296.0, 28.0));
        field.setPlaceholderString(Some(&ns("Paste a link to save, or an npub to view")));
        field.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        field.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
        unsafe {
            field.setTarget(Some(self));
            field.setAction(Some(sel!(saveLink:)));
        }
        sidebar.addSubview(&field);

        let (profile_bar, profile_label) = {
            let target: &AnyObject = self;
            let bar = NSView::initWithFrame(NSView::alloc(mtm), rect(10.0, 678.0, 300.0, 32.0));
            bar.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
            bar.setHidden(true);
            // A green card: you're looking at someone else's list.
            let _ = tint_backdrop(mtm, &bar, 0.18, 8.0, true);
            if let Some(eye) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("eye.fill"), Some(&ns("Viewing"))) {
                let iv = objc2_app_kit::NSImageView::imageViewWithImage(&eye, mtm);
                iv.setContentTintColor(Some(&viewing_color()));
                iv.setFrame(rect(8.0, 8.0, 20.0, 16.0));
                bar.addSubview(&iv);
            }
            let label = NSTextField::labelWithString(&ns(""), mtm);
            label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            label.setFrame(rect(32.0, 7.0, 142.0, 18.0));
            label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
            bar.addSubview(&label);
            let highlights = match NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("quote.bubble"), Some(&ns("Their highlights"))) {
                Some(image) => unsafe { objc2_app_kit::NSButton::buttonWithImage_target_action(&image, Some(target), Some(sel!(showProfileHighlights:)), mtm) },
                None => unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("Highlights"), Some(target), Some(sel!(showProfileHighlights:)), mtm) },
            };
            highlights.setToolTip(Some(&ns("Their highlights")));
            highlights.setFrame(rect(178.0, 2.0, 34.0, 28.0));
            highlights.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            bar.addSubview(&highlights);
            let back = unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("My List"), Some(target), Some(sel!(backToMyList:)), mtm) };
            back.setToolTip(Some(&ns("Back to your reading list (\u{21E7}\u{2318}M)")));
            back.setFrame(rect(214.0, 2.0, 82.0, 28.0));
            back.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            bar.addSubview(&back);
            sidebar.addSubview(&bar);
            (bar, label)
        };

        // Type filter: All · Links · Articles · Notes · Videos.
        let filter_control = {
            let symbols = [("asterisk", "All"), ("link", "Links"), ("newspaper", "Articles"), ("note.text", "Notes"), ("play.rectangle", "Videos"), ("archivebox", "Archive")];
            let images: Vec<Retained<NSImage>> = symbols
                .iter()
                .filter_map(|(sym, label)| NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(sym), Some(&ns(label))))
                .collect();
            let images = objc2_foundation::NSArray::from_retained_slice(&images);
            let target: &AnyObject = self;
            let control = unsafe {
                objc2_app_kit::NSSegmentedControl::segmentedControlWithImages_trackingMode_target_action(
                    &images,
                    objc2_app_kit::NSSegmentSwitchTracking::SelectOne,
                    Some(target),
                    Some(sel!(filterChanged:)),
                    mtm,
                )
            };
            control.setFrame(rect(12.0, 644.0, 296.0, 26.0));
            control.setSegmentDistribution(objc2_app_kit::NSSegmentDistribution::FillEqually);
            control.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
            let saved = objc2_foundation::NSUserDefaults::standardUserDefaults().stringForKey(&ns(FILTER_KEY)).map(|s| s.to_string());
            let archive = saved.as_deref() == Some("archive");
            let filter = saved.as_deref().and_then(boris_core::events::Category::from_key);
            control.setSelectedSegment(if archive { ARCHIVE_SEGMENT } else { filter_segment(filter) });
            {
                let mut state = self.ivars().state.borrow_mut();
                state.filter = filter;
                state.show_archive = archive;
            }
            sidebar.addSubview(&control);
            control
        };

        let table = NSTableView::initWithFrame(NSTableView::alloc(mtm), rect(0.0, 0.0, 320.0, 600.0));
        let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns("item"));
        column.setWidth(300.0);
        let cell = NSTextFieldCell::new(mtm);
        cell.setWraps(true);
        cell.setTruncatesLastVisibleLine(true);
        cell.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
        unsafe { column.setDataCell(&cell) };
        table.addTableColumn(&column);
        // Save buttons: a bookmark that fills in once the item is in your list.
        let save_column = {
            let col = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns(SAVE_COLUMN));
            col.setWidth(30.0);
            col.setMinWidth(30.0);
            col.setMaxWidth(30.0);
            let cell = objc2_app_kit::NSButtonCell::new(mtm);
            cell.setButtonType(objc2_app_kit::NSButtonType::Toggle);
            cell.setBordered(false);
            cell.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageOnly);
            cell.setTitle(Some(&ns("")));
            let symbol = |name: &str, label: &str| NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), Some(&ns(label)));
            if let Some(i) = symbol("bookmark", "Save to My List") {
                cell.setImage(Some(&i));
            }
            if let Some(i) = symbol("bookmark.fill", "In your list") {
                cell.setAlternateImage(Some(&i));
            }
            unsafe { col.setDataCell(&cell) };
            col.setHidden(true);
            col.setHeaderToolTip(Some(&ns("Save to My List")));
            table.addTableColumn(&col);
            col
        };
        table.setHeaderView(None);
        table.setRowHeight(44.0);
        table.setStyle(NSTableViewStyle::SourceList);
        // No focus border around the list when a row is selected.
        table.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
        table.setColumnAutoresizingStyle(objc2_app_kit::NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle);
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(self)));
            table.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        // Right-click a row: Open in Browser, Copy Link, Archive, Delete.
        {
            let menu = NSMenu::new(mtm);
            let entries: [(&str, Sel, NSInteger); 5] = [
                ("Save to My List", sel!(rowSave:), 5),
                ("Open in Browser", sel!(rowOpen:), 1),
                ("Copy Link", sel!(rowCopy:), 2),
                ("Archive", sel!(rowArchive:), 3),
                ("Delete", sel!(rowDelete:), 4),
            ];
            for (title, action, tag) in entries {
                if tag == 3 {
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                }
                let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(title), Some(action), &ns("")) };
                unsafe { item.setTarget(Some(self)) };
                item.setTag(tag);
                menu.addItem(&item);
            }
            menu.setDelegate(Some(ProtocolObject::from_ref(self)));
            unsafe { table.setMenu(Some(&menu)) };
        }
        let table_scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0.0, 30.0, 320.0, 606.0));
        table_scroll.setDocumentView(Some(&table));
        table_scroll.setHasVerticalScroller(true);
        table_scroll.setDrawsBackground(false);
        table_scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        sidebar.addSubview(&table_scroll);

        let status = NSTextField::labelWithString(&ns("Starting…"), mtm);
        status.setFrame(rect(12.0, 6.0, 296.0, 18.0));
        status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        status.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin);
        sidebar.addSubview(&status);

        // Reader.
        let reader_scroll = NSTextView::scrollableTextView(mtm);
        let reader = reader_scroll.documentView().and_then(|v| v.downcast::<NSTextView>().ok()).expect("text view");
        reader.setEditable(false);
        reader.setSelectable(true);
        reader.setRichText(true);
        reader.setUsesFindBar(true);
        reader.setIncrementalSearchingEnabled(true);
        reader.setTextContainerInset(NSSize::new(48.0, READER_VERTICAL_INSET));
        // Links keep their own (quiet) styling from the renderer; only a pointer cursor here.
        unsafe {
            let keys: [&objc2_foundation::NSAttributedStringKey; 1] = [objc2_app_kit::NSCursorAttributeName];
            let values: [&AnyObject; 1] = [&objc2_app_kit::NSCursor::pointingHandCursor()];
            reader.setLinkTextAttributes(Some(&objc2_foundation::NSDictionary::from_slices(&keys, &values)));
        }
        reader.setPostsFrameChangedNotifications(true);
        unsafe {
            reader.setDelegate(Some(ProtocolObject::from_ref(self)));
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                self,
                sel!(readerResized:),
                Some(objc2_app_kit::NSViewFrameDidChangeNotification),
                Some(&reader),
            );
        }

        // PDF pages, shown in the reader's place for PDF links.
        let pdf_view = unsafe {
            let v = objc2_pdf_kit::PDFView::initWithFrame(objc2_pdf_kit::PDFView::alloc(mtm), rect(0.0, 0.0, 640.0, 720.0));
            v.setAutoScales(true);
            v.setDisplayMode(objc2_pdf_kit::PDFDisplayMode::SinglePageContinuous);
            // Always light: the pane's tint inverts it in dark mode, so its
            // dark-on-light scroller comes out light-on-dark.
            objc2_app_kit::NSAppearanceCustomization::setAppearance(&*v, objc2_app_kit::NSAppearance::appearanceNamed(objc2_app_kit::NSAppearanceNameAqua).as_deref());
            v.setDisplaysPageBreaks(true);
            v.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            v.setHidden(true);
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                self,
                sel!(pdfSelectionChanged:),
                Some(objc2_pdf_kit::PDFViewSelectionChangedNotification),
                Some(&v),
            );
            v
        };

        let pdf_find = {
            let target: &AnyObject = self;
            let w = 640.0;
            let bar = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 720.0 - FIND_BAR_HEIGHT, w, FIND_BAR_HEIGHT));
            bar.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
            bar.setHidden(true);
            let field = objc2_app_kit::NSSearchField::initWithFrame(objc2_app_kit::NSSearchField::alloc(mtm), rect(10.0, 6.0, 260.0, 22.0));
            field.setPlaceholderString(Some(&ns("Find in PDF")));
            unsafe {
                field.setTarget(Some(target));
                field.setAction(Some(sel!(pdfFind:)));
                field.setDelegate(Some(ProtocolObject::from_ref(self)));
            }
            bar.addSubview(&field);
            let count = NSTextField::labelWithString(&ns(""), mtm);
            count.setFrame(rect(278.0, 9.0, 110.0, 16.0));
            count.setFont(Some(&NSFont::systemFontOfSize(11.0)));
            count.setTextColor(Some(&NSColor::secondaryLabelColor()));
            bar.addSubview(&count);
            let images: Vec<Retained<NSImage>> = [("chevron.left", "Previous match"), ("chevron.right", "Next match")]
                .iter()
                .filter_map(|(sym, l)| NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(sym), Some(&ns(l))))
                .collect();
            let nav = unsafe {
                objc2_app_kit::NSSegmentedControl::segmentedControlWithImages_trackingMode_target_action(
                    &objc2_foundation::NSArray::from_retained_slice(&images),
                    objc2_app_kit::NSSegmentSwitchTracking::Momentary,
                    Some(target),
                    Some(sel!(pdfFindNav:)),
                    mtm,
                )
            };
            nav.setFrame(rect(w - 140.0, 5.0, 64.0, 24.0));
            nav.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            bar.addSubview(&nav);
            let done = unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("Done"), Some(target), Some(sel!(pdfFindDone:)), mtm) };
            done.setFrame(rect(w - 68.0, 4.0, 60.0, 26.0));
            done.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            bar.addSubview(&done);
            PdfFindBar { bar, field, count, nav }
        };

        let reader_bar = {
            let target: &AnyObject = self;
            let w = 640.0;
            let bar = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 720.0 - READER_BAR_HEIGHT, w, READER_BAR_HEIGHT));
            bar.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
            bar.setHidden(true);
            let back = unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("Back"), Some(target), Some(sel!(profileBack:)), mtm) };
            if let Some(i) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("chevron.left"), Some(&ns("Back"))) {
                back.setImage(Some(&i));
                back.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);
            }
            back.setFrame(rect(12.0, 5.0, 220.0, 28.0));
            back.setToolTip(Some(&ns("Back (\u{21E7}\u{2318}B)")));
            bar.addSubview(&back);
            let save = unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("Save to My List"), Some(target), Some(sel!(saveToMyList:)), mtm) };
            if let Some(i) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("bookmark"), Some(&ns("Save"))) {
                save.setImage(Some(&i));
                save.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);
            }
            save.setBezelColor(Some(&render::mine_color()));
            save.setKeyEquivalent(&ns(""));
            save.setFrame(rect(w - 192.0, 5.0, 180.0, 28.0));
            save.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            bar.addSubview(&save);
            // Teal while viewing someone; plain for the Explore feed's back bar.
            let tint = tint_backdrop(mtm, &bar, 0.12, 0.0, false);
            let line = objc2_app_kit::NSBox::initWithFrame(objc2_app_kit::NSBox::alloc(mtm), rect(0.0, 0.0, w, 1.0));
            line.setBoxType(objc2_app_kit::NSBoxType::Separator);
            line.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
            bar.addSubview(&line);
            ReaderBar { bar, back, save, tint }
        };

        let feed_back = {
            let target: &AnyObject = self;
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("chevron.left"), Some(&ns("Back to Explore")));
            let b = match image {
                Some(i) => unsafe { objc2_app_kit::NSButton::buttonWithImage_target_action(&i, Some(target), Some(sel!(profileBack:)), mtm) },
                None => unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("\u{2039}"), Some(target), Some(sel!(profileBack:)), mtm) },
            };
            // Just the arrow: no bezel, a system colour that suits light and dark.
            b.setBordered(false);
            b.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
            if let Some(i) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("chevron.left"), Some(&ns("Back to Explore"))) {
                let config = objc2_app_kit::NSImageSymbolConfiguration::configurationWithPointSize_weight(17.0, unsafe { objc2_app_kit::NSFontWeightSemibold });
                b.setImage(i.imageWithSymbolConfiguration(&config).as_deref());
            }
            b.setToolTip(Some(&ns("Back to Explore (\u{21E7}\u{2318}B)")));
            b.setFrame(rect(14.0, 720.0 - 14.0 - 30.0, 30.0, 30.0));
            b.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
            b.setHidden(true);
            b
        };

        // Floating "Highlight" button, shown above a selection in the reader.
        let highlight_button = {
            // Drawn as our own pill (a filled box) rather than a tinted system
            // button: system bezel colours turn grey whenever the window isn't
            // frontmost. Solid cyan (your colour), white text, soft shadow — legible over text.
            let target: &AnyObject = self;
            let button = match NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("highlighter"), Some(&ns("Highlight"))) {
                Some(image) => unsafe {
                    objc2_app_kit::NSButton::buttonWithTitle_image_target_action(&ns("Highlight"), &image, Some(target), Some(sel!(highlightSelection:)), mtm)
                },
                None => unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("Highlight"), Some(target), Some(sel!(highlightSelection:)), mtm) },
            };
            button.setBordered(false);
            // Your colour fills the pill; heavy dark-blue text (and icon) sits
            // on it, and the same dark blue rims the pill.
            let base = render::mine_color();
            let deep = base.blendedColorWithFraction_ofColor(0.75, &NSColor::blackColor()).unwrap_or_else(|| base.clone());
            button.setContentTintColor(Some(&deep));
            let title = NSMutableAttributedString::new();
            append(&title, "Highlight", &NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightHeavy }), &deep, None);
            button.setAttributedTitle(&title);
            button.setToolTip(Some(&ns("Publish this highlight (\u{21E7}\u{2318}H)")));
            button.sizeToFit();
            let size = button.frame().size;
            let (w, h) = (size.width + 22.0, 28.0);
            let pill = objc2_app_kit::NSBox::new(mtm);
            pill.setBoxType(objc2_app_kit::NSBoxType::Custom);
            pill.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
            pill.setBorderWidth(2.0);
            pill.setBorderColor(&deep);
            pill.setCornerRadius(h / 2.0);
            pill.setFillColor(&base);
            pill.setContentViewMargins(NSSize::new(0.0, 0.0));
            pill.setFrame(rect(0.0, 0.0, w, h));
            let shadow = objc2_app_kit::NSShadow::new();
            shadow.setShadowColor(Some(&NSColor::blackColor().colorWithAlphaComponent(0.5)));
            shadow.setShadowOffset(NSSize::new(0.0, -3.0));
            shadow.setShadowBlurRadius(8.0);
            pill.setShadow(Some(&shadow));
            if let Some(content) = pill.contentView() {
                button.setFrame(rect(0.0, 0.0, w, h));
                content.addSubview(&button);
            }
            pill.setHidden(true);
            reader.addSubview(&pill);
            pill
        };

        // Highlights panel.
        let panel_scroll = NSTextView::scrollableTextView(mtm);
        let panel = panel_scroll.documentView().and_then(|v| v.downcast::<NSTextView>().ok()).expect("text view");
        panel.setEditable(false);
        panel.setSelectable(true);
        panel.setTextContainerInset(NSSize::new(14.0, 18.0));
        // Quotes are clickable (focus + scroll to the passage) but shouldn't look
        // like web links: only a pointer cursor, keeping each quote's own colour
        // (the focused one is brighter).
        unsafe {
            let keys: [&objc2_foundation::NSAttributedStringKey; 1] = [objc2_app_kit::NSCursorAttributeName];
            let values: [&AnyObject; 1] = [&objc2_app_kit::NSCursor::pointingHandCursor()];
            panel.setLinkTextAttributes(Some(&objc2_foundation::NSDictionary::from_slices(&keys, &values)));
        }
        panel.setDrawsBackground(true);
        panel.setBackgroundColor(&NSColor::windowBackgroundColor());
        panel_scroll.setBackgroundColor(&NSColor::windowBackgroundColor());
        panel.setDelegate(Some(ProtocolObject::from_ref(self)));

        // Split view controller: sidebar | reader | highlights inspector.
        let split = NSSplitViewController::new(mtm);
        let sidebar_item = NSSplitViewItem::sidebarWithViewController(&view_controller(mtm, &sidebar));
        sidebar_item.setMinimumThickness(240.0);
        sidebar_item.setMaximumThickness(460.0);
        let middle = self.build_explore(mtm, &reader_scroll);
        pdf_view.setFrame(middle.bounds());
        middle.addSubview(&pdf_view);
        let pdf_tint = crate::pagetint::PaneTint::new(mtm, &middle, &pdf_view);
        pdf_tint.set_frame(middle.bounds());
        let b = middle.bounds();
        pdf_find.bar.setFrame(rect(0.0, b.size.height - FIND_BAR_HEIGHT, b.size.width, FIND_BAR_HEIGHT));
        middle.addSubview(&pdf_find.bar);
        reader_bar.bar.setFrame(rect(0.0, b.size.height - READER_BAR_HEIGHT, b.size.width, READER_BAR_HEIGHT));
        middle.addSubview(&reader_bar.bar);
        feed_back.setFrame(rect(14.0, b.size.height - 14.0 - 30.0, 30.0, 30.0));
        middle.addSubview(&feed_back);
        let reader_item = NSSplitViewItem::splitViewItemWithViewController(&view_controller(mtm, &middle));
        reader_item.setMinimumThickness(420.0);
        let panel_item = NSSplitViewItem::inspectorWithViewController(&view_controller(mtm, &panel_scroll));
        panel_item.setMinimumThickness(220.0);
        panel_item.setMaximumThickness(420.0);
        split.addSplitViewItem(&sidebar_item);
        split.addSplitViewItem(&reader_item);
        split.addSplitViewItem(&panel_item);
        split.splitView().setAutosaveName(Some(&ns("BorisSplit")));

        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, 1360.0, 860.0),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        // Apply the saved appearance before anything is shown.
        if let Some(dark) = saved_theme() {
            apply_appearance(mtm, dark);
        }
        let theme_item = objc2_app_kit::NSToolbarItem::initWithItemIdentifier(objc2_app_kit::NSToolbarItem::alloc(mtm), &ns(THEME_ITEM));
        theme_item.setLabel(&ns("Appearance"));
        theme_item.setToolTip(Some(&ns("Switch light / dark (\u{2318}L)")));
        unsafe {
            theme_item.setTarget(Some(self));
            theme_item.setAction(Some(sel!(toggleTheme:)));
        }
        theme_item.setImage(theme_icon(is_dark(mtm)).as_deref());

        // Highlight navigation: "2 of 5" ‹ › and show/hide, like macOS Find.
        let target: &AnyObject = self;
        let hl_nav = {
            let images: Vec<Retained<NSImage>> = [("chevron.left", "Previous highlight"), ("chevron.right", "Next highlight")]
                .iter()
                .filter_map(|(s, l)| NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(s), Some(&ns(l))))
                .collect();
            let control = unsafe {
                objc2_app_kit::NSSegmentedControl::segmentedControlWithImages_trackingMode_target_action(
                    &objc2_foundation::NSArray::from_retained_slice(&images),
                    objc2_app_kit::NSSegmentSwitchTracking::Momentary,
                    Some(target),
                    Some(sel!(highlightNav:)),
                    mtm,
                )
            };
            control.setToolTip_forSegment(Some(&ns("Previous highlight (\u{2318}[)")), 0);
            control.setToolTip_forSegment(Some(&ns("Next highlight (\u{2318}])")), 1);
            control
        };
        let hl_nav_item = objc2_app_kit::NSToolbarItem::initWithItemIdentifier(objc2_app_kit::NSToolbarItem::alloc(mtm), &ns(HL_NAV_ITEM));
        hl_nav_item.setLabel(&ns("Highlights"));
        hl_nav_item.setView(Some(&hl_nav));
        let hl_count = NSTextField::labelWithString(&ns(""), mtm);
        hl_count.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(12.0, unsafe { objc2_app_kit::NSFontWeightRegular })));
        hl_count.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hl_count.setAlignment(objc2_app_kit::NSTextAlignment::Right);
        hl_count.setFrame(rect(0.0, 0.0, 96.0, 18.0));
        let hl_count_item = objc2_app_kit::NSToolbarItem::initWithItemIdentifier(objc2_app_kit::NSToolbarItem::alloc(mtm), &ns(HL_COUNT_ITEM));
        hl_count_item.setLabel(&ns("Highlight count"));
        hl_count_item.setView(Some(&hl_count));
        let show = HighlightShow::saved();
        self.ivars().state.borrow_mut().highlight_show = show;
        let hl_menu_item = objc2_app_kit::NSMenuToolbarItem::initWithItemIdentifier(objc2_app_kit::NSMenuToolbarItem::alloc(mtm), &ns(HL_TOGGLE_ITEM));
        hl_menu_item.setLabel(&ns("Highlights"));
        hl_menu_item.setMenu(&highlight_show_menu(mtm, self));
        hl_menu_item.setShowsIndicator(false);
        let hl_toggle_item: Retained<objc2_app_kit::NSToolbarItem> = Retained::into_super(hl_menu_item);
        hl_toggle_item.setImage(show.icon().as_deref());
        hl_toggle_item.setToolTip(Some(&ns(&show.tooltip())));
        window.setTitle(&ns("Boris"));
        window.setContentViewController(Some(&split));
        let toolbar = objc2_app_kit::NSToolbar::initWithIdentifier(objc2_app_kit::NSToolbar::alloc(mtm), &ns("BorisToolbar"));
        toolbar.setDelegate(Some(ProtocolObject::from_ref(self)));
        toolbar.setDisplayMode(objc2_app_kit::NSToolbarDisplayMode::IconOnly);
        toolbar.setAllowsUserCustomization(false);
        window.setMinSize(NSSize::new(900.0, 560.0));
        window.center();
        window.setFrameAutosaveName(&ns("BorisMain"));
        window.makeKeyAndOrderFront(None);
        app.activate();

        self.ivars().state.borrow_mut().ui = Some(Ui { window: window.clone(), table, field, profile_bar, profile_label, save_column, reader_bar, feed_back, status, reader, pdf_view, pdf_tint, pdf_find, panel, theme_item, highlight_button, sidebar_item: sidebar_item.clone(), filter_control, hl_nav_item, hl_nav, hl_count_item, hl_count, hl_toggle_item });
        // The toolbar asks its delegate for items now, so attach it once
        // the views (including the theme item) are in place.
        window.setToolbar(Some(&toolbar));
        window.setToolbarStyle(objc2_app_kit::NSWindowToolbarStyle::Unified);
        self.mark_highlight_menus();
        // No title text in the toolbar: the sidebar toggle sits at the far
        // left, above the sidebar (the window is still titled "Boris").
        window.setTitleVisibility(objc2_app_kit::NSWindowTitleVisibility::Hidden);
        self.apply_paper();
        unsafe {
            NSWorkspace::sharedWorkspace().notificationCenter().addObserver_selector_name_object(
                self,
                sel!(didWake:),
                Some(objc2_app_kit::NSWorkspaceDidWakeNotification),
                None,
            );
        }
        unsafe {
            let _ = objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                0.25,
                self,
                sel!(audioTick:),
                None,
                true,
            );
        }
        unsafe {
            objc2_foundation::NSDistributedNotificationCenter::defaultCenter().addObserver_selector_name_object(
                self,
                sel!(systemThemeChanged:),
                Some(&ns("AppleInterfaceThemeChangedNotification")),
                None,
            );
        }
        self.show_message("Your reading list", "Pick something from the list, or paste a link at the top left to save it.");
        self.show_panel(&[], &[]);
    }

    // -----------------------------------------------------------------------
    // Sign-in
    // -----------------------------------------------------------------------

    fn sign_in(&self) {
        // Development: browse any account read-only without a key.
        self.schedule_dev_snapshots();
        self.schedule_dev_cycle();
        self.schedule_dev_theme_toggle();
        self.schedule_dev_text_select();
        self.schedule_dev_focus();
        self.schedule_dev_play();
        self.schedule_dev_jump();
        self.schedule_dev_find();
        // Development: BORIS_DEV_ACTION=secs,selector[;secs,selector…]: sends menu actions.
        for step in std::env::var("BORIS_DEV_ACTION").unwrap_or_default().split(';') {
            let Some((secs, action)) = step.split_once(',') else { continue };
            let (Ok(secs), action) = (secs.trim().parse::<f64>(), action.trim().to_string()) else { continue };
            spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                post(Msg::DevAction(action));
            });
        }
        // Development: BORIS_DEV_PDF_SCROLL=secs scrolls an open PDF steadily for a few seconds.
        if let Some(secs) = std::env::var("BORIS_DEV_PDF_SCROLL").ok().and_then(|v| v.parse::<f64>().ok()) {
            spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                for _ in 0..120 {
                    post(Msg::DevPdfScroll);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            });
        }
        // Development: BORIS_DEV_FIELD=secs,text types into the save field and presses Return.
        if let Some((secs, text)) = std::env::var("BORIS_DEV_FIELD").ok().and_then(|v| v.split_once(',').map(|(a, b)| (a.to_string(), b.to_string()))) {
            if let Ok(secs) = secs.parse::<f64>() {
                spawn(async move {
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                    post(Msg::DevField(text));
                });
            }
        }
        // Development: BORIS_DEV_VIEW_PROFILE=secs,npub opens a profile.
        if let Some((secs, who)) = std::env::var("BORIS_DEV_VIEW_PROFILE").ok().and_then(|v| v.split_once(',').map(|(a, b)| (a.to_string(), b.to_string()))) {
            if let (Ok(secs), Some(pk)) = (secs.parse::<f64>(), boris_nostr::parse_public_key(&who)) {
                spawn(async move {
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                    post(Msg::ProfileResolved(Ok(pk)));
                });
            }
        }
        if let Some(pk) = std::env::var("BORIS_READONLY_NPUB").ok().and_then(|n| boris_nostr::parse_public_key(&n)) {
            self.set_status("Connecting (read-only)…");
            // BORIS_DEV_SIGNIN_DELAY simulates the time a new user spends signing in.
            let delay = std::env::var("BORIS_DEV_SIGNIN_DELAY").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            spawn(async move {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                boris_nostr::log(|| "STAGE signed in".into());
                load(Session::connect_readonly(pk, &data_dir()).await).await
            });
            return;
        }
        match keychain::load_any() {
            Ok(Some(keychain::Stored::Local(keys))) => self.start(keys),
            Ok(Some(keychain::Stored::Remote(cred))) => match boris_nostr::remote::restore(&cred) {
                Ok((signer, pubkey)) => self.start_with_signer(pubkey, signer),
                Err(e) => {
                    alert(mtm(), "Couldn't reconnect to your remote signer", &e);
                    self.prompt_and_start();
                }
            },
            Ok(None) => self.prompt_and_start(),
            Err(e) => {
                alert(mtm(), "Couldn't read your key from the Keychain", &e.to_string());
                NSApplication::sharedApplication(mtm()).terminate(None);
            }
        }
    }

    /// Asks how to sign in, saves the choice to the Keychain, and starts.
    fn prompt_and_start(&self) {
        match crate::signin::prompt_sign_in(mtm()) {
            Some(crate::signin::Login::Local(keys)) => {
                if let Err(e) = keychain::save(&keys) {
                    alert(mtm(), "Couldn't save your key to the Keychain", &e.to_string());
                }
                self.start(keys);
            }
            Some(crate::signin::Login::Remote(login)) => {
                if let Err(e) = keychain::save_remote(&login.credential) {
                    alert(mtm(), "Couldn't save your signer connection to the Keychain", &e.to_string());
                }
                self.start_with_signer(login.pubkey, login.signer);
            }
            None => NSApplication::sharedApplication(mtm()).terminate(None),
        }
    }

    /// Development: `BORIS_DEV_SNAPSHOT=/tmp/x` writes window PNGs at the
    /// seconds listed in `BORIS_DEV_SNAPSHOT_AT` (default "6,14,24").
    fn schedule_dev_snapshots(&self) {
        let Ok(base) = std::env::var("BORIS_DEV_SNAPSHOT") else { return };
        let at: Vec<f64> = std::env::var("BORIS_DEV_SNAPSHOT_AT")
            .unwrap_or_else(|_| "6,14,24".into())
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        spawn(async move {
            let start = std::time::Instant::now();
            for (i, secs) in at.into_iter().enumerate() {
                let wait = Duration::from_secs_f64(secs).saturating_sub(start.elapsed());
                tokio::time::sleep(wait).await;
                post(Msg::Snapshot(format!("{base}-{i}.png")));
            }
        });
    }

    /// Development: `BORIS_DEV_CYCLE=N` clicks through rows 0..N, one every
    /// 400ms, starting `BORIS_DEV_CYCLE_AFTER` seconds after launch (default 3).
    fn schedule_dev_cycle(&self) {
        let Some(n) = std::env::var("BORIS_DEV_CYCLE").ok().and_then(|v| v.parse::<usize>().ok()) else { return };
        let after = std::env::var("BORIS_DEV_CYCLE_AFTER").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(3);
        spawn(async move {
            tokio::time::sleep(Duration::from_secs(after)).await;
            for row in 0..n {
                post(Msg::DevSelect(row));
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        });
    }

    /// Development: `BORIS_DEV_TEXT_SELECT=secs,location,length` selects reader text.
    fn schedule_dev_text_select(&self) {
        let Ok(spec) = std::env::var("BORIS_DEV_TEXT_SELECT") else { return };
        let v: Vec<f64> = spec.split(',').filter_map(|t| t.trim().parse().ok()).collect();
        if v.len() != 3 {
            return;
        }
        spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(v[0])).await;
            post(Msg::DevSelectText(v[1] as usize, v[2] as usize));
        });
    }

    /// Development: `BORIS_DEV_FIND=secs,text` uses Edit → Find… to search.
    fn schedule_dev_find(&self) {
        let Ok(spec) = std::env::var("BORIS_DEV_FIND") else { return };
        let Some((secs, text)) = spec.split_once(',') else { return };
        let (Ok(secs), text) = (secs.parse::<f64>(), text.to_string()) else { return };
        spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            post(Msg::DevFind(text));
        });
    }

    /// Development: `BORIS_DEV_JUMP=secs,anchor-id` follows an in-document link.
    fn schedule_dev_jump(&self) {
        let Ok(spec) = std::env::var("BORIS_DEV_JUMP") else { return };
        let Some((secs, id)) = spec.split_once(',') else { return };
        let (Ok(secs), id) = (secs.parse::<f64>(), id.to_string()) else { return };
        spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            post(Msg::DevJump(id));
        });
    }

    /// Development: `BORIS_DEV_PLAY_AUDIO=secs` presses play on the first player.
    fn schedule_dev_play(&self) {
        let Some(at) = std::env::var("BORIS_DEV_PLAY_AUDIO").ok().and_then(|v| v.parse::<f64>().ok()) else { return };
        spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(at)).await;
            post(Msg::DevPlayAudio(0));
        });
    }

    /// Development: `BORIS_DEV_FOCUS_HIGHLIGHT=secs,index` clicks a highlight in the column.
    fn schedule_dev_focus(&self) {
        let Ok(spec) = std::env::var("BORIS_DEV_FOCUS_HIGHLIGHT") else { return };
        let v: Vec<f64> = spec.split(',').filter_map(|t| t.trim().parse().ok()).collect();
        if v.len() != 2 {
            return;
        }
        spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(v[0])).await;
            post(Msg::DevFocusHighlight(v[1] as usize));
        });
    }

    /// Development: `BORIS_DEV_THEME_TOGGLE_AT=secs` flips the theme once.
    fn schedule_dev_theme_toggle(&self) {
        let Ok(spec) = std::env::var("BORIS_DEV_THEME_TOGGLE_AT") else { return };
        let times: Vec<f64> = spec.split(',').filter_map(|t| t.trim().parse().ok()).collect();
        spawn(async move {
            let start = std::time::Instant::now();
            for at in times {
                tokio::time::sleep(Duration::from_secs_f64(at).saturating_sub(start.elapsed())).await;
                post(Msg::DevToggleTheme);
            }
        });
    }

    fn start(&self, keys: Keys) {
        self.set_status("Connecting to relays…");
        spawn(async move { load(Session::connect(keys, &data_dir()).await).await });
    }

    fn start_with_signer(&self, pubkey: boris_nostr::PublicKey, signer: boris_nostr::Signer) {
        self.set_status("Connecting to relays…");
        spawn(async move { load(Session::connect_with_signer(pubkey, signer, &data_dir()).await).await });
    }

    fn sign_out(&self) {
        let ok = confirm(mtm(), "Sign out of Boris?", "Your key (or remote signer connection) will be removed from the Keychain. Boris will quit.", "Sign Out");
        if ok {
            if let Err(e) = keychain::forget() {
                alert(mtm(), "Couldn't remove your key", &e.to_string());
                return;
            }
            NSApplication::sharedApplication(mtm()).terminate(None);
        }
    }

    // -----------------------------------------------------------------------
    // Messages from background tasks
    // -----------------------------------------------------------------------

    fn handle(&self, msg: Msg) {
        match msg {
            Msg::Connected(session, library, feed) => {
                let npub = session.npub();
                {
                    let mut state = self.ivars().state.borrow_mut();
                    state.session = Some(session);
                    state.library = Some(library);
                    state.feed = Some(feed);
                }
                let pending = self.ivars().state.borrow_mut().pending_link.take();
                match pending {
                    Some(item) => self.open_linked_item(item),
                    // Boris opens to the highlight feed.
                    None => self.show_feed(),
                }
                self.set_status(&format!("{}…{} · loading list", &npub[..12.min(npub.len())], &npub[npub.len().saturating_sub(4)..]));
            }
            Msg::Profile(name) => {
                let n = self.ivars().state.borrow().unread_count();
                if n > 0 && self.ivars().state.borrow().viewing.is_none() {
                    self.set_status(&format!("{name} · {n} to read"));
                }
                let viewing = {
                    let mut state = self.ivars().state.borrow_mut();
                    state.my_name = Some(name.clone());
                    state.viewing.is_some()
                };
                if !viewing {
                    self.ui(|ui| ui.window.setSubtitle(&ns(&name)));
                }
            }
            // Your list keeps updating while you view someone: it's set aside.
            Msg::List(Ok(items)) if self.ivars().state.borrow().viewing.is_some() => {
                if !items.is_empty() {
                    if let Some(v) = self.ivars().state.borrow_mut().viewing.as_mut() {
                        v.mine = items;
                    }
                }
            }
            Msg::List(Ok(items)) if items.is_empty() && !self.ivars().state.borrow().items.is_empty() => {
                self.set_status("Relays returned nothing — showing your saved list");
            }
            Msg::List(Ok(items)) => {
                let n = items.iter().filter(|i| !i.archived).count();
                let selected = {
                    let mut state = self.ivars().state.borrow_mut();
                    state.items = items;
                    state.rebuild_view();
                    let key = state.current.as_ref().map(|c| c.item.key());
                    key.and_then(|k| state.row_of(&k))
                };
                self.ui(|ui| {
                    ui.table.reloadData();
                    match selected {
                        Some(row) => ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false),
                        None => unsafe { ui.table.deselectAll(None) },
                    }
                });
                self.set_status(&format!("{n} to read"));
                self.update_filter_tooltips();
                self.ensure_something_shown();
                if let Some(row) = std::env::var("BORIS_DEV_SELECT").ok().and_then(|r| r.parse::<usize>().ok()) {
                    self.ui(|ui| ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false));
                }
            }
            Msg::List(Err(e)) => self.set_status(&format!("Couldn't load your list: {e}")),
            Msg::Document { gen, result } => self.on_document(gen, result),
            Msg::HighlightPublished { gen, pending, result } => self.on_highlight_published(gen, pending, result),
            Msg::Feed { highlights, circle } => {
                {
                    let mut state = self.ivars().state.borrow_mut();
                    state.explore.highlights = highlights;
                    state.explore.circle = circle;
                }
                self.render_feed();
            }
            Msg::OpenFeedHighlight { highlight, hint } => {
                // Still on the feed (the user didn't open something else meanwhile).
                if self.ivars().state.borrow().explore.visible {
                    self.open_highlight_source(highlight, hint);
                }
            }
            Msg::FeedNames(names) => {
                self.ivars().state.borrow_mut().explore.names.extend(names);
                self.render_feed();
            }
            // The saved trust answer, until the fresh one arrives.
            Msg::FeedTrustCached(trust) => {
                {
                    let mut state = self.ivars().state.borrow_mut();
                    if state.explore.trust.source == boris_nostr::TrustSource::Unknown {
                        state.explore.trust = trust;
                    }
                }
                self.render_feed_if_visible();
            }
            Msg::FeedTrust(trust) => {
                {
                    let mut state = self.ivars().state.borrow_mut();
                    state.explore.trust = trust;
                    state.explore.syncing = false;
                }
                self.render_feed();
                if self.ivars().state.borrow().explore.visible {
                    self.show_feed_panel();
                }
            }
            Msg::LinkedHighlight { gen, highlight } => {
                {
                    let mut state = self.ivars().state.borrow_mut();
                    if state.gen != gen {
                        return;
                    }
                    if let Some(cur) = state.current.as_mut() {
                        cur.pinned.push(highlight.clone());
                        let hs = cur.highlights.get_or_insert_with(Vec::new);
                        if !hs.iter().any(|h| h.event_id == highlight.event_id) {
                            hs.push(highlight);
                        }
                    }
                }
                self.apply_highlights();
                self.try_link_focus();
            }
            Msg::Highlights { gen, list } => {
                {
                    let mut state = self.ivars().state.borrow_mut();
                    if state.gen != gen {
                        return;
                    }
                    if let Some(cur) = state.current.as_mut() {
                        // Keep highlights still being published (not in the list yet).
                        let mut list = list;
                        if let Some(old) = &cur.highlights {
                            list.extend(old.iter().filter(|h| h.event_id.starts_with("pending-")).cloned());
                        }
                        for p in &cur.pinned {
                            if !list.iter().any(|h| h.event_id == p.event_id) {
                                list.push(p.clone());
                            }
                        }
                        // Development: BORIS_DEV_FAKE_HIGHLIGHTS="quote|quote" adds
                        // local-only highlights (yours), to see how they're drawn.
                        if let Ok(quotes) = std::env::var("BORIS_DEV_FAKE_HIGHLIGHTS") {
                            let me = state.session.as_ref().map(|s| s.public_key().to_hex()).unwrap_or_default();
                            for (i, q) in quotes.split('|').enumerate() {
                                list.push(Highlight {
                                    event_id: format!("dev-{i}"),
                                    pubkey: me.clone(),
                                    created_at: boris_nostr::now(),
                                    text: q.to_string(),
                                    context: None,
                                    comment: None,
                                    source: boris_core::events::HighlightSource::Url(String::new()),
                                    authors: vec![],
                                    source_hint: None,
                                });
                            }
                        }
                        let cur = state.current.as_mut().expect("current");
                        cur.highlights = Some(list);
                    }
                }
                self.apply_highlights();
                self.try_link_focus();
            }
            Msg::Image { gen, index, bytes } => self.on_image(gen, index, bytes),
            Msg::Saved(Ok(item)) => {
                // Saved while viewing someone: back to your list, where it went.
                self.exit_profile();
                let key = item.key();
                {
                    let mut state = self.ivars().state.borrow_mut();
                    state.items.retain(|i| i.key() != key);
                    let category = item.category();
                    state.items.insert(0, item);
                    if state.filter.is_some_and(|f| f != category) || state.show_archive {
                        state.filter = None;
                        state.show_archive = false;
                    }
                    state.rebuild_view();
                }
                self.ui(|ui| {
                    ui.field.setStringValue(&ns(""));
                    ui.table.reloadData();
                    ui.table.scrollRowToVisible(0);
                    ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(0), false);
                });
                self.set_status("Saved to your reading list");
            }
            Msg::Saved(Err(e)) => {
                self.set_status("Not saved");
                alert(mtm(), "Couldn't save the link", &e);
            }
            Msg::Removed { item, result } => self.on_removed(item, result),
            Msg::Archived { item, archived, result } => self.on_archived(item, archived, result),
            Msg::Restored(result) => match result {
                Ok(what) => {
                    self.set_status(&what);
                    self.reload_local_list();
                }
                Err(e) => alert(mtm(), "Couldn't undo", &e),
            },
            Msg::Snapshot(path) => self.snapshot(&path),
            // Background progress is about your list: quiet while viewing someone.
            Msg::Status(_) if self.ivars().state.borrow().viewing.is_some() => {}
            Msg::Status(text) => self.set_status(&text),
            Msg::ProfileName { gen, name } => {
                if self.ivars().state.borrow().profile_gen != gen {
                    return;
                }
                if let Some(v) = self.ivars().state.borrow_mut().viewing.as_mut() {
                    v.name = name.clone();
                }
                self.update_profile_bar();
                if self.ivars().state.borrow().explore.person {
                    self.render_feed();
                    self.show_feed_panel();
                }
            }
            Msg::ProfileList { gen, items, done } => {
                if self.ivars().state.borrow().profile_gen != gen {
                    return;
                }
                {
                    let mut state = self.ivars().state.borrow_mut();
                    if let Some(v) = state.viewing.as_mut() {
                        v.list_synced |= done;
                    }
                    // Titles found earlier for the same items are kept.
                    let known: std::collections::HashMap<String, ReadingItem> =
                        state.items.iter().filter(|i| i.title.is_some()).map(|i| (i.key(), i.clone())).collect();
                    let mut items = items;
                    for item in items.iter_mut().filter(|i| i.title.is_none()) {
                        if let Some(k) = known.get(&item.key()) {
                            item.title = k.title.clone();
                            item.description = k.description.clone();
                        }
                    }
                    state.items = items;
                    state.rebuild_view();
                }
                self.ui(|ui| ui.table.reloadData());
                self.update_profile_bar();
                if self.ivars().state.borrow().explore.person {
                    self.show_feed_panel();
                }
            }
            Msg::ProfileHighlights { gen, list, done } => {
                if self.ivars().state.borrow().profile_gen != gen {
                    return;
                }
                if let Some(v) = self.ivars().state.borrow_mut().viewing.as_mut() {
                    v.highlights_synced |= done;
                    v.highlights = list;
                }
                if self.ivars().state.borrow().explore.person {
                    self.render_feed();
                    self.show_feed_panel();
                }
                self.update_profile_bar();
            }
            Msg::SavedToMine { key, result } => {
                let name = {
                    let mut state = self.ivars().state.borrow_mut();
                    if let Some(v) = state.viewing.as_mut() {
                        v.saving.remove(&key);
                    }
                    state.saving_mine.remove(&key);
                    if let Ok(item) = &result {
                        // Into your list: set aside while viewing, or the list itself.
                        let state = &mut *state;
                        let mine = match state.viewing.as_mut() {
                            Some(v) => &mut v.mine,
                            None => &mut state.items,
                        };
                        if !mine.iter().any(|i| i.key() == key) {
                            mine.insert(0, item.clone());
                        }
                        if state.viewing.is_none() {
                            state.rebuild_view();
                        }
                    }
                    state.viewing.as_ref().map(|v| v.name.clone())
                };
                self.ui(|ui| ui.table.reloadData());
                self.update_reader_bar();
                self.render_feed_if_visible();
                match result {
                    Ok(_) => self.set_status(&match name {
                        Some(n) => format!("Saved to your reading list \u{00B7} still viewing {n}"),
                        None => "Saved to your reading list".into(),
                    }),
                    Err(e) => {
                        self.set_status("Not saved");
                        alert(mtm(), "Couldn't save it to your list", &e);
                    }
                }
            }
            Msg::ProfileResolved(Ok(pk)) => self.view_profile(pk),
            Msg::ProfileResolved(Err(e)) => {
                self.set_status("Profile not found");
                alert(mtm(), "Couldn't find that profile", &e);
            }
            Msg::Fade { gen, token, strength } => self.on_fade(gen, token, strength),
            Msg::Refresh => self.refresh(),
            Msg::RelayRows(rows) => {
                let changed = {
                    let mut state = self.ivars().state.borrow_mut();
                    let changed = state.relay_rows != rows;
                    state.relay_rows = rows;
                    changed
                };
                let window = self.ivars().state.borrow().relays_window.clone();
                if let (true, Some(w)) = (changed, window) {
                    // Reloading rebuilds the rows; keep the selection (for Remove).
                    let selected = w.table.selectedRowIndexes();
                    w.table.reloadData();
                    w.table.selectRowIndexes_byExtendingSelection(&selected, false);
                }
            }
            Msg::RelayProbed { url, limits } => self.finish_add_relay(url, limits),
            Msg::DevToggleTheme => self.set_dark(!is_dark(mtm())),
            Msg::DevFocusHighlight(i) => self.reveal_highlight(i),
            Msg::DevPlayAudio(i) => self.toggle_audio(i),
            Msg::DevJump(id) => self.jump_to_anchor(&id),
            Msg::DevPdfScroll => {
                self.ui(|ui| unsafe {
                    if let Some(clip) = ui.pdf_view.documentView().and_then(|d| d.enclosingScrollView()).map(|s| s.contentView()) {
                        let mut o = clip.bounds().origin;
                        o.y += if clip.isFlipped() { 6.0 } else { -6.0 };
                        clip.scrollToPoint(o);
                        if let Some(sv) = clip.enclosingScrollView() {
                            sv.reflectScrolledClipView(&clip);
                        }
                    }
                });
            }
            Msg::DevField(text) => {
                self.ui(|ui| ui.field.setStringValue(&ns(&text)));
                self.save_link();
            }
            Msg::DevAction(name) => {
                let sel = Sel::register(&std::ffi::CString::new(name).unwrap_or_default());
                let app = NSApplication::sharedApplication(mtm());
                unsafe { app.sendAction_to_from(sel, None, None) };
            }
            Msg::DevFind(text) => {
                // The menu's own path: first responder, up the chain.
                let app = NSApplication::sharedApplication(mtm());
                let item = app.mainMenu().and_then(|m| m.itemWithTitle(&ns("Edit"))).and_then(|e| e.submenu()).and_then(|e| e.itemWithTitle(&ns("Find…")));
                let handled = unsafe { app.sendAction_to_from(sel!(performTextFinderAction:), None, item.as_deref().map(|i| i as &AnyObject)) };
                let bar = self.explore_ui().map(|e| objc2_app_kit::NSTextFinderBarContainer::isFindBarVisible(&*e.reader_scroll));
                boris_nostr::log(|| format!("DEV find: menu action handled={handled}; reader find bar visible {bar:?}"));
                let pdf_bar = self.ui(|ui| !ui.pdf_find.bar.isHidden()).unwrap_or(false);
                if pdf_bar {
                    self.ui(|ui| ui.pdf_find.field.setStringValue(&ns(&text)));
                    self.pdf_find_search();
                }
            }
            Msg::DevSelectText(loc, len) => {
                let pdf = self.ivars().state.borrow().current.as_ref().and_then(|c| c.pdf.clone());
                if let Some(sel) = pdf.as_ref().and_then(|p| p.selection(NSRange::new(loc, len))) {
                    self.ui(|ui| unsafe {
                        ui.window.makeFirstResponder(Some(&ui.pdf_view));
                        ui.pdf_view.setCurrentSelection(Some(&sel));
                    });
                    return;
                }
                self.ui(|ui| {
                    ui.window.makeFirstResponder(Some(&ui.reader));
                    ui.reader.setSelectedRange(NSRange::new(loc, len));
                });
            }
            Msg::Titles(resolved) => {
                {
                    let mut state = self.ivars().state.borrow_mut();
                    let by_key: std::collections::HashMap<String, &ReadingItem> =
                        resolved.iter().filter(|i| i.title.is_some()).map(|i| (i.key(), i)).collect();
                    let state = &mut *state;
                    let mine = state.viewing.as_mut().map(|v| &mut v.mine);
                    for item in state.items.iter_mut().chain(mine.into_iter().flatten()) {
                        if let Some(r) = by_key.get(&item.key()) {
                            if item.title.is_none() {
                                item.title = r.title.clone();
                                item.description = r.description.clone();
                            }
                            if r.author.is_some() {
                                item.author = r.author.clone();
                            }
                            if r.event_kind.is_some() {
                                item.event_kind = r.event_kind;
                            }
                        }
                    }
                    state.rebuild_view();
                }
                self.ui(|ui| ui.table.reloadData());
            }
            Msg::DevSelect(row) => {
                self.ui(|ui| ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false));
            }
        }
    }

    /// Shows only items of `filter` (`None` = all). The reader keeps whatever
    /// is open; it stays selected if it's in the filtered list.
    fn set_filter(&self, filter: Option<boris_core::events::Category>) {
        self.set_view(filter, false);
    }

    /// Shows a category (or all), or the Archive.
    fn set_view(&self, filter: Option<boris_core::events::Category>, archive: bool) {
        let row = {
            let mut state = self.ivars().state.borrow_mut();
            state.filter = filter;
            state.show_archive = archive;
            state.rebuild_view();
            let key = state.current.as_ref().map(|c| c.item.key());
            key.and_then(|k| state.row_of(&k))
        };
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        let key = if archive { "archive" } else { filter.map(|f| f.key()).unwrap_or("all") };
        unsafe { defaults.setObject_forKey(Some(&ns(key)), &ns(FILTER_KEY)) };
        self.ui(|ui| {
            ui.filter_control.setSelectedSegment(if archive { ARCHIVE_SEGMENT } else { filter_segment(filter) });
            ui.table.reloadData();
            match row {
                Some(r) => {
                    ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(r), false);
                    ui.table.scrollRowToVisible(r as NSInteger);
                }
                None => unsafe { ui.table.deselectAll(None) },
            }
        });
        self.update_filter_tooltips();
    }

    /// Segment tooltips with counts, e.g. "Notes (64)".
    fn update_filter_tooltips(&self) {
        let counts: Vec<(Option<boris_core::events::Category>, usize)> = {
            let state = self.ivars().state.borrow();
            let unread = |c: Option<boris_core::events::Category>| state.items.iter().filter(|i| !i.archived && c.is_none_or(|c| i.category() == c)).count();
            let mut v = vec![(None, unread(None))];
            for c in boris_core::events::Category::ALL {
                v.push((Some(c), unread(Some(c))));
            }
            v
        };
        let archived = self.ivars().state.borrow().items.iter().filter(|i| i.archived).count();
        self.ui(|ui| {
            for (cat, n) in counts {
                let label = cat.map(|c| c.label()).unwrap_or("All");
                ui.filter_control.setToolTip_forSegment(Some(&ns(&format!("{label} ({n})"))), filter_segment(cat));
            }
            ui.filter_control.setToolTip_forSegment(Some(&ns(&format!("Archive ({archived})"))), ARCHIVE_SEGMENT);
        });
    }

    /// Opens a `boris://` link (docs/url-scheme.md): selects the row if it's
    /// bookmarked, otherwise opens it without saving it.
    fn open_link(&self, link: &str) {
        use boris_core::events::{parse_open_url, OpenTarget};
        boris_nostr::log(|| format!("open link: {link}"));
        let Some(req) = parse_open_url(link) else { return };
        let (target, relay_hint) = match req.target {
            OpenTarget::Web { url } => (ItemTarget::Web { url }, None),
            OpenTarget::Naddr(n) => match boris_nostr::resolve_naddr(&n) {
                Some(t) => t,
                None => return,
            },
        };
        let item = ReadingItem {
            target,
            title: None,
            description: None,
            tags: vec![],
            saved_at: boris_nostr::now(),
            web_bookmark: None,
            relay_hint,
            missing: false,
            position: 0,
            author: None,
            event_kind: None,
            archived: false,
            archive_reactions: vec![],
        };
        self.ivars().state.borrow_mut().focus_link = req.highlight.map(|h| (item.key(), h, false));
        if self.ivars().state.borrow().session.is_none() {
            self.ivars().state.borrow_mut().pending_link = Some(item);
            return;
        }
        self.open_linked_item(item);
        // Already open (same item): focus straight away.
        self.try_link_focus();
    }

    /// Focuses the highlight a link asked for, once the item's highlights are
    /// in; if it isn't among them, fetches it by id (once) and adds it.
    fn try_link_focus(&self) {
        let (key, id, fetched, gen, session, index, anchored) = {
            let state = self.ivars().state.borrow();
            let Some((key, id, fetched)) = state.focus_link.clone() else { return };
            let Some(cur) = state.current.as_ref() else { return };
            if cur.item.key() != key {
                return;
            }
            let index = cur.highlights.as_ref().and_then(|hs| hs.iter().position(|h| h.event_id == id));
            let anchored = index.is_some_and(|i| cur.anchors.get(i).copied().flatten().is_some());
            (key, id, fetched, state.gen, state.session.clone(), index, anchored)
        };
        match index {
            Some(i) => {
                if anchored {
                    self.ivars().state.borrow_mut().focus_link = None;
                    self.reveal_highlight(i);
                }
                // Not anchored yet (text still rendering): a later delivery retries.
            }
            None if !fetched => {
                self.ivars().state.borrow_mut().focus_link = Some((key, id.clone(), true));
                let Some(session) = session else { return };
                spawn(async move {
                    if let Ok(Some(ev)) = session.fetch_event(&id, None).await {
                        if let Some(highlight) = Highlight::from_event(&ev) {
                            post(Msg::LinkedHighlight { gen, highlight });
                        }
                    }
                });
            }
            None => {}
        }
    }

    fn open_linked_item(&self, item: ReadingItem) {
        let row = self.ivars().state.borrow().row_of(&item.key());
        match row {
            Some(r) => {
                self.ui(|ui| {
                    ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(r), false);
                    ui.table.scrollRowToVisible(r as NSInteger);
                });
            }
            None => {
                self.ui(|ui| unsafe { ui.table.deselectAll(None) });
                self.open_entry(item);
                let whose = self.ivars().state.borrow().viewing.as_ref().map(|v| format!("Not in {}'s list", v.name));
                self.set_status(&whose.unwrap_or_else(|| "Not in your reading list".into()));
            }
        };
    }

    /// Re-reads settings and connection states into the window.
    fn refresh_relay_rows(&self) {
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        spawn(async move {
            let connected: HashSet<String> = session
                .relay_report()
                .await
                .into_iter()
                .filter(|r| r.connected)
                .map(|r| r.url.trim_end_matches('/').to_string())
                .collect();
            let rows = boris_nostr::relay_settings().relays.into_iter().map(|r| {
                let c = connected.contains(&r.url);
                (r, c)
            });
            post(Msg::RelayRows(rows.collect()));
        });
    }

    /// Edits the (Boris-only) relay settings and applies them to the pool.
    fn edit_relays(&self, f: impl FnOnce(&mut boris_nostr::relays::RelaySettings) + Send + 'static) {
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        spawn(async move {
            session.edit_relay_settings(f).await;
            let rows: Vec<_> = boris_nostr::relay_settings().relays.into_iter().map(|r| (r, false)).collect();
            post(Msg::RelayRows(rows));
        });
        self.refresh_relay_rows();
    }

    /// Add: validate, check the relay's NIP-11 limits, then add (maybe read-only).
    fn start_add_relay(&self) {
        let Some(w) = self.ivars().state.borrow().relays_window.clone() else { return };
        let input = w.field.stringValue().to_string();
        let input = if input.contains("://") { input } else { format!("wss://{}", input.trim()) };
        let Some(url) = boris_nostr::relays::normalize(&input) else {
            alert(mtm(), "That isn't a relay address", "Enter something like wss://relay.example.com");
            return;
        };
        if boris_nostr::relay_settings().get(&url).is_some() {
            alert(mtm(), "Already in the list", &url);
            return;
        }
        let http = self.ivars().state.borrow().reader.http().clone();
        spawn(async move {
            let info_url = url.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1);
            let limits = async {
                let res = http.get(&info_url).header("Accept", "application/nostr+json").send().await.ok()?;
                let json: serde_json::Value = serde_json::from_str(&res.text().await.ok()?).ok()?;
                let l = json.get("limitation")?;
                let mut out = Vec::new();
                for (key, label) in [("payment_required", "requires payment"), ("auth_required", "requires login"), ("restricted_writes", "restricts who can post")] {
                    if l.get(key).and_then(|v| v.as_bool()) == Some(true) {
                        out.push(label.to_string());
                    }
                }
                Some(out)
            };
            let limits = tokio::time::timeout(Duration::from_secs(6), limits).await.ok().flatten().unwrap_or_default();
            post(Msg::RelayProbed { url, limits });
        });
    }

    fn finish_add_relay(&self, url: String, limits: Vec<String>) {
        let mut read_only = false;
        if !limits.is_empty() {
            let a = NSAlert::new(mtm());
            a.setMessageText(&ns(&format!("{} {}", url.trim_start_matches("wss://"), limits.join(", "))));
            a.setInformativeText(&ns("It may reject your bookmarks and highlights. Add it as read-only (Boris reads from it but doesn't publish to it)?"));
            a.addButtonWithTitle(&ns("Add Read-Only"));
            a.addButtonWithTitle(&ns("Add Anyway"));
            a.addButtonWithTitle(&ns("Cancel"));
            match a.runModal() {
                r if r == NSAlertFirstButtonReturn => read_only = true,
                r if r == NSAlertFirstButtonReturn + 1 => {}
                _ => return,
            }
        }
        if let Some(w) = self.ivars().state.borrow().relays_window.clone() {
            w.field.setStringValue(&ns(""));
        }
        self.edit_relays(move |s| {
            if s.add(&url).is_ok() && read_only {
                s.set(&url, true, false);
            }
        });
    }

    fn show_relays_window(&self) {
        let mtm = mtm();
        if let Some(w) = self.ivars().state.borrow().relays_window.clone() {
            w.window.makeKeyAndOrderFront(None);
            self.refresh_relay_rows();
            return;
        }
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, 640.0, 560.0),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&ns("Relays"));
        window.setMinSize(NSSize::new(520.0, 320.0));
        let Some(content) = window.contentView() else { return };
        let target: &AnyObject = self;

        let table = NSTableView::initWithFrame(NSTableView::alloc(mtm), rect(0.0, 0.0, 616.0, 320.0));
        for (id, title, width) in [("status", "", 24.0), ("url", "Relay", 250.0), ("enabled", "On", 56.0), ("read", "Read", 56.0), ("write", "Write", 56.0), ("source", "Source", 96.0)] {
            let col = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns(id));
            col.setTitle(&ns(title));
            col.setWidth(width);
            col.setEditable(false);
            if matches!(id, "enabled" | "read" | "write") {
                col.headerCell().setAlignment(objc2_app_kit::NSTextAlignment::Center);
            }
            table.addTableColumn(&col);
        }
        table.setRowHeight(28.0);
        table.setStyle(NSTableViewStyle::Inset);
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(12.0, 116.0, 616.0, 432.0));
        scroll.setDocumentView(Some(&table));
        scroll.setHasVerticalScroller(true);
        scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        content.addSubview(&scroll);

        let note = NSTextField::wrappingLabelWithString(&ns("Boris-only settings: your published relay list isn't changed. On = Boris connects (switch off a relay that's down, keep it for later). Read = Boris loads from it; Write = Boris publishes your bookmarks and highlights to it."), mtm);
        note.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        note.setTextColor(Some(&NSColor::secondaryLabelColor()));
        note.setFrame(rect(12.0, 74.0, 616.0, 40.0));
        note.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin);
        content.addSubview(&note);

        let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(12.0, 46.0, 520.0, 24.0));
        field.setPlaceholderString(Some(&ns("wss://relay.example.com")));
        field.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin);
        unsafe {
            field.setTarget(Some(target));
            field.setAction(Some(sel!(relayAdd:)));
        }
        content.addSubview(&field);
        let button = |title: &str, action: Sel, x: f64, y: f64, w: f64| {
            let b = unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns(title), Some(target), Some(action), mtm) };
            b.setFrame(rect(x, y, w, 28.0));
            content.addSubview(&b);
            b
        };
        let add = button("Add", sel!(relayAdd:), 540.0, 44.0, 88.0);
        add.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewMaxYMargin);
        button("Remove", sel!(relayRemove:), 8.0, 10.0, 96.0);
        button("Remove All", sel!(relayRemoveAll:), 106.0, 10.0, 110.0);
        let restore = button("Restore Defaults", sel!(relayRestore:), 480.0, 10.0, 150.0);
        restore.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);

        let delegate = RelaysTable::new(mtm);
        {
            // Rows are there on first draw; connection states follow.
            let mut state = self.ivars().state.borrow_mut();
            state.relay_rows = boris_nostr::relay_settings().relays.into_iter().map(|r| (r, false)).collect();
            state.relays_window = Some(RelaysWindow { window: window.clone(), table: table.clone(), field, _delegate: delegate.clone() });
        }
        // After the borrow ends: the table asks its data source right away.
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(&*delegate)));
            table.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        }
        table.reloadData();
        window.center();
        window.makeKeyAndOrderFront(None);
        self.refresh_relay_rows();
    }

    /// Never leave the reader empty: reopen the last item read (or the
    /// newest). With nothing to read, make sure the sidebar is visible.
    fn ensure_something_shown(&self) {
        if self.ivars().state.borrow().explore.visible {
            return;
        }
        let (has_current, items) = {
            let state = self.ivars().state.borrow();
            (state.current.is_some(), state.view.iter().map(|&n| state.items[n].key()).collect::<Vec<_>>())
        };
        if has_current || self.ivars().state.borrow().pending_link.is_some() {
            return;
        }
        if items.is_empty() {
            self.ui(|ui| {
                if ui.sidebar_item.isCollapsed() {
                    ui.sidebar_item.setCollapsed(false);
                }
            });
            return;
        }
        let last = objc2_foundation::NSUserDefaults::standardUserDefaults().stringForKey(&ns(LAST_ITEM_KEY)).map(|s| s.to_string());
        let row = last.and_then(|k| items.iter().position(|i| *i == k)).unwrap_or(0);
        self.ui(|ui| {
            ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false);
            ui.table.scrollRowToVisible(row as NSInteger);
        });
    }

    fn snapshot(&self, path: &str) {
        // Development: BORIS_DEV_FEED_OPEN=n opens the feed's n-th card at the first snapshot.
        if let (Some(n), true) = (std::env::var("BORIS_DEV_FEED_OPEN").ok().and_then(|v| v.parse::<usize>().ok()), path.ends_with("-0.png")) {
            let idx = {
                // Card n in feed order = the n-th "boris-feed:" link target.
                let storage = self.explore_ui().and_then(|e| unsafe { e.text.textStorage() });
                storage.and_then(|st| {
                    let mut found = Vec::new();
                    let mut at = 0;
                    while at < st.length() {
                        let mut range = NSRange::new(0, 0);
                        let v = unsafe { st.attribute_atIndex_effectiveRange(objc2_app_kit::NSLinkAttributeName, at, &mut range) };
                        if let Some(u) = v.and_then(|v| v.downcast::<NSURL>().ok()).and_then(|u| u.absoluteString()) {
                            if let Some(i) = u.to_string().strip_prefix("boris-feed:").and_then(|i| i.parse::<usize>().ok()) {
                                if found.last() != Some(&i) {
                                    found.push(i);
                                }
                            }
                        }
                        at = (range.location + range.length).max(at + 1);
                    }
                    found.get(n).copied()
                })
            };
            if let Some(idx) = idx {
                self.open_feed_highlight(idx);
            }
        }
        // Development: BORIS_DEV_RELAYS opens and snapshots the Relays window.
        if std::env::var("BORIS_DEV_RELAYS").is_ok() {
            if self.ivars().state.borrow().relays_window.is_none() {
                self.show_relays_window();
            }
            let w = self.ivars().state.borrow().relays_window.clone();
            if let Some(w) = w {
                // BORIS_DEV_RELAY_CLICK=row,column clicks that switch (on the first snapshot).
                if let (Ok(spec), true) = (std::env::var("BORIS_DEV_RELAY_CLICK"), path.ends_with("-0.png")) {
                    let mut it = spec.split(',');
                    let row: NSInteger = it.next().and_then(|r| r.parse().ok()).unwrap_or(0);
                    let col = w.table.columnWithIdentifier(&ns(it.next().unwrap_or("enabled")));
                    let cell = w.table.viewAtColumn_row_makeIfNecessary(col, row, true);
                    if let Some(switch) = cell.and_then(|c| c.subviews().firstObject()) {
                        if let Some(switch) = switch.downcast_ref::<objc2_app_kit::NSSwitch>() {
                            unsafe { switch.performClick(None) };
                        }
                    }
                }
                write_snapshot(&w.window, path);
            }
            return;
        }
        self.ui(|ui| {
            boris_nostr::log(|| format!("snapshot {path}: key window = {}", ui.window.isKeyWindow()));
            if std::env::var("BORIS_DEV_HIT_CHIPS").is_ok() {
                let chips = self.explore_ui().map(|e| e.levels).unwrap_or_default();
                for c in chips {
                    let f = c.chip.frame();
                    let centre = NSPoint::new(f.origin.x + f.size.width / 2.0, f.origin.y + f.size.height / 2.0);
                    let Some(header) = (unsafe { c.chip.superview() }) else { continue };
                    // hitTest takes a point in the receiver's superview's coordinates.
                    let outer = unsafe { header.superview() };
                    let p = header.convertPoint_toView(centre, outer.as_deref());
                    let hit = header.hitTest(p);
                    let is_button = hit.as_deref().is_some_and(|v| std::ptr::eq(v, &**c.button as &NSView));
                    boris_nostr::log(|| format!("chip {} hit button: {is_button}", c.button.tag()));
                }
                // ...and click Following, to check the toggle.
                if let Some(c) = self.explore_ui().and_then(|e| e.levels.get(1).cloned()) {
                    unsafe { c.button.performClick(None) };
                }
            }
            write_snapshot(&ui.window, path)
        });
    }

    // -----------------------------------------------------------------------
    // Reading
    // -----------------------------------------------------------------------

    fn open_item(&self, row: usize) {
        let Some(item) = self.ivars().state.borrow().at(row).cloned() else { return };
        self.open_entry(item);
    }

    /// Opens any item — a reading-list row, or a transient one from a link.
    fn open_entry(&self, item: ReadingItem) {
        // Consumed by every open, so it never outlives the one it was set for.
        let from_feed = std::mem::take(&mut self.ivars().state.borrow_mut().opening_from_feed);
        self.hide_feed();
        if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.item.key() == item.key()) {
            return;
        }
        // The previous item's players belong to its text: remove them first.
        self.clear_audio_cards();
        let (item, gen, session, library) = {
            let mut state = self.ivars().state.borrow_mut();
            state.gen += 1;
            state.current = Some(Current { item: item.clone(), doc: None, rendered: None, highlights: None, anchors: vec![], highlight_target: None, source_author: None, focused: None, focus_strength: 0.0, fade_token: 0, audio_cards: vec![], pinned: vec![], pdf: None, pdf_selections: vec![], pdf_find: None, from_feed });
            (item, state.gen, state.session.clone(), state.library.clone())
        };
        self.update_reader_bar();
        let (Some(session), Some(library)) = (session, library) else {
            self.show_message(&item.display_title(), "Connecting…");
            return;
        };
        unsafe {
            objc2_foundation::NSUserDefaults::standardUserDefaults().setObject_forKey(Some(&ns(&item.key())), &ns(LAST_ITEM_KEY));
        }
        let opened = std::time::Instant::now();
        // Prepared: render straight from disk, no network.
        if let Some(prepared) = library.cached(&item) {
            self.show_panel(&[], &[]);
            let target = prepared.highlight_target.clone();
            self.show_prepared(prepared);
            boris_nostr::log(|| format!("STAGE open (prepared) {}: {:.1}ms", item.key().chars().take(40).collect::<String>(), opened.elapsed().as_secs_f64() * 1000.0));
            spawn(load_highlights(session, target, gen));
            return;
        }
        self.show_message(&item.display_title(), "Loading…");
        self.show_panel(&[], &[]);
        spawn(async move {
            let result = library.prepare(&item).await;
            boris_nostr::log(|| format!("STAGE open (fetched) {}: {:.3}s ({})", item.key().chars().take(40).collect::<String>(), opened.elapsed().as_secs_f64(), if result.is_ok() { "ok" } else { "error" }));
            match result {
                Ok(prepared) => {
                    let target = prepared.highlight_target.clone();
                    post(Msg::Document { gen, result: Ok(prepared) });
                    load_highlights(session, target, gen).await;
                }
                Err(e) => post(Msg::Document { gen, result: Err(e) }),
            }
        });
    }

    fn on_document(&self, gen: u64, result: Result<crate::library::Prepared, String>) {
        let doc = {
            let state = self.ivars().state.borrow();
            if state.gen != gen {
                return;
            }
            match result {
                Ok(doc) => doc,
                Err(e) => {
                    let title = state.current.as_ref().map(|c| c.item.display_title()).unwrap_or_default();
                    drop(state);
                    self.show_message(&title, &format!("{e}\n\nUse File → Open Original (⇧⌘O) to read it in your browser."));
                    return;
                }
            }
        };
        self.show_prepared(doc);
    }

    /// Shows a prepared item: an article in the text reader, or a PDF's pages.
    fn show_prepared(&self, prepared: crate::library::Prepared) {
        let pdf = match &prepared.pdf {
            Some(path) => match crate::pdf::Pdf::open(path) {
                Some(pdf) => Some(std::rc::Rc::new(pdf)),
                None => {
                    self.show_message(&prepared.doc.meta.title, "This PDF couldn't be opened.\n\nUse File → Open Original (⇧⌘O) to read it in your browser.");
                    return;
                }
            },
            None => None,
        };
        if let Some(cur) = self.ivars().state.borrow_mut().current.as_mut() {
            cur.highlight_target = Some(prepared.highlight_target);
            cur.source_author = prepared.source_author;
            cur.doc = Some(prepared.doc);
            cur.pdf = pdf.clone();
            cur.pdf_selections.clear();
        }
        match pdf {
            Some(pdf) => {
                self.show_pdf_pane(true);
                self.ui(|ui| unsafe {
                    ui.pdf_view.setDocument(Some(&pdf.doc));
                    if let Some(first) = pdf.doc.pageAtIndex(0) {
                        ui.pdf_view.goToPage(&first);
                    }
                });
                self.watch_pdf_scrolling();
                self.apply_highlights();
                self.try_link_focus();
            }
            None => {
                self.show_pdf_pane(false);
                self.rerender(true);
            }
        }
    }

    /// Renders the current document (e.g. after load or zoom) and starts image loads.
    fn rerender(&self, scroll_top: bool) {
        if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some()) {
            self.apply_highlights();
            return;
        }
        let mtm = mtm();
        let (rendered, gen) = {
            let state = self.ivars().state.borrow();
            let Some(doc) = state.current.as_ref().and_then(|c| c.doc.as_ref()) else { return };
            (render::render(mtm, doc, state.scale), state.gen)
        };
        self.ui(|ui| {
            if let Some(storage) = unsafe { ui.reader.textStorage() } {
                storage.setAttributedString(&rendered.string);
            }
            if scroll_top {
                ui.reader.scrollRangeToVisible(NSRange::new(0, 0));
            }
        });
        let library = self.ivars().state.borrow().library.clone();
        let images = rendered.images.clone();
        let audios = rendered.audios.clone();
        if let Some(cur) = self.ivars().state.borrow_mut().current.as_mut() {
            cur.rendered = Some(rendered);
        }
        for (index, src) in images {
            let Some(lib) = library.clone() else { continue };
            // Cached images go in during this same pass, so nothing pops in later.
            if let Some(bytes) = lib.cached_image(&src) {
                self.on_image(gen, index, bytes);
                continue;
            }
            spawn(async move {
                if let Some(bytes) = lib.image(&src).await {
                    post(Msg::Image { gen, index, bytes });
                }
            });
        }
        self.apply_highlights();
        self.center_column();
        self.make_audio_cards(&audios);
        self.try_link_focus();
    }

    fn clear_audio_cards(&self) {
        let cards = self.ivars().state.borrow_mut().current.as_mut().map(|c| std::mem::take(&mut c.audio_cards)).unwrap_or_default();
        for c in cards {
            c.card.removeFromSuperview();
        }
        // Safety net: sweep any orphaned player cards (they must never outlive
        // their text). Player cards are the reader's NSBox subviews — except
        // the Highlight pill, which is also an NSBox and stays.
        self.ui(|ui| {
            let pill: *const objc2_app_kit::NSBox = &*ui.highlight_button;
            for view in ui.reader.subviews().iter() {
                let is_box = view.downcast_ref::<objc2_app_kit::NSBox>().is_some();
                let is_pill = std::ptr::eq(&*view as *const NSView as *const objc2_app_kit::NSBox, pill);
                if is_box && !is_pill {
                    view.removeFromSuperview();
                }
            }
        });
    }

    /// Creates the inline players for a freshly rendered document.
    fn make_audio_cards(&self, audios: &[(usize, String)]) {
        self.clear_audio_cards();
        if audios.is_empty() {
            return;
        }
        let mtm = mtm();
        let Some(reader) = self.ui(|ui| ui.reader.clone()) else { return };
        let target: &AnyObject = self;
        let (w, h) = render::AUDIO_CARD;
        let mut cards = Vec::new();
        for (i, (index, src)) in audios.iter().enumerate() {
            let card = objc2_app_kit::NSBox::new(mtm);
            card.setBoxType(objc2_app_kit::NSBoxType::Custom);
            card.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
            card.setCornerRadius(12.0);
            card.setBorderWidth(1.0);
            card.setBorderColor(&NSColor::separatorColor());
            card.setFillColor(&NSColor::quaternarySystemFillColor());
            card.setContentViewMargins(NSSize::new(0.0, 0.0));
            card.setFrame(rect(0.0, 0.0, w, h));
            let Some(content) = card.contentView() else { continue };

            let icon = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("play.circle.fill"), Some(&ns("Play")));
            let button = match icon {
                Some(img) => unsafe { objc2_app_kit::NSButton::buttonWithImage_target_action(&img, Some(target), Some(sel!(audioToggle:)), mtm) },
                None => unsafe { objc2_app_kit::NSButton::buttonWithTitle_target_action(&ns("Play"), Some(target), Some(sel!(audioToggle:)), mtm) },
            };
            button.setBordered(false);
            button.setImageScaling(objc2_app_kit::NSImageScaling::ScaleProportionallyUpOrDown);
            button.setFrame(rect(12.0, (h - 34.0) / 2.0, 34.0, 34.0));
            button.setTag(i as NSInteger);
            button.setToolTip(Some(&ns("Play / pause (\u{2325}\u{2318}P)")));
            content.addSubview(&button);

            let host = src.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("").trim_start_matches("www.");
            let label = NSTextField::labelWithString(&ns(&format!("Listen \u{00B7} {host}")), mtm);
            label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, unsafe { objc2_app_kit::NSFontWeightSemibold })));
            label.setTextColor(Some(&NSColor::secondaryLabelColor()));
            label.setFrame(rect(56.0, h - 25.0, w - 150.0, 16.0));
            label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
            content.addSubview(&label);

            let slider = unsafe { objc2_app_kit::NSSlider::sliderWithValue_minValue_maxValue_target_action(0.0, 0.0, 1.0, Some(target), Some(sel!(audioSeek:)), mtm) };
            slider.setControlSize(objc2_app_kit::NSControlSize::Small);
            slider.setFrame(rect(56.0, 9.0, w - 56.0 - 96.0, 20.0));
            slider.setTag(i as NSInteger);
            slider.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
            content.addSubview(&slider);

            let time = NSTextField::labelWithString(&ns(""), mtm);
            time.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.0, unsafe { objc2_app_kit::NSFontWeightRegular })));
            time.setTextColor(Some(&NSColor::tertiaryLabelColor()));
            time.setAlignment(objc2_app_kit::NSTextAlignment::Right);
            time.setFrame(rect(w - 96.0, 11.0, 84.0, 16.0));
            time.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            content.addSubview(&time);

            reader.addSubview(&card);
            cards.push(AudioCard { index: *index, src: src.clone(), card, button, slider, time });
        }
        if let Some(cur) = self.ivars().state.borrow_mut().current.as_mut() {
            cur.audio_cards = cards;
        }
        self.layout_audio_cards();
        self.update_audio_cards();
    }

    /// Puts each player card exactly over its placeholder in the text.
    fn layout_audio_cards(&self) {
        let positions: Vec<(Retained<objc2_app_kit::NSBox>, usize)> = self
            .ivars()
            .state
            .borrow()
            .current
            .as_ref()
            .map(|c| c.audio_cards.iter().map(|a| (a.card.clone(), a.index)).collect())
            .unwrap_or_default();
        if positions.is_empty() {
            return;
        }
        self.ui(|ui| {
            let (Some(lm), Some(tc)) = (unsafe { ui.reader.layoutManager() }, unsafe { ui.reader.textContainer() }) else { return };
            let origin = ui.reader.textContainerOrigin();
            let padding = tc.lineFragmentPadding();
            let width = (tc.size().width - 2.0 * padding).min(render::AUDIO_CARD.0).max(200.0);
            for (card, index) in positions {
                let glyphs = unsafe { lm.glyphRangeForCharacterRange_actualCharacterRange(NSRange::new(index, 1), std::ptr::null_mut()) };
                let r = lm.boundingRectForGlyphRange_inTextContainer(glyphs, &tc);
                let h = render::AUDIO_CARD.1;
                // Flipped view: aligned with the text column, bottom-aligned with the placeholder.
                let x = origin.x + padding;
                let y = r.origin.y + origin.y + (r.size.height - h).max(0.0);
                card.setFrame(rect(x, y, width, h));
            }
        });
    }

    /// Reflects playback state in the cards (called 4× a second).
    fn update_audio_cards(&self) {
        let cards: Vec<(String, Retained<objc2_app_kit::NSButton>, Retained<objc2_app_kit::NSSlider>, Retained<NSTextField>)> = self
            .ivars()
            .state
            .borrow()
            .current
            .as_ref()
            .map(|c| c.audio_cards.iter().map(|a| (a.src.clone(), a.button.clone(), a.slider.clone(), a.time.clone())).collect())
            .unwrap_or_default();
        if cards.is_empty() {
            return;
        }
        let st = crate::audio::status();
        for (src, button, slider, time) in cards {
            let active = st.src.as_deref() == Some(src.as_str());
            let playing = active && st.playing;
            let symbol = if playing { "pause.circle.fill" } else { "play.circle.fill" };
            button.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(if playing { "Pause" } else { "Play" }))).as_deref());
            let text = if !active {
                String::new()
            } else if let Some(e) = &st.error {
                e.clone()
            } else if st.loading {
                "Loading\u{2026}".into()
            } else {
                match st.duration {
                    Some(d) => {
                        if playing {
                            slider.setDoubleValue(st.position.as_secs_f64() / d.as_secs_f64().max(1.0));
                        }
                        format!("{} / {}", crate::audio::format_time(st.position), crate::audio::format_time(d))
                    }
                    None => crate::audio::format_time(st.position),
                }
            };
            time.setStringValue(&ns(&text));
            slider.setEnabled(active && st.duration.is_some() && st.error.is_none());
        }
    }

    /// Plays/pauses the `i`th audio of the open item (downloading it first).
    fn toggle_audio(&self, i: usize) {
        let (src, http) = {
            let state = self.ivars().state.borrow();
            let src = state.current.as_ref().and_then(|c| c.audio_cards.get(i).map(|a| a.src.clone()));
            (src, state.reader.http().clone())
        };
        if let Some(src) = src {
            crate::audio::toggle(&src, http, library_dir().join("audio"), runtime());
            self.update_audio_cards();
        }
    }

    fn on_image(&self, gen: u64, index: usize, bytes: Vec<u8>) {
        if self.ivars().state.borrow().gen != gen {
            return;
        }
        let data = NSData::with_bytes(&bytes);
        let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else { return };
        let natural = image.size();
        if natural.width < 2.0 || natural.height < 2.0 {
            return;
        }
        let max_w = COLUMN_WIDTH.min(self.column_width());
        let w = natural.width.min(max_w);
        let size = NSSize::new(w, natural.height * w / natural.width);
        self.ui(|ui| {
            if let Some(storage) = unsafe { ui.reader.textStorage() } {
                if index < storage.length() {
                    render::set_attachment(&storage, index, &image, size);
                }
            }
        });
    }

    fn apply_highlights(&self) {
        if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some()) {
            self.apply_pdf_highlights(true);
            return;
        }
        let mut state = self.ivars().state.borrow_mut();
        let me = state.session.as_ref().map(|s| s.public_key().to_hex());
        let Some(cur) = state.current.as_mut() else { return };
        let (Some(rendered), Some(highlights)) = (cur.rendered.as_ref(), cur.highlights.as_ref()) else { return };
        let anchors: Vec<Option<NSRange>> = highlights
            .iter()
            .map(|h| {
                find_quote(&rendered.layout.text, &h.text, h.context.as_deref()).map(|r| {
                    let u = rendered.layout.utf16_range(r);
                    NSRange::new(rendered.header_utf16 + u.start, u.end - u.start)
                })
            })
            .collect();
        let highlights = highlights.clone();
        let focused = cur.focused.clone();
        let strength = cur.focus_strength;
        cur.anchors = anchors.clone();
        let show = state.highlight_show;
        let circle = state.explore.circle.clone();
        drop(state);
        self.ui(|ui| {
            if let Some(storage) = unsafe { ui.reader.textStorage() } {
                // Soft ones first, the focused one last so it wins where they overlap.
                let mut order: Vec<usize> = (0..highlights.len()).collect();
                order.sort_by_key(|&i| focused.as_deref() == Some(highlights[i].event_id.as_str()));
                for i in order {
                    let (h, range) = (&highlights[i], anchors[i]);
                    if let Some(r) = range {
                        if r.location + r.length <= storage.length() {
                            let s = if focused.as_deref() == Some(h.event_id.as_str()) { strength } else { 0.0 };
                            let mine = me.as_deref() == Some(h.pubkey.as_str());
                            let level = level_of(&h.pubkey, me.as_deref(), &circle);
                            render::apply_highlight(&storage, r, level, s, show.tints(mine));
                        }
                    }
                }
            }
        });
        self.show_panel(&highlights, &anchors);
    }

    /// Tints highlights on the PDF's pages. `anchor` = find each quote again
    /// (highlights changed); otherwise only the colours change (focus fade).
    fn apply_pdf_highlights(&self, anchor: bool) {
        let dark = is_dark(mtm());
        let mut state = self.ivars().state.borrow_mut();
        let me = state.session.as_ref().map(|s| s.public_key().to_hex());
        let show = state.highlight_show;
        let circle = state.explore.circle.clone();
        let Some(cur) = state.current.as_mut() else { return };
        let Some(pdf) = cur.pdf.clone() else { return };
        let highlights = cur.highlights.clone().unwrap_or_default();
        if anchor || cur.pdf_selections.len() != highlights.len() {
            cur.anchors = highlights.iter().map(|h| pdf.find(&h.text, h.context.as_deref())).collect();
            cur.pdf_selections = cur.anchors.iter().map(|a| a.and_then(|r| pdf.selection(r))).collect();
        }
        let (focused, strength) = (cur.focused.clone(), cur.focus_strength);
        let mut tinted: Vec<(bool, Retained<objc2_pdf_kit::PDFSelection>)> = Vec::new();
        for (h, sel) in highlights.iter().zip(&cur.pdf_selections) {
            let Some(sel) = sel else { continue };
            let is_focused = focused.as_deref() == Some(h.event_id.as_str());
            let mine = me.as_deref() == Some(h.pubkey.as_str());
            let level = level_of(&h.pubkey, me.as_deref(), &circle);
            let Some(color) = render::highlight_color(level, if is_focused { strength } else { 0.0 }, show.tints(mine)) else { continue };
            unsafe { sel.setColor(Some(&crate::pagetint::for_page(&color, dark))) };
            tinted.push((is_focused, sel.clone()));
        }
        // The focused one last, so it's drawn on top.
        tinted.sort_by_key(|(f, _)| *f);
        let anchors = cur.anchors.clone();
        let mut list: Vec<Retained<objc2_pdf_kit::PDFSelection>> = tinted.into_iter().map(|(_, s)| s).collect();
        // Find matches over everything: all of them soft, the current one strong.
        if let Some((_, matches, at)) = &cur.pdf_find {
            for (i, m) in matches.iter().enumerate() {
                let alpha = if i == *at { 0.75 } else { 0.3 };
                unsafe { m.setColor(Some(&crate::pagetint::for_page(&NSColor::systemYellowColor().colorWithAlphaComponent(alpha), dark))) };
                list.push(m.clone());
            }
            if let Some(m) = matches.get(*at) {
                list.push(m.clone());
            }
        }
        drop(state);
        self.ui(|ui| unsafe { ui.pdf_view.setHighlightedSelections(Some(&objc2_foundation::NSArray::from_retained_slice(&list))) });
        if anchor {
            self.show_panel(&highlights, &anchors);
        }
    }

    /// The selected reader text as a highlight: (text, context). `None` if
    /// nothing highlightable is selected (or the item can't take highlights).
    fn selection_to_highlight(&self) -> Option<(String, Option<String>)> {
        let pdf = {
            let state = self.ivars().state.borrow();
            let cur = state.current.as_ref()?;
            cur.highlight_target.as_ref()?;
            cur.pdf.clone()
        };
        if let Some(pdf) = pdf {
            let selection = self.ui(|ui| unsafe { ui.pdf_view.currentSelection() })??;
            return pdf.highlight_of(&selection);
        }
        let sel = self.ui(|ui| ui.reader.selectedRange())?;
        if sel.length == 0 {
            return None;
        }
        let state = self.ivars().state.borrow();
        let cur = state.current.as_ref()?;
        cur.highlight_target.as_ref()?;
        let r = cur.rendered.as_ref()?;
        let end_u = (sel.location + sel.length).checked_sub(r.header_utf16)?;
        let start_u = sel.location.saturating_sub(r.header_utf16);
        if end_u <= start_u {
            return None;
        }
        let (s, e) = (r.layout.byte_offset(start_u), r.layout.byte_offset(end_u));
        let text: String = r.layout.text[s..e]
            .chars()
            .filter(|c| *c != boris_core::document::ATTACHMENT_CHAR && *c != boris_core::document::ANCHOR_CHAR)
            .map(|c| if c == '\u{2028}' { '\n' } else { c })
            .collect::<String>()
            .trim()
            .to_string();
        if text.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            return None;
        }
        let block = r.layout.blocks.iter().find(|b| b.range.start <= s && s <= b.range.end)?;
        let paragraph = &r.layout.text[block.range.clone()];
        let rel = (s - block.range.start)..(e.min(block.range.end) - block.range.start);
        let context = boris_core::anchor::context_around(paragraph, rel).map(|c| c.replace(boris_core::document::ANCHOR_CHAR, ""));
        Some((text, context))
    }

    /// Shows the floating Highlight button above the selection's first line.
    fn update_highlight_button(&self) {
        let show = self.selection_to_highlight().is_some();
        let is_pdf = self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some());
        if is_pdf {
            self.place_pdf_highlight_button(show);
            return;
        }
        self.ui(|ui| {
            let button = &ui.highlight_button;
            // It lives in the text (so it scrolls with it); it may have been on a PDF.
            let in_reader = unsafe { button.superview() }.is_some_and(|s| std::ptr::eq(&*s, &**ui.reader as &NSView));
            if !in_reader {
                button.removeFromSuperview();
                ui.reader.addSubview(button);
            }
            if !show {
                button.setHidden(true);
                return;
            }
            let (Some(lm), Some(tc)) = (unsafe { ui.reader.layoutManager() }, unsafe { ui.reader.textContainer() }) else { return };
            let sel = ui.reader.selectedRange();
            let first = NSRange::new(sel.location, 1);
            let glyphs = unsafe { lm.glyphRangeForCharacterRange_actualCharacterRange(first, std::ptr::null_mut()) };
            let rect = lm.boundingRectForGlyphRange_inTextContainer(glyphs, &tc);
            let origin = ui.reader.textContainerOrigin();
            let size = button.frame().size;
            let x = (rect.origin.x + origin.x).max(4.0);
            // The text view is flipped (y grows downward): place above the line, else below.
            let mut y = rect.origin.y + origin.y - size.height - 6.0;
            if y < 0.0 {
                y = rect.origin.y + origin.y + rect.size.height + 6.0;
            }
            button.setFrameOrigin(NSPoint::new(x, y));
            button.setHidden(false);
        });
    }

    /// Find (tag 1), Find Next (2), Find Previous (3) in whatever is open.
    fn find(&self, tag: NSInteger, sender: Option<&AnyObject>) {
        let pdf = self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some());
        let feed = self.ivars().state.borrow().explore.visible;
        if pdf && !feed {
            match tag {
                2 => self.pdf_find_step(1),
                3 => self.pdf_find_step(-1),
                _ => self.open_pdf_find(),
            }
            return;
        }
        // Text (the reader, or the feed): the standard macOS find bar.
        let text = if feed { self.explore_ui().map(|e| e.text) } else { self.ui(|ui| ui.reader.clone()) };
        let Some(text) = text else { return };
        self.ui(|ui| ui.window.makeFirstResponder(Some(&text)));
        // The find bar reads the action from the sender's tag. A plain item
        // carries it: the finder declines a sender set up for another action.
        let _ = sender;
        let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm()), &ns("Find"), None, &ns("")) };
        item.setTag(tag);
        let _: () = unsafe { msg_send![&*text, performTextFinderAction: &*item] };
    }

    /// Lays out the middle column: the reader bar (viewing someone) and the
    /// PDF find bar stack at the top; the reader or PDF fills the rest.
    fn layout_middle(&self) {
        self.ui(|ui| {
            let Some(middle) = (unsafe { ui.pdf_view.superview() }) else { return };
            let b = middle.bounds();
            let mut top = b.size.height;
            if !ui.reader_bar.bar.isHidden() {
                top -= READER_BAR_HEIGHT;
                ui.reader_bar.bar.setFrame(rect(0.0, top, b.size.width, READER_BAR_HEIGHT));
            }
            if !ui.pdf_find.bar.isHidden() {
                top -= FIND_BAR_HEIGHT;
                ui.pdf_find.bar.setFrame(rect(0.0, top, b.size.width, FIND_BAR_HEIGHT));
            }
            let content = rect(0.0, 0.0, b.size.width, top.max(0.0));
            ui.pdf_view.setFrame(content);
            ui.pdf_tint.set_frame(content);
            if let Some(scroll) = ui.reader.enclosingScrollView() {
                scroll.setFrame(content);
            }
        });
    }

    fn open_pdf_find(&self) {
        self.ui(|ui| ui.pdf_find.bar.setHidden(false));
        self.layout_middle();
        self.ui(|ui| {
            ui.window.makeFirstResponder(Some(&ui.pdf_find.field));
            if let Some(editor) = ui.pdf_find.field.currentEditor() {
                unsafe { editor.selectAll(None) };
            }
        });
    }

    /// Hides the PDF find bar and clears its matches.
    fn close_pdf_find(&self) {
        let had = self.ivars().state.borrow_mut().current.as_mut().and_then(|c| c.pdf_find.take()).is_some();
        self.ui(|ui| {
            if !ui.pdf_find.bar.isHidden() {
                ui.pdf_find.bar.setHidden(true);
                ui.window.makeFirstResponder(Some(&ui.pdf_view));
            }
        });
        self.layout_middle();
        if had {
            self.apply_pdf_highlights(false);
        }
    }

    /// Searches the PDF for the find field's text (Return again = next match).
    fn pdf_find_search(&self) {
        let Some(query) = self.ui(|ui| ui.pdf_find.field.stringValue().to_string()) else { return };
        let query = query.trim().to_string();
        let same = self.ivars().state.borrow().current.as_ref().and_then(|c| c.pdf_find.as_ref()).is_some_and(|(q, _, _)| *q == query);
        if same && !query.is_empty() {
            self.pdf_find_step(1);
            return;
        }
        let pdf = self.ivars().state.borrow().current.as_ref().and_then(|c| c.pdf.clone());
        let Some(pdf) = pdf else { return };
        let matches: Vec<Retained<objc2_pdf_kit::PDFSelection>> = if query.is_empty() {
            Vec::new()
        } else {
            let options = objc2_foundation::NSStringCompareOptions::CaseInsensitiveSearch | objc2_foundation::NSStringCompareOptions::DiacriticInsensitiveSearch;
            unsafe { pdf.doc.findString_withOptions(&ns(&query), options) }.to_vec()
        };
        if let Some(cur) = self.ivars().state.borrow_mut().current.as_mut() {
            cur.pdf_find = (!query.is_empty()).then(|| (query.clone(), matches, 0));
        }
        self.show_pdf_match();
    }

    /// Moves to the next (`1`) or previous (`-1`) match, wrapping.
    fn pdf_find_step(&self, delta: isize) {
        let has = {
            let mut state = self.ivars().state.borrow_mut();
            match state.current.as_mut().and_then(|c| c.pdf_find.as_mut()) {
                Some((_, m, i)) if !m.is_empty() => {
                    *i = (*i as isize + delta).rem_euclid(m.len() as isize) as usize;
                    true
                }
                _ => false,
            }
        };
        if has {
            self.show_pdf_match();
        } else {
            self.open_pdf_find();
        }
    }

    /// Shows the find count, tints the matches and scrolls to the current one.
    fn show_pdf_match(&self) {
        let (label, current) = {
            let state = self.ivars().state.borrow();
            match state.current.as_ref().and_then(|c| c.pdf_find.as_ref()) {
                None => (String::new(), None),
                Some((_, m, _)) if m.is_empty() => ("Not found".to_string(), None),
                Some((_, m, i)) => (format!("{} of {}", i + 1, m.len()), Some(m[*i].clone())),
            }
        };
        self.ui(|ui| {
            ui.pdf_find.count.setStringValue(&ns(&label));
            ui.pdf_find.nav.setEnabled(current.is_some());
        });
        self.apply_pdf_highlights(false);
        if let Some(sel) = current {
            self.ui(|ui| unsafe { ui.pdf_view.goToSelection(&sel) });
        }
    }

    /// The Highlight button over a PDF selection, above its first line. It
    /// sits on the PDF view itself (the pages' own view is scaled with the
    /// zoom, which would scale the button too) and is moved as the pages
    /// scroll or zoom.
    fn place_pdf_highlight_button(&self, show: bool) {
        self.ui(|ui| unsafe {
            let button = &ui.highlight_button;
            // On the pane, above the PDF's tint (inside the PDF view it would
            // be tinted — inverted in dark mode — with the pages).
            let Some(pane) = ui.pdf_view.superview() else { return };
            let view: &NSView = &pane;
            let is_top = view.subviews().lastObject().is_some_and(|v| std::ptr::eq(&*v, &***button as &NSView));
            if !button.superview().is_some_and(|s| std::ptr::eq(&*s, view)) || !is_top {
                button.removeFromSuperview();
                view.addSubview(button);
            }
            let sel = ui.pdf_view.currentSelection();
            let (true, Some(sel)) = (show, sel) else {
                button.setHidden(true);
                return;
            };
            let lines = sel.selectionsByLine();
            let (Some(line), Some(page)) = (lines.firstObject(), sel.pages().firstObject()) else { return };
            let in_pdf = ui.pdf_view.convertRect_fromPage(line.boundsForPage(&page), &page);
            let r = view.convertRect_fromView(in_pdf, Some(&ui.pdf_view));
            let size = button.frame().size;
            let pdf_frame = ui.pdf_view.frame();
            let bounds = view.bounds();
            // Above the line (below it if there's no room), kept inside the view.
            let (above, below) = if view.isFlipped() {
                (r.origin.y - size.height - 6.0, r.origin.y + r.size.height + 6.0)
            } else {
                (r.origin.y + r.size.height + 6.0, r.origin.y - size.height - 6.0)
            };
            // Within the PDF's part of the pane (not over the bars above it).
            let fits = |y: f64| y >= pdf_frame.origin.y && y + size.height <= pdf_frame.origin.y + pdf_frame.size.height;
            let _ = bounds;
            let y = if fits(above) { above } else { below };
            let x = r.origin.x.clamp(4.0, (bounds.size.width - size.width - 4.0).max(4.0));
            // Scrolled out of sight: hide until it's back.
            button.setHidden(!fits(y));
            button.setFrameOrigin(NSPoint::new(x, y));
        });
    }

    /// Follow the PDF's scrolling and zooming with the Highlight button.
    fn watch_pdf_scrolling(&self) {
        let clip = self.ui(|ui| unsafe { ui.pdf_view.documentView() }.and_then(|d| d.enclosingScrollView()).map(|s| s.contentView())).flatten();
        let Some(clip) = clip else { return };
        clip.setPostsBoundsChangedNotifications(true);
        unsafe {
            let center = NSNotificationCenter::defaultCenter();
            center.removeObserver_name_object(self, Some(objc2_app_kit::NSViewBoundsDidChangeNotification), Some(&clip));
            center.addObserver_selector_name_object(self, sel!(pdfScrolled:), Some(objc2_app_kit::NSViewBoundsDidChangeNotification), Some(&clip));
        }
    }

    /// Publishes the selection as a highlight (kind 9802). Shown immediately;
    /// removed again if no relay accepts it.
    fn create_highlight(&self, ask_comment: bool) {
        let Some((text, context)) = self.selection_to_highlight() else { return };
        let (session, target, author, gen) = {
            let state = self.ivars().state.borrow();
            let Some(cur) = state.current.as_ref() else { return };
            let Some(target) = cur.highlight_target.clone() else { return };
            (state.session.clone(), target, cur.source_author.clone(), state.gen)
        };
        let Some(session) = session else { return };
        if !session.can_sign() {
            alert(mtm(), "Sign in to highlight", "This session is read-only. Sign in with your key to publish highlights.");
            return;
        }
        let comment = if ask_comment {
            match prompt_comment(mtm(), &text) {
                Some(c) => Some(c),
                None => return,
            }
        } else {
            None
        };
        let now = boris_nostr::now();
        let (t_text, t_target, t_author, t_context, t_comment, t_hint) =
            (text.clone(), target.clone(), author.clone(), context.clone(), comment.clone(), self.ivars().state.borrow().current.as_ref().and_then(|c| c.item.relay_hint.clone()));
        let pending = format!("pending-{now}-{}", text.len());
        let placeholder = Highlight {
            event_id: pending.clone(),
            pubkey: session.public_key().to_hex(),
            created_at: now,
            text,
            context,
            comment,
            source: match &target {
                ItemTarget::Web { url } => boris_core::events::HighlightSource::Url(url.clone()),
                ItemTarget::Article { coordinate } => boris_core::events::HighlightSource::Address(coordinate.clone()),
                ItemTarget::Event { id } => boris_core::events::HighlightSource::Event(id.clone()),
            },
            authors: author.into_iter().collect(),
            source_hint: None,
        };
        if let Some(cur) = self.ivars().state.borrow_mut().current.as_mut() {
            cur.highlights.get_or_insert_with(Vec::new).push(placeholder);
            cur.focused = Some(pending.clone());
        }
        self.start_focus_fade();
        self.ui(|ui| {
            if ui.pdf_view.isHidden() {
                let end = ui.reader.selectedRange();
                ui.reader.setSelectedRange(NSRange::new(end.location + end.length, 0));
            } else {
                unsafe { ui.pdf_view.clearSelection() };
            }
            ui.highlight_button.setHidden(true);
        });
        self.set_status("Publishing highlight\u{2026}");
        spawn(async move {
            // Relay hints: where the source can be found (its hint, else its
            // author's write relay) and where its author publishes.
            let author_hint = match &t_author {
                Some(a) => session.hint_for_author(a).await,
                None => None,
            };
            let source_hint = match &t_target {
                ItemTarget::Web { .. } => None,
                _ => t_hint.or_else(|| author_hint.clone()),
            };
            let template = boris_core::events::highlight_template(
                &t_text,
                &t_target,
                t_author.as_deref(),
                t_context.as_deref(),
                t_comment.as_deref(),
                now,
                source_hint.as_deref(),
                author_hint.as_deref(),
            );
            let result = session.publish_highlight(template).await.map_err(|e| e.to_string());
            post(Msg::HighlightPublished { gen, pending, result });
        });
    }

    fn on_highlight_published(&self, gen: u64, pending: String, result: Result<Highlight, String>) {
        {
            let mut state = self.ivars().state.borrow_mut();
            if state.gen == gen {
                if let Some(cur) = state.current.as_mut() {
                    if let Some(list) = cur.highlights.as_mut() {
                        match &result {
                            // Swap the placeholder for the published event.
                            Ok(h) => {
                                if let Some(p) = list.iter_mut().find(|x| x.event_id == pending) {
                                    *p = h.clone();
                                }
                            }
                            Err(_) => list.retain(|x| x.event_id != pending),
                        }
                    }
                    if cur.focused.as_deref() == Some(pending.as_str()) {
                        cur.focused = result.as_ref().ok().map(|h| h.event_id.clone());
                    }
                }
            }
        }
        match result {
            Ok(_) => {
                self.set_status("Highlight published");
                self.apply_highlights();
            }
            Err(e) => {
                self.set_status("Highlight not published");
                // Redraw without the placeholder's colour.
                if self.ivars().state.borrow().gen == gen {
                    self.rerender(false);
                }
                alert(mtm(), "Couldn't publish the highlight", &e);
            }
        }
    }

    /// Highlights that are placed in the text, in reading order (indices into
    /// the current highlight list).
    fn ordered_highlights(&self) -> Vec<usize> {
        let state = self.ivars().state.borrow();
        let Some(cur) = state.current.as_ref() else { return Vec::new() };
        let me = state.session.as_ref().map(|s| s.public_key().to_hex());
        let show = state.highlight_show;
        let listed = |i: usize| {
            cur.highlights.as_ref().and_then(|hs| hs.get(i)).is_some_and(|h| show.lists(me.as_deref() == Some(h.pubkey.as_str())))
        };
        let mut order: Vec<(usize, usize)> =
            cur.anchors.iter().enumerate().filter(|(i, _)| listed(*i)).filter_map(|(i, a)| a.map(|r| (r.location, i))).collect();
        order.sort();
        order.into_iter().map(|(_, i)| i).collect()
    }

    /// Next/previous highlight in reading order (wrapping), like Find's ‹ ›.
    /// With nothing focused, starts from the first (or last).
    fn step_highlight(&self, delta: isize) {
        let order = self.ordered_highlights();
        if order.is_empty() {
            return;
        }
        let focused_pos = {
            let state = self.ivars().state.borrow();
            let cur = state.current.as_ref();
            let focused = cur.and_then(|c| c.focused.clone());
            focused.and_then(|id| {
                let hs = cur?.highlights.as_ref()?;
                order.iter().position(|&i| hs.get(i).is_some_and(|h| h.event_id == id))
            })
        };
        let n = order.len() as isize;
        let next = match focused_pos {
            Some(p) => (p as isize + delta).rem_euclid(n),
            None if delta >= 0 => 0,
            None => n - 1,
        };
        self.reveal_highlight(order[next as usize]);
    }

    /// "3 of 7" while one is focused; "7 highlights" otherwise.
    fn update_highlight_count(&self) {
        let order = self.ordered_highlights();
        let focused_pos = {
            let state = self.ivars().state.borrow();
            let cur = state.current.as_ref();
            cur.and_then(|c| c.focused.clone()).and_then(|id| {
                let hs = cur?.highlights.as_ref()?;
                order.iter().position(|&i| hs.get(i).is_some_and(|h| h.event_id == id))
            })
        };
        let text = match (order.len(), focused_pos) {
            (0, _) => String::new(),
            (n, Some(p)) => format!("{} of {n}", p + 1),
            (1, None) => "1 highlight".into(),
            (n, None) => format!("{n} highlights"),
        };
        let enabled = !order.is_empty();
        self.ui(|ui| {
            ui.hl_count.setStringValue(&ns(&text));
            ui.hl_nav.setEnabled(enabled);
        });
    }

    /// Switches which highlights are tinted (and listed); remembered.
    fn set_highlight_show(&self, show: HighlightShow) {
        self.ivars().state.borrow_mut().highlight_show = show;
        show.save();
        self.ui(|ui| {
            ui.hl_toggle_item.setImage(show.icon().as_deref());
            ui.hl_toggle_item.setToolTip(Some(&ns(&show.tooltip())));
        });
        self.mark_highlight_menus();
        self.apply_highlights();
        self.set_status(&format!("Highlights: {}", show.title().to_lowercase()));
    }

    /// Ticks the current mode in the toolbar menu and View → Highlights.
    fn mark_highlight_menus(&self) {
        let show = self.ivars().state.borrow().highlight_show;
        self.ui(|ui| {
            if let Some(item) = ui.hl_toggle_item.downcast_ref::<objc2_app_kit::NSMenuToolbarItem>() {
                mark_highlight_show(&item.menu(), show);
            }
        });
        let main = NSApplication::sharedApplication(mtm()).mainMenu();
        if let Some(view) = main.and_then(|m| m.itemWithTitle(&ns("View"))).and_then(|i| i.submenu()) {
            if let Some(sub) = view.itemWithTitle(&ns("Highlights")).and_then(|i| i.submenu()) {
                mark_highlight_show(&sub, show);
            }
        }
    }

    /// Scrolls to an in-document target (e.g. a footnote) and flashes its line.
    fn jump_to_anchor(&self, id: &str) {
        let target = {
            let state = self.ivars().state.borrow();
            let Some(r) = state.current.as_ref().and_then(|c| c.rendered.as_ref()) else { return };
            let Some(at) = r.layout.anchor_offset(id) else { return };
            // Flash the start of the target's paragraph (up to its first line or so).
            let block_end = r.layout.blocks.iter().find(|b| b.range.start <= at && at <= b.range.end).map(|b| b.range.end).unwrap_or(at);
            let end = r.layout.text[at..block_end].char_indices().nth(80).map(|(i, _)| at + i).unwrap_or(block_end);
            let u = r.layout.utf16_range(at..end);
            NSRange::new(r.header_utf16 + u.start, u.end - u.start)
        };
        self.ui(|ui| {
            // Scroll a little past the target so it isn't pinned to the edge.
            ui.reader.scrollRangeToVisible(NSRange::new(target.location, target.length.max(1)));
            ui.reader.showFindIndicatorForRange(target);
        });
    }

    /// Shows the focused highlight at full strength for [`FOCUS_HOLD`], then
    /// fades it back to soft over [`FOCUS_FADE`].
    fn start_focus_fade(&self) {
        let (gen, token) = {
            let mut state = self.ivars().state.borrow_mut();
            let gen = state.gen;
            let Some(cur) = state.current.as_mut() else { return };
            cur.focus_strength = 1.0;
            cur.fade_token += 1;
            (gen, cur.fade_token)
        };
        self.apply_highlights();
        spawn(async move {
            tokio::time::sleep(FOCUS_HOLD).await;
            let steps = (FOCUS_FADE.as_millis() / FADE_STEP.as_millis()).max(1) as u32;
            for step in 1..=steps {
                tokio::time::sleep(FADE_STEP).await;
                let t = step as f64 / steps as f64;
                // Ease-out: quick at first, gentle at the end.
                let strength = (1.0 - t).powi(2);
                post(Msg::Fade { gen, token, strength });
            }
        });
    }

    fn on_fade(&self, gen: u64, token: u64, strength: f64) {
        let target = {
            let mut state = self.ivars().state.borrow_mut();
            if state.gen != gen {
                return;
            }
            let show = state.highlight_show;
            let circle = state.explore.circle.clone();
            let me = state.session.as_ref().map(|s| s.public_key().to_hex());
            let Some(cur) = state.current.as_mut() else { return };
            if cur.fade_token != token {
                return;
            }
            cur.focus_strength = strength;
            let Some(id) = cur.focused.clone() else { return };
            let found = cur.highlights.as_ref().and_then(|hs| hs.iter().position(|h| h.event_id == id));
            let Some(i) = found else { return };
            let author = cur.highlights.as_ref().map(|hs| hs[i].pubkey.clone()).unwrap_or_default();
            let mine = me.as_deref() == Some(author.as_str());
            let level = level_of(&author, me.as_deref(), &circle);
            let range = cur.anchors.get(i).copied().flatten();
            if strength <= 0.0 {
                cur.focused = None; // done: the column's quote returns to normal too
            }
            range.map(|r| (r, level, show.tints(mine)))
        };
        if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some()) {
            self.apply_pdf_highlights(strength <= 0.0);
            return;
        }
        if strength <= 0.0 {
            self.apply_highlights();
            return;
        }
        // Repaint only the fading passage.
        if let Some((range, level, visible)) = target {
            self.ui(|ui| {
                if let Some(storage) = unsafe { ui.reader.textStorage() } {
                    if range.location + range.length <= storage.length() {
                        render::apply_highlight(&storage, range, level, strength, visible);
                    }
                }
            });
        }
    }

    /// Focuses highlight `i` and scrolls to it; it then fades back to soft.
    fn reveal_highlight(&self, i: usize) {
        let (range, pdf_sel) = {
            let mut state = self.ivars().state.borrow_mut();
            let Some(cur) = state.current.as_mut() else { return };
            cur.focused = cur.highlights.as_ref().and_then(|h| h.get(i)).map(|h| h.event_id.clone());
            (cur.anchors.get(i).copied().flatten(), cur.pdf.as_ref().and_then(|_| cur.pdf_selections.get(i).cloned().flatten()))
        };
        self.start_focus_fade();
        if let Some(sel) = pdf_sel {
            self.ui(|ui| unsafe { ui.pdf_view.goToSelection(&sel) });
            return;
        }
        if let Some(r) = range {
            self.ui(|ui| {
                ui.reader.scrollRangeToVisible(r);
                ui.reader.showFindIndicatorForRange(r);
            });
        }
    }

    fn show_message(&self, title: &str, body: &str) {
        self.clear_audio_cards();
        if let Some(cur) = self.ivars().state.borrow_mut().current.as_mut() {
            cur.pdf = None;
            cur.pdf_selections.clear();
        }
        if !self.ivars().state.borrow().explore.visible {
            self.show_pdf_pane(false);
        }
        let doc = Document {
            meta: boris_core::Meta { title: title.to_string(), ..Default::default() },
            blocks: vec![boris_core::Block::Paragraph(vec![boris_core::Span::plain(body)])],
        };
        let scale = self.ivars().state.borrow().scale;
        let rendered = render::render(mtm(), &doc, scale);
        // Drop the "min read" meta line for messages.
        let meta_start = boris_core::document::utf16_len(title) + 1;
        let meta_len = rendered.header_utf16 - meta_start;
        rendered.string.replaceCharactersInRange_withString(NSRange::new(meta_start, meta_len), &ns(""));
        self.ui(|ui| {
            if let Some(storage) = unsafe { ui.reader.textStorage() } {
                storage.setAttributedString(&rendered.string);
            }
        });
        self.center_column();
    }

    fn show_panel(&self, highlights: &[Highlight], anchors: &[Option<NSRange>]) {
        self.update_highlight_count();
        let text = NSMutableAttributedString::new();
        let show = self.ivars().state.borrow().highlight_show;
        let me_hex = self.ivars().state.borrow().session.as_ref().map(|s| s.public_key().to_hex());
        let is_listed = |h: &Highlight| show.lists(me_hex.as_deref() == Some(h.pubkey.as_str()));
        let listed = highlights.iter().filter(|h| is_listed(h)).count();
        let heading = match (highlights.len(), show) {
            (0, _) => "No highlights yet".to_string(),
            (n, HighlightShow::Mine) => format!("{listed} of {n} highlights \u{00B7} yours"),
            (n, HighlightShow::Following) => format!("{listed} of {n} highlights \u{00B7} people you follow"),
            (n, _) => format!("{n} highlights"),
        };
        append(&text, &format!("{heading}\n\n"), &NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightSemibold }), &NSColor::secondaryLabelColor(), None);
        let me = self.ivars().state.borrow().session.as_ref().map(|s| s.public_key().to_hex());
        let focused = self.ivars().state.borrow().current.as_ref().and_then(|c| c.focused.clone());
        let mut order: Vec<usize> = (0..highlights.len()).collect();
        // In reading order where anchored; unanchored last.
        order.sort_by_key(|&i| anchors.get(i).copied().flatten().map(|r| r.location).unwrap_or(usize::MAX));
        for i in order {
            let h = &highlights[i];
            if !is_listed(h) {
                continue;
            }
            let mine = me.as_deref() == Some(h.pubkey.as_str());
            // Whitespace tidied for display (older highlights may carry doubled spaces).
            let quote = format!("\u{201C}{}\u{201D}\n", h.text.split_whitespace().collect::<Vec<_>>().join(" "));
            let link = anchors.get(i).copied().flatten().map(|_| format!("boris-highlight:{i}"));
            let circle = self.ivars().state.borrow().explore.circle.clone();
            let level = level_of(&h.pubkey, me.as_deref(), &circle).color();
            append(&text, "\u{258D} ", &NSFont::systemFontOfSize(14.0), &level, None);
            let quote_color = if focused.as_deref() == Some(h.event_id.as_str()) { NSColor::labelColor() } else { NSColor::secondaryLabelColor() };
            append(&text, &quote, &render::body_font(14.0), &quote_color, link.as_deref());
            let date = chrono::DateTime::from_timestamp(h.created_at, 0).map(|d| d.format("%b %-d, %Y").to_string()).unwrap_or_default();
            let note = if link.is_none() { " · not found in this version" } else { "" };
            if mine {
                append(&text, "You", &NSFont::systemFontOfSize(11.0), &NSColor::tertiaryLabelColor(), None);
            } else {
                // Their name (or npub) opens their profile.
                let name = self.ivars().state.borrow().explore.names.get(&h.pubkey).cloned();
                let name = name.unwrap_or_else(|| boris_nostr::parse_public_key(&h.pubkey).map(|pk| short_npub(&pk)).unwrap_or_default());
                append(&text, &name, &NSFont::systemFontOfSize(11.0), &NSColor::secondaryLabelColor(), Some(&format!("boris-person:{}", h.pubkey)));
                if self.ivars().state.borrow().explore.circle.contains(&h.pubkey) {
                    append(&text, " (following)", &NSFont::systemFontOfSize(11.0), &NSColor::tertiaryLabelColor(), None);
                }
            }
            let mut meta = format!(" · {date}{note}\n");
            if let Some(c) = &h.comment {
                meta.push_str(&format!("{c}\n"));
            }
            meta.push('\n');
            append(&text, &meta, &NSFont::systemFontOfSize(11.0), &NSColor::tertiaryLabelColor(), None);
        }
        self.ui(|ui| {
            if let Some(storage) = unsafe { ui.panel.textStorage() } {
                storage.setAttributedString(&text);
            }
        });
    }

    fn column_width(&self) -> f64 {
        self.ui(|ui| ui.reader.frame().size.width - 2.0 * ui.reader.textContainerInset().width).unwrap_or(COLUMN_WIDTH)
    }

    /// Keeps the text in a centred column of at most COLUMN_WIDTH points.
    fn center_column(&self) {
        let scale = self.ivars().state.borrow().scale;
        self.ui(|ui| {
            let width = ui.reader.frame().size.width;
            let column = COLUMN_WIDTH * scale.max(1.0);
            let inset = ((width - column) / 2.0).max(28.0);
            let current = ui.reader.textContainerInset();
            if (current.width - inset).abs() > 0.5 {
                ui.reader.setTextContainerInset(NSSize::new(inset, READER_VERTICAL_INSET));
            }
        });
        let feed = self.ivars().state.borrow().explore_ui.as_ref().map(|e| e.text.clone());
        if let Some(text) = feed {
            let width = text.enclosingScrollView().map(|s| s.frame().size.width).unwrap_or(text.frame().size.width);
            let inset = ((width - COLUMN_WIDTH) / 2.0).max(28.0);
            if (text.textContainerInset().width - inset).abs() > 0.5 {
                text.setTextContainerInset(NSSize::new(inset, 20.0));
            }
        }
        self.layout_audio_cards();
    }

    fn zoom(&self, delta: f64) {
        if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some()) {
            self.ui(|ui| unsafe {
                ui.pdf_view.setAutoScales(false);
                ui.pdf_view.setScaleFactor((ui.pdf_view.scaleFactor() * (1.0 + delta)).clamp(0.25, 5.0));
            });
            return;
        }
        {
            let mut state = self.ivars().state.borrow_mut();
            state.scale = (state.scale + delta).clamp(0.7, 1.8);
        }
        self.rerender(false);
    }

    // -----------------------------------------------------------------------
    // Saving & managing links
    // -----------------------------------------------------------------------

    fn save_link(&self) {
        let Some(url) = self.ui(|ui| ui.field.stringValue().to_string().trim().to_string()) else { return };
        if url.is_empty() {
            return;
        }
        // An npub, nprofile or NIP-05 address: open that profile instead.
        if self.open_profile_input(&url, false) {
            self.ui(|ui| ui.field.setStringValue(&ns("")));
            return;
        }
        let url = if url.contains("://") { url } else { format!("https://{url}") };
        if web_bookmark_identifier(&url).is_err() {
            alert(mtm(), "That isn't a link", "Paste a full web address, like https://example.com/article.");
            return;
        }
        let (session, reader) = {
            let state = self.ivars().state.borrow();
            (state.session.clone(), state.reader.clone())
        };
        let Some(session) = session else {
            self.set_status("Still connecting — try again in a moment");
            return;
        };
        self.set_status("Saving…");
        spawn(async move {
            // Look up the page title so the list reads well (best effort).
            let doc = tokio::time::timeout(Duration::from_secs(10), reader.read_url(&url)).await.ok().and_then(Result::ok);
            let title = doc.as_ref().map(|d| d.meta.title.clone()).filter(|t| !t.is_empty() && t != &url);
            let description = doc.as_ref().and_then(|d| d.meta.summary.clone());
            let result = session
                .save_web_bookmark(&url, title.as_deref(), description.as_deref(), &[])
                .await
                .map(|b| ReadingItem {
                    target: ItemTarget::Web { url: b.url.clone() },
                    title: b.title.clone(),
                    description: Some(b.description.clone()).filter(|d| !d.is_empty()),
                    tags: b.tags.clone(),
                    saved_at: b.created_at,
                    web_bookmark: Some(b),
                    relay_hint: None,
                    missing: false,
                    position: 0,
                    author: None,
                    event_kind: None,
                    archived: false,
                    archive_reactions: vec![],
                })
                .map_err(|e| e.to_string());
            post(Msg::Saved(result));
        });
    }

    /// True (and says so) while viewing someone else's list.
    fn read_only_list(&self) -> bool {
        let name = self.ivars().state.borrow().viewing.as_ref().map(|v| v.name.clone());
        if let Some(name) = name {
            self.set_status(&format!("This is {name}'s list \u{2014} it's read-only"));
            return true;
        }
        false
    }

    fn refresh(&self) {
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        // Viewing someone: refresh theirs.
        let viewing = self.ivars().state.borrow().viewing.as_ref().and_then(|v| boris_nostr::parse_public_key(&v.pubkey));
        if let Some(pk) = viewing {
            let gen = self.ivars().state.borrow().profile_gen;
            self.set_status("Refreshing\u{2026}");
            spawn(load_profile(session.view_of(pk), gen));
            return;
        }
        self.set_status("Refreshing…");
        let Some(feed) = self.ivars().state.borrow().feed.clone() else { return };
        spawn(async move {
            sync_list(&session, &feed).await;
        });
    }

    fn selected_item(&self) -> Option<ReadingItem> {
        let row = self.ui(|ui| ui.table.selectedRow())?;
        self.ivars().state.borrow().at(usize::try_from(row).ok()?).cloned()
    }

    fn delete_selected(&self) {
        if let Some(item) = self.selected_item() {
            self.delete_item(item);
        }
    }

    /// The row a context menu is for (the clicked row), else the selected one.
    fn context_item(&self) -> Option<ReadingItem> {
        let row = self.ui(|ui| {
            let clicked = ui.table.clickedRow();
            if clicked >= 0 { clicked } else { ui.table.selectedRow() }
        })?;
        self.ivars().state.borrow().at(usize::try_from(row).ok()?).cloned()
    }

    /// Takes an item out of the visible list right away; if it was open, the
    /// next item opens. Returns the row it was on.
    fn take_out_of_view(&self, key: &str, mutate: impl FnOnce(&mut State)) {
        let (row, was_current) = {
            let state = self.ivars().state.borrow();
            (state.row_of(key), state.current.as_ref().is_some_and(|c| c.item.key() == key))
        };
        {
            let mut state = self.ivars().state.borrow_mut();
            mutate(&mut state);
            state.rebuild_view();
        }
        let len = self.ivars().state.borrow().view.len();
        self.ui(|ui| ui.table.reloadData());
        if was_current && len > 0 {
            let next = row.unwrap_or(0).min(len - 1);
            self.ui(|ui| ui.table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(next), false));
        }
        self.update_filter_tooltips();
    }

    /// Deletes immediately (no dialog); ⌘Z puts it back.
    fn delete_item(&self, item: ReadingItem) {
        if self.read_only_list() {
            return;
        }
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        if !session.can_sign() {
            alert(mtm(), "Sign in to delete", "This session is read-only.");
            return;
        }
        let key = item.key();
        self.take_out_of_view(&key, |s| s.items.retain(|i| i.key() != key));
        self.set_status("Deleting\u{2026}");
        spawn(async move {
            let result = session.remove_item(&item).await.map_err(|e| e.to_string());
            post(Msg::Removed { item, result });
        });
    }

    fn on_removed(&self, item: ReadingItem, result: Result<boris_nostr::Removal, String>) {
        match result {
            Ok(removal) => {
                let title = item.display_title();
                let check = match &removal {
                    boris_nostr::Removal::WebBookmark { bookmark, .. } => Some(bookmark.event_id.clone()),
                    _ => None,
                };
                self.push_undo(UndoAction::Restore { item, removal }, "Delete");
                self.set_status(&format!("Deleted \u{201C}{title}\u{201D} \u{00B7} \u{2318}Z to undo"));
                // Deletion is a request: report what the relays actually did.
                if let (Some(id), Some(session)) = (check, self.ivars().state.borrow().session.clone()) {
                    spawn(async move {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        let (still, asked) = session.relays_still_holding(&id).await;
                        if asked > 0 {
                            post(Msg::Status(format!(
                                "Deleted \u{201C}{title}\u{201D} \u{00B7} {} of {asked} relays removed it",
                                asked - still
                            )));
                        }
                    });
                }
            }
            Err(e) => {
                // Put it back where it was.
                {
                    let mut state = self.ivars().state.borrow_mut();
                    state.items.push(item);
                    state.items.sort_by(|a, b| b.saved_at.cmp(&a.saved_at).then_with(|| b.position.cmp(&a.position)));
                    state.rebuild_view();
                }
                self.ui(|ui| ui.table.reloadData());
                self.set_status("Not deleted");
                alert(mtm(), "Couldn't delete", &e);
            }
        }
    }

    /// Archive ↔ reading list (⌃⌘A, or the row menu); ⌘Z flips it back.
    fn toggle_archive(&self, item: ReadingItem) {
        if self.read_only_list() {
            return;
        }
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        if !session.can_sign() {
            alert(mtm(), "Sign in to archive", "This session is read-only.");
            return;
        }
        let key = item.key();
        let archive = !item.archived;
        self.take_out_of_view(&key, |s| {
            if let Some(i) = s.items.iter_mut().find(|i| i.key() == key) {
                i.archived = archive;
            }
        });
        spawn(async move {
            let result = if archive { session.archive_item(&item).await.map(|_| ()) } else { session.unarchive_item(&item).await };
            post(Msg::Archived { item, archived: archive, result: result.map_err(|e| e.to_string()) });
        });
    }

    fn on_archived(&self, item: ReadingItem, archived: bool, result: Result<(), String>) {
        match result {
            Ok(()) => {
                let title = item.display_title();
                self.push_undo(UndoAction::Archive { item, was_archived: !archived }, if archived { "Archive" } else { "Unarchive" });
                let what = if archived { "Archived" } else { "Moved back to your reading list" };
                self.set_status(&format!("{what}: \u{201C}{title}\u{201D} \u{00B7} \u{2318}Z to undo"));
                // Pick up the reaction ids (needed to un-archive later).
                self.reload_local_list();
            }
            Err(e) => {
                let key = item.key();
                self.take_out_of_view(&key, |s| {
                    if let Some(i) = s.items.iter_mut().find(|i| i.key() == key) {
                        i.archived = !archived;
                    }
                });
                alert(mtm(), if archived { "Couldn't archive" } else { "Couldn't unarchive" }, &e);
            }
        }
    }

    /// Records an undoable change with the window's undo manager (Edit → Undo).
    fn push_undo(&self, action: UndoAction, name: &str) {
        self.ivars().state.borrow_mut().undo.push(action);
        self.ui(|ui| {
            if let Some(manager) = ui.window.undoManager() {
                unsafe { manager.registerUndoWithTarget_selector_object(self, sel!(undoLastChange:), None) };
                manager.setActionName(&ns(name));
            }
        });
    }

    fn undo_last_change(&self) {
        if self.read_only_list() {
            return;
        }
        let (action, session) = {
            let mut state = self.ivars().state.borrow_mut();
            (state.undo.pop(), state.session.clone())
        };
        let (Some(action), Some(session)) = (action, session) else { return };
        self.set_status("Undoing\u{2026}");
        spawn(async move {
            let result = match action {
                UndoAction::Restore { item, removal } => {
                    session.restore(&removal).await.map(|_| format!("Restored \u{201C}{}\u{201D}", item.display_title()))
                }
                UndoAction::Archive { item, was_archived } => {
                    // Undo archive = unarchive the *current* reactions (re-read from the store).
                    let current = session.reading_list_local().await.into_iter().find(|i| i.key() == item.key()).unwrap_or(item.clone());
                    let r = if was_archived { session.archive_item(&current).await.map(|_| ()) } else { session.unarchive_item(&current).await };
                    r.map(|_| format!("\u{201C}{}\u{201D} {}", item.display_title(), if was_archived { "archived again" } else { "back in your reading list" }))
                }
            };
            post(Msg::Restored(result.map_err(|e| e.to_string())));
        });
    }

    /// Re-reads the list from the store (after a change made here).
    fn reload_local_list(&self) {
        let Some(session) = self.ivars().state.borrow().session.clone() else { return };
        spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await; // nostrdb ingests asynchronously
            let list = session.reading_list_local().await;
            post(Msg::List(Ok(list)));
        });
    }

    fn open_original(&self) {
        let item = self.ivars().state.borrow().current.as_ref().map(|c| c.item.clone()).or_else(|| self.selected_item());
        let url = match item.map(|i| i.target) {
            Some(ItemTarget::Web { url }) => url,
            Some(ItemTarget::Article { coordinate }) => format!("https://read.withboris.com/a/{}", boris_nostr::naddr(&coordinate).unwrap_or(coordinate)),
            Some(ItemTarget::Event { id }) => format!("https://njump.me/{}", boris_nostr::nevent(&id).unwrap_or(id)),
            None => return,
        };
        if let Some(u) = NSURL::URLWithString(&ns(&url)) {
            NSWorkspace::sharedWorkspace().openURL(&u);
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Appearance (light / dark)
// ---------------------------------------------------------------------------

/// A focused highlight (clicked in the column, or just made) stays at full
/// strength this long, then fades back to soft over `FOCUS_FADE`.
const FOCUS_HOLD: Duration = Duration::from_secs(15);
const FOCUS_FADE: Duration = Duration::from_secs(10);
const FADE_STEP: Duration = Duration::from_millis(100);

/// Space above and below the text in the reader (points).
const READER_VERTICAL_INSET: f64 = 26.0;

const THEME_ITEM: &str = "BorisTheme";
const EXPLORE_ITEM: &str = "BorisExplore";

/// Toolbar button (next to the sidebar toggle) that shows the Explore feed.
fn explore_toolbar_item(target: &Controller) -> Retained<objc2_app_kit::NSToolbarItem> {
    let item = objc2_app_kit::NSToolbarItem::initWithItemIdentifier(objc2_app_kit::NSToolbarItem::alloc(mtm()), &ns(EXPLORE_ITEM));
    item.setLabel(&ns("Explore"));
    item.setToolTip(Some(&ns("Explore highlights (\u{21E7}\u{2318}E)")));
    // A little larger than the other toolbar symbols: it's the way home.
    let large = objc2_app_kit::NSImageSymbolConfiguration::configurationWithScale(objc2_app_kit::NSImageSymbolScale::Large);
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("figure.hiking"), Some(&ns("Explore highlights")))
        .and_then(|i| i.imageWithSymbolConfiguration(&large));
    item.setImage(image.as_deref());
    unsafe {
        item.setTarget(Some(target));
        item.setAction(Some(sel!(showExplore:)));
    }
    item
}
const HL_NAV_ITEM: &str = "BorisHighlightNav";
const HL_COUNT_ITEM: &str = "BorisHighlightCount";
const HL_TOGGLE_ITEM: &str = "BorisHighlightToggle";
const HIDDEN_KEY: &str = "BorisHighlightsHidden";
const SHOW_KEY: &str = "BorisHighlightsShow";
const FEED_SHOW_KEY: &str = "BorisFeedShow";
/// The feed re-syncs this often while it's on screen.
const FEED_RESYNC_SECS: i64 = 120;
/// Cards rendered at once (newest first).
const FEED_RENDER: usize = 400;

/// Explore: the highlight feed shown in the middle column.
#[derive(Default)]
struct Explore {
    highlights: Vec<Highlight>,
    names: std::collections::HashMap<String, String>,
    trust: boris_nostr::Trust,
    /// You and the people you follow (hex).
    circle: HashSet<String>,
    visible: bool,
    syncing: bool,
    /// The full (newest FEED_LIMIT) sync has run this launch.
    synced_once: bool,
    last_sync: i64,
    show: FeedShow,
    /// The feed shows the viewed person's highlights (see [`Viewing`]).
    person: bool,
}

/// Which levels the feed shows, and whether "Everyone" is limited to trusted authors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FeedShow {
    mine: bool,
    following: bool,
    everyone: bool,
    trusted: bool,
}

impl Default for FeedShow {
    fn default() -> Self {
        FeedShow { mine: true, following: true, everyone: true, trusted: true }
    }
}

impl FeedShow {
    fn saved() -> Self {
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        // Development: BORIS_DEV_FEED_SHOW=1111 (mine, following, everyone, trusted).
        let dev = std::env::var("BORIS_DEV_FEED_SHOW").ok();
        match dev.or_else(|| defaults.stringForKey(&ns(FEED_SHOW_KEY)).map(|s| s.to_string())) {
            Some(v) if v.len() == 4 => {
                let b: Vec<bool> = v.chars().map(|c| c == '1').collect();
                FeedShow { mine: b[0], following: b[1], everyone: b[2], trusted: b[3] }
            }
            _ => FeedShow::default(),
        }
    }

    fn save(self) {
        let v: String = [self.mine, self.following, self.everyone, self.trusted].iter().map(|&b| if b { '1' } else { '0' }).collect();
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        unsafe { defaults.setObject_forKey(Some(&ns(&v)), &ns(FEED_SHOW_KEY)) };
    }

    fn shows(self, level: render::Level) -> bool {
        match level {
            render::Level::Mine => self.mine,
            render::Level::Following => self.following,
            render::Level::Everyone => self.everyone,
        }
    }
}

/// The feed's views.
#[derive(Clone)]
struct ExploreUi {
    reader_scroll: Retained<NSScrollView>,
    feed: Retained<NSView>,
    text: Retained<NSTextView>,
    levels: Vec<LevelChip>,
    trusted: Retained<objc2_app_kit::NSSwitch>,
    trusted_label: Retained<NSTextField>,
    info: Retained<NSTextField>,
}

/// Whose highlight: yours, someone you follow, or anyone else.
fn level_of(pubkey: &str, me: Option<&str>, circle: &HashSet<String>) -> render::Level {
    if me == Some(pubkey) {
        render::Level::Mine
    } else if circle.contains(pubkey) {
        render::Level::Following
    } else {
        render::Level::Everyone
    }
}

/// Where a highlight is from, in a few words.
fn source_label(source: &boris_core::events::HighlightSource) -> String {
    use boris_core::events::HighlightSource;
    match source {
        HighlightSource::Url(u) => {
            let rest = u.split("://").nth(1).unwrap_or(u);
            rest.split(['/', '?', '#']).next().unwrap_or(rest).trim_start_matches("www.").to_string()
        }
        HighlightSource::Address(c) => {
            // The `d` tag is usually a readable slug ("the-beauty-of-ecash").
            let d = c.splitn(3, ':').nth(2).unwrap_or("");
            if d.contains('-') && d.len() > 3 {
                let words: String = d.replace('-', " ").chars().take(70).collect();
                format!("Article \u{00B7} {words}")
            } else {
                "Article".into()
            }
        }
        HighlightSource::Event(_) => "Note".into(),
        HighlightSource::Unknown => String::new(),
    }
}

fn item_for_source(source: &boris_core::events::HighlightSource) -> Option<ReadingItem> {
    use boris_core::events::HighlightSource;
    let target = match source {
        HighlightSource::Url(url) => ItemTarget::Web { url: url.clone() },
        HighlightSource::Address(c) => ItemTarget::Article { coordinate: c.clone() },
        HighlightSource::Event(id) => ItemTarget::Event { id: id.clone() },
        HighlightSource::Unknown => return None,
    };
    Some(ReadingItem {
        target,
        title: None,
        description: None,
        tags: vec![],
        saved_at: boris_nostr::now(),
        web_bookmark: None,
        relay_hint: None,
        missing: false,
        position: 0,
        author: None,
        event_kind: None,
        archived: false,
        archive_reactions: vec![],
    })
}

const FEED_LEVELS: [(render::Level, &str); 3] = [(render::Level::Mine, "Mine"), (render::Level::Following, "Following"), (render::Level::Everyone, "Everyone")];

/// One of the feed's level filters: a pill-shaped toggle.
#[derive(Clone)]
struct LevelChip {
    chip: Retained<objc2_app_kit::NSBox>,
    button: Retained<objc2_app_kit::NSButton>,
}

/// On: a pill tinted with the level's colour, solid dot, bright text.
/// Off: an outline only, hollow ring, dim text.
fn mark_feed_levels(chips: &[LevelChip], show: FeedShow) {
    for ((level, label), c) in FEED_LEVELS.into_iter().zip(chips) {
        let on = show.shows(level);
        let color = level.color();
        if on {
            c.chip.setFillColor(&color.colorWithAlphaComponent(0.22));
            c.chip.setBorderColor(&color.colorWithAlphaComponent(0.7));
        } else {
            c.chip.setFillColor(&NSColor::clearColor());
            c.chip.setBorderColor(&NSColor::separatorColor());
        }
        let image = if on { dot_image(&color, label, true) } else { dot_image(&NSColor::secondaryLabelColor(), label, false) };
        c.button.setImage(image.as_deref());
        let text_color = if on { NSColor::labelColor() } else { NSColor::tertiaryLabelColor() };
        let title = NSMutableAttributedString::new();
        append(&title, label, &NSFont::systemFontOfSize_weight(12.0, unsafe { objc2_app_kit::NSFontWeightMedium }), &text_color, None);
        c.button.setAttributedTitle(&title);
        c.button.setToolTip(Some(&ns(&format!("{label}: {}", if on { "shown \u{2014} click to hide" } else { "hidden \u{2014} click to show" }))));
    }
}

/// A small dot (filled) or ring (hollow), for the feed's level toggles.
fn dot_image(color: &NSColor, label: &str, filled: bool) -> Option<Retained<NSImage>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(if filled { "circle.fill" } else { "circle" }), Some(&ns(label)))?;
    let colors = objc2_foundation::NSArray::from_retained_slice(&[color.retain()]);
    let config = objc2_app_kit::NSImageSymbolConfiguration::configurationWithPaletteColors(&colors);
    let small = objc2_app_kit::NSImageSymbolConfiguration::configurationWithPointSize_weight(8.0, unsafe { objc2_app_kit::NSFontWeightRegular });
    image.imageWithSymbolConfiguration(&config.configurationByApplyingConfiguration(&small))
}

/// Which highlights are tinted in the text: everyone's, only yours (purple),
/// only people you follow (orange), or none. Mine/Following also narrow the
/// highlights column and ‹ › to that group; None keeps them all (a clean
/// page you can still step through).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HighlightShow {
    #[default]
    All,
    Mine,
    Following,
    None,
}

impl HighlightShow {
    const ALL: [HighlightShow; 4] = [HighlightShow::All, HighlightShow::Mine, HighlightShow::Following, HighlightShow::None];

    fn key(self) -> &'static str {
        match self {
            HighlightShow::All => "all",
            HighlightShow::Mine => "mine",
            HighlightShow::Following => "following",
            HighlightShow::None => "none",
        }
    }

    fn title(self) -> &'static str {
        match self {
            HighlightShow::All => "All Highlights",
            HighlightShow::Mine => "Only Mine",
            HighlightShow::Following => "Only People I Follow",
            HighlightShow::None => "No Highlights",
        }
    }

    fn tag(self) -> NSInteger {
        Self::ALL.iter().position(|&m| m == self).unwrap_or(0) as NSInteger
    }

    fn from_tag(tag: NSInteger) -> Self {
        Self::ALL.get(tag as usize).copied().unwrap_or_default()
    }

    /// Whether a highlight (yours or not) is tinted in the text.
    fn tints(self, mine: bool) -> bool {
        match self {
            HighlightShow::All => true,
            HighlightShow::Mine => mine,
            HighlightShow::Following => !mine,
            HighlightShow::None => false,
        }
    }

    /// Whether it's listed in the column and stepped through with ‹ ›.
    fn lists(self, mine: bool) -> bool {
        self == HighlightShow::None || self.tints(mine)
    }

    fn saved() -> Self {
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        if let Some(k) = defaults.stringForKey(&ns(SHOW_KEY)) {
            let k = k.to_string();
            return Self::ALL.into_iter().find(|m| m.key() == k).unwrap_or_default();
        }
        // Before the four modes: a plain hidden / shown switch.
        if defaults.boolForKey(&ns(HIDDEN_KEY)) { HighlightShow::None } else { HighlightShow::All }
    }

    fn save(self) {
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        unsafe { defaults.setObject_forKey(Some(&ns(self.key())), &ns(SHOW_KEY)) };
    }

    fn icon(self) -> Option<Retained<NSImage>> {
        let symbol = match self {
            HighlightShow::All => "eye",
            HighlightShow::Mine => "person",
            HighlightShow::Following => "person.2",
            HighlightShow::None => "eye.slash",
        };
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(self.title())))
    }

    fn tooltip(self) -> String {
        format!("Highlights: {} (\u{2303}\u{2318}H to cycle)", self.title().to_lowercase())
    }
}
const LAST_ITEM_KEY: &str = "BorisLastItem";
const FILTER_KEY: &str = "BorisFilter";
/// The filter row's last segment: the Archive.
const ARCHIVE_SEGMENT: NSInteger = 5;

/// Segment index for a filter: 0 = All, then Category::ALL order.
fn filter_segment(filter: Option<boris_core::events::Category>) -> NSInteger {
    match filter {
        None => 0,
        Some(c) => 1 + boris_core::events::Category::ALL.iter().position(|x| *x == c).unwrap_or(0) as NSInteger,
    }
}

fn segment_filter(segment: NSInteger) -> Option<boris_core::events::Category> {
    usize::try_from(segment).ok().and_then(|s| s.checked_sub(1)).and_then(|i| boris_core::events::Category::ALL.get(i).copied())
}
const THEME_DEFAULTS_KEY: &str = "BorisTheme";

/// Sidebar toggle on the left; appearance and highlights toggle on the right.
fn toolbar_identifiers() -> Retained<objc2_foundation::NSArray<NSString>> {
    let (theme, nav, count, toggle, explore) = (ns(THEME_ITEM), ns(HL_NAV_ITEM), ns(HL_COUNT_ITEM), ns(HL_TOGGLE_ITEM), ns(EXPLORE_ITEM));
    unsafe {
        objc2_foundation::NSArray::from_slice(&[
            objc2_app_kit::NSToolbarToggleSidebarItemIdentifier,
            &*explore,
            objc2_app_kit::NSToolbarFlexibleSpaceItemIdentifier,
            &*count,
            &*nav,
            &*toggle,
            &*theme,
            objc2_app_kit::NSToolbarToggleInspectorItemIdentifier,
        ])
    }
}

fn is_dark(mtm: MainThreadMarker) -> bool {
    // The appearance Boris set (if any) is current at once; the effective
    // one only catches up a moment after a switch.
    let app = NSApplication::sharedApplication(mtm);
    let appearance = app.appearance().unwrap_or_else(|| app.effectiveAppearance());
    let names = unsafe { objc2_foundation::NSArray::from_slice(&[objc2_app_kit::NSAppearanceNameAqua, objc2_app_kit::NSAppearanceNameDarkAqua]) };
    appearance
        .bestMatchFromAppearancesWithNames(&names)
        .is_some_and(|n| unsafe { &*n == objc2_app_kit::NSAppearanceNameDarkAqua })
}

fn apply_appearance(mtm: MainThreadMarker, dark: bool) {
    let name = unsafe { if dark { objc2_app_kit::NSAppearanceNameDarkAqua } else { objc2_app_kit::NSAppearanceNameAqua } };
    let appearance = objc2_app_kit::NSAppearance::appearanceNamed(name);
    NSApplication::sharedApplication(mtm).setAppearance(appearance.as_deref());
}

/// The saved choice, or `None` to follow the system.
fn saved_theme() -> Option<bool> {
    let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
    match defaults.stringForKey(&ns(THEME_DEFAULTS_KEY))?.to_string().as_str() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

/// The four highlight modes as a menu (toolbar and View menu share the shape).
fn highlight_show_menu(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    for mode in HighlightShow::ALL {
        let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(mode.title()), Some(sel!(setHighlightShow:)), &ns("")) };
        item.setTag(mode.tag());
        unsafe { item.setTarget(Some(target)) };
        menu.addItem(&item);
    }
    menu
}

/// Ticks the current mode in a menu built by [`highlight_show_menu`] (or any
/// menu holding those items).
fn mark_highlight_show(menu: &NSMenu, show: HighlightShow) {
    for item in menu.itemArray().iter() {
        if item.action() == Some(sel!(setHighlightShow:)) {
            let on = HighlightShow::from_tag(item.tag()) == show;
            item.setState(if on { objc2_app_kit::NSControlStateValueOn } else { objc2_app_kit::NSControlStateValueOff });
        }
    }
}

/// Icon shows what clicking switches *to*: a sun in dark mode, a moon in light.
fn theme_icon(dark: bool) -> Option<Retained<NSImage>> {
    let (symbol, label) = if dark { ("sun.max", "Switch to light mode") } else { ("moon", "Switch to dark mode") };
    NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(label)))
}

impl Controller {
    /// The reader's background: a very subtle paper texture for the current appearance.
    fn apply_paper(&self) {
        let color = crate::paper::background(is_dark(mtm()));
        self.ui(|ui| {
            ui.reader.setBackgroundColor(&color);
            if let Some(scroll) = ui.reader.enclosingScrollView() {
                scroll.setBackgroundColor(&color);
            }
            // The PDF pane is one white sheet (pages and the gaps between
            // them), tinted to the paper as a whole.
            unsafe {
                ui.pdf_view.setBackgroundColor(&NSColor::whiteColor());
                ui.pdf_view.enablePageShadows(false);
            }
            ui.pdf_tint.show(!ui.pdf_view.isHidden(), is_dark(mtm()));
        });
        // Highlight colours on a PDF depend on the tint.
        if self.ivars().state.borrow().current.as_ref().is_some_and(|c| c.pdf.is_some()) {
            self.apply_pdf_highlights(false);
        }
        let feed = self.ivars().state.borrow().explore_ui.as_ref().map(|e| e.text.clone());
        if let Some(text) = feed {
            text.setBackgroundColor(&color);
            if let Some(scroll) = text.enclosingScrollView() {
                scroll.setBackgroundColor(&color);
            }
        }
    }

    fn set_dark(&self, dark: bool) {
        let mtm = mtm();
        apply_appearance(mtm, dark);
        let defaults = objc2_foundation::NSUserDefaults::standardUserDefaults();
        unsafe { defaults.setObject_forKey(Some(&ns(if dark { "dark" } else { "light" })), &ns(THEME_DEFAULTS_KEY)) };
        self.ui(|ui| ui.theme_item.setImage(theme_icon(dark).as_deref()));
        self.apply_paper();
        let (chips, show) = {
            let state = self.ivars().state.borrow();
            (state.explore_ui.as_ref().map(|e| e.levels.clone()).unwrap_or_default(), state.explore.show)
        };
        mark_feed_levels(&chips, show);
        // Colours are dynamic system colours; redraw so everything picks them up.
        self.ui(|ui| {
            ui.reader.setNeedsDisplay(true);
            ui.table.reloadData();
        });
    }
}

pub(crate) fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn view_controller(mtm: MainThreadMarker, view: &NSView) -> Retained<NSViewController> {
    let vc = NSViewController::new(mtm);
    vc.setView(view);
    vc
}

/// Appends an SF Symbol drawn in `color` (as a text attachment), optionally a link.
fn append_symbol(text: &NSMutableAttributedString, symbol: &str, label: &str, size: f64, color: &NSColor, link: Option<&str>) {
    let Some(image) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(label))) else { return };
    let config = objc2_app_kit::NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { objc2_app_kit::NSFontWeightRegular })
        .configurationByApplyingConfiguration(&objc2_app_kit::NSImageSymbolConfiguration::configurationWithHierarchicalColor(color));
    let Some(image) = image.imageWithSymbolConfiguration(&config) else { return };
    let attachment = objc2_app_kit::NSTextAttachment::new();
    let sz = image.size();
    attachment.setImage(Some(&image));
    attachment.setBounds(NSRect::new(NSPoint::new(0.0, -2.0), sz));
    let start = text.length();
    text.appendAttributedString(&<NSAttributedString as objc2_app_kit::NSAttributedStringAttachmentConveniences>::attributedStringWithAttachment(&attachment));
    if let Some(l) = link {
        if let Some(url) = NSURL::URLWithString(&ns(l)) {
            unsafe { text.addAttribute_value_range(objc2_app_kit::NSLinkAttributeName, &url, NSRange::new(start, text.length() - start)) };
        }
    }
}

fn append(text: &NSMutableAttributedString, s: &str, font: &NSFont, color: &NSColor, link: Option<&str>) {
    let start = text.length();
    text.appendAttributedString(&NSAttributedString::from_nsstring(&ns(s)));
    let range = NSRange::new(start, text.length() - start);
    unsafe {
        text.addAttribute_value_range(objc2_app_kit::NSFontAttributeName, font, range);
        text.addAttribute_value_range(objc2_app_kit::NSForegroundColorAttributeName, color, range);
        if let Some(l) = link {
            if let Some(url) = NSURL::URLWithString(&ns(l)) {
                text.addAttribute_value_range(objc2_app_kit::NSLinkAttributeName, &url, NSRange::new(start, range.length.saturating_sub(1)));
            }
        }
    }
}

fn row_string(item: &ReadingItem) -> Retained<NSMutableAttributedString> {
    let text = NSMutableAttributedString::new();
    // Notes/articles whose content hasn't arrived yet: a placeholder, not "Note".
    let loading = item.title.is_none() && !item.missing && !matches!(item.target, ItemTarget::Web { .. });
    let (title, color) = if loading {
        ("Loading\u{2026}".to_string(), NSColor::quaternaryLabelColor())
    } else {
        (item.display_title(), NSColor::secondaryLabelColor())
    };
    append(&text, &format!("{title}\n"), &NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightMedium }), &color, None);
    // Each line truncates on its own: title, then source · age.
    let para = objc2_app_kit::NSMutableParagraphStyle::new();
    para.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    para.setParagraphSpacing(2.0);
    // Subheading: who wrote it and where it links, then when it was saved.
    let mut parts: Vec<String> = Vec::new();
    match &item.target {
        ItemTarget::Web { .. } => parts.extend(item.domain()),
        _ if item.missing => parts.push("Not found on your relays".into()),
        ItemTarget::Article { .. } => parts.extend(item.author.clone()),
        ItemTarget::Event { .. } => {
            parts.extend(item.author.clone());
            if let Some(link) = item.description.as_deref().and_then(|u| u.split("://").nth(1)) {
                parts.push(link.split('/').next().unwrap_or(link).trim_start_matches("www.").to_string());
            }
        }
    }
    parts.push(age(item.saved_at));
    append(&text, &parts.join(" \u{00B7} "), &NSFont::systemFontOfSize(11.0), &NSColor::tertiaryLabelColor(), None);
    unsafe {
        text.addAttribute_value_range(objc2_app_kit::NSParagraphStyleAttributeName, &para, NSRange::new(0, text.length()));
    }
    text
}

fn age(ts: i64) -> String {
    let d = boris_nostr::now() - ts;
    match d {
        _ if d < 3600 => "just now".into(),
        _ if d < 86_400 => format!("{}h ago", d / 3600),
        _ if d < 7 * 86_400 => format!("{}d ago", d / 86_400),
        _ => chrono::DateTime::from_timestamp(ts, 0).map(|t| t.format("%b %-d, %Y").to_string()).unwrap_or_default(),
    }
}

fn alert(mtm: MainThreadMarker, title: &str, body: &str) {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(body));
    a.runModal();
}

fn confirm(mtm: MainThreadMarker, title: &str, body: &str, action: &str) -> bool {
    let a = NSAlert::new(mtm);
    a.setAlertStyle(NSAlertStyle::Warning);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(body));
    a.addButtonWithTitle(&ns(action));
    a.addButtonWithTitle(&ns("Cancel"));
    a.runModal() == NSAlertFirstButtonReturn
}

/// The shareable link for an item (web URL, or a Nostr link for notes/articles).
fn item_link(item: &ReadingItem) -> String {
    match &item.target {
        ItemTarget::Web { url } => url.clone(),
        ItemTarget::Article { coordinate } => format!("https://read.withboris.com/a/{}", boris_nostr::naddr(coordinate).unwrap_or(coordinate.clone())),
        ItemTarget::Event { id } => format!("https://njump.me/{}", boris_nostr::nevent(id).unwrap_or(id.clone())),
    }
}

fn open_item_in_browser(item: &ReadingItem) {
    if let Some(u) = NSURL::URLWithString(&ns(&item_link(item))) {
        NSWorkspace::sharedWorkspace().openURL(&u);
    }
}

/// Asks for someone's npub, nprofile or NIP-05 address. `None` = cancelled.
fn prompt_profile(mtm: MainThreadMarker) -> Option<String> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns("View a profile"));
    a.setInformativeText(&ns("See someone's public reading list and highlights. Paste their npub, nprofile, or NIP-05 address (name@example.com)."));
    a.addButtonWithTitle(&ns("View"));
    a.addButtonWithTitle(&ns("Cancel"));
    let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0.0, 0.0, 360.0, 24.0));
    field.setPlaceholderString(Some(&ns("npub1… or name@example.com")));
    a.setAccessoryView(Some(&field));
    a.window().setInitialFirstResponder(Some(&field));
    (a.runModal() == NSAlertFirstButtonReturn).then(|| field.stringValue().to_string())
}

/// `name@example.com`: a NIP-05 address (not a URL, no spaces).
fn looks_like_nip05(s: &str) -> bool {
    let Some((name, domain)) = s.split_once('@') else { return false };
    !s.contains("://")
        && !s.contains(char::is_whitespace)
        && !name.is_empty()
        && !name.contains('/')
        && domain.contains('.')
        && !domain.contains('/')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

/// "npub1abcd…wxyz".
fn short_npub(pk: &boris_nostr::PublicKey) -> String {
    let n = boris_nostr::npub_of(pk);
    if n.len() < 20 {
        return n;
    }
    format!("{}\u{2026}{}", &n[..10], &n[n.len() - 4..])
}

/// A NIP-05 address (`name@domain`, or `domain` for `_@domain`) to its key.
async fn resolve_nip05(http: &reqwest::Client, address: &str) -> Result<boris_nostr::PublicKey, String> {
    let (name, domain) = address.split_once('@').unwrap_or(("_", address));
    let (name, domain) = (name.trim().to_lowercase(), domain.trim().to_lowercase());
    if domain.is_empty() || domain.contains('/') {
        return Err(format!("\u{201C}{address}\u{201D} isn't a NIP-05 address."));
    }
    let url = format!("https://{domain}/.well-known/nostr.json?name={name}");
    let res = tokio::time::timeout(Duration::from_secs(10), http.get(&url).send())
        .await
        .map_err(|_| format!("{domain} didn't answer."))?
        .map_err(|_| format!("Couldn't reach {domain}."))?;
    let body = res.bytes().await.map_err(|_| format!("Couldn't read {domain}'s NIP-05 directory."))?;
    let json: serde_json::Value = serde_json::from_slice(&body).map_err(|_| format!("{domain} has no NIP-05 directory."))?;
    let hex = json.get("names").and_then(|n| n.get(&name)).and_then(|v| v.as_str()).ok_or_else(|| format!("{domain} doesn't list \u{201C}{name}\u{201D}."))?;
    boris_nostr::parse_public_key(hex).ok_or_else(|| format!("{domain} gave an invalid key for {name}."))
}

/// Someone's profile: name, then stored list and highlights, then relays,
/// then titles for the list.
async fn load_profile(them: Session, gen: u64) {
    let name_task = {
        let them = them.clone();
        async move {
            if let Some(name) = them.profile(them.public_key()).await.name {
                post(Msg::ProfileName { gen, name });
            }
        }
    };
    let list_task = {
        let them = them.clone();
        async move {
            let local = them.reading_list_local().await;
            if !local.is_empty() {
                post(Msg::ProfileList { gen, items: local, done: false });
            }
            let mut list = them.sync_profile_list().await;
            post(Msg::ProfileList { gen, items: list.clone(), done: true });
            them.prefetch(&mut list).await;
            post(Msg::ProfileList { gen, items: list, done: true });
        }
    };
    let highlights_task = {
        let them = them.clone();
        async move {
            let local = them.highlights_by_author(false).await;
            if !local.is_empty() {
                post(Msg::ProfileHighlights { gen, list: local, done: false });
            }
            post(Msg::ProfileHighlights { gen, list: them.highlights_by_author(true).await, done: true });
        }
    };
    tokio::join!(name_task, list_task, highlights_task);
}

/// Asks for a highlight comment. `None` = cancelled.
fn prompt_comment(mtm: MainThreadMarker, quote: &str) -> Option<String> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns("Highlight with comment"));
    let shown: String = quote.chars().take(160).collect();
    let ellipsis = if quote.chars().count() > 160 { "\u{2026}" } else { "" };
    a.setInformativeText(&ns(&format!("\u{201C}{shown}{ellipsis}\u{201D}")));
    a.addButtonWithTitle(&ns("Highlight"));
    a.addButtonWithTitle(&ns("Cancel"));
    let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0.0, 0.0, 360.0, 24.0));
    field.setPlaceholderString(Some(&ns("Your comment")));
    a.setAccessoryView(Some(&field));
    a.window().setInitialFirstResponder(Some(&field));
    (a.runModal() == NSAlertFirstButtonReturn).then(|| field.stringValue().to_string())
}

fn build_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let bar = NSMenu::new(mtm);
    let cmd = NSEventModifierFlags::Command;
    let shift_cmd = NSEventModifierFlags::Command | NSEventModifierFlags::Shift;

    let app_menu = submenu(mtm, &bar, "Boris");
    add_item(mtm, &app_menu, "About Boris", Some(sel!(orderFrontStandardAboutPanel:)), "", cmd);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    // Relays are Boris's only settings so far: ⌘, opens them.
    add_item(mtm, &app_menu, "Settings\u{2026}", Some(sel!(relayStatus:)), ",", cmd);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &app_menu, "Sign Out…", Some(sel!(signOut:)), "", cmd);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &app_menu, "Hide Boris", Some(sel!(hide:)), "h", cmd);
    add_item(mtm, &app_menu, "Quit Boris", Some(sel!(terminate:)), "q", cmd);

    let file = submenu(mtm, &bar, "File");
    add_item(mtm, &file, "Save Link…", Some(sel!(focusSaveField:)), "n", cmd);
    add_item(mtm, &file, "Refresh Reading List", Some(sel!(refresh:)), "r", cmd);
    add_item(mtm, &file, "Relays\u{2026}", Some(sel!(relayStatus:)), "", cmd);
    add_item(mtm, &file, "Open Original", Some(sel!(openOriginal:)), "o", shift_cmd);
    file.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &file, "View Profile\u{2026}", Some(sel!(viewProfile:)), "p", shift_cmd);
    add_item(mtm, &file, "Back to My List", Some(sel!(backToMyList:)), "m", shift_cmd);
    add_item(mtm, &file, "Back", Some(sel!(profileBack:)), "b", shift_cmd);
    add_item(mtm, &file, "Save to My List", Some(sel!(saveToMyList:)), "s", cmd);
    file.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &file, "Archive", Some(sel!(archiveSelected:)), "a", NSEventModifierFlags::Command | NSEventModifierFlags::Control);
    add_item(mtm, &file, "Delete", Some(sel!(deleteBookmark:)), "\u{8}", cmd);
    add_item(mtm, &file, "Close Window", Some(sel!(performClose:)), "w", cmd);

    let edit = submenu(mtm, &bar, "Edit");
    add_item(mtm, &edit, "Undo", Some(sel!(undo:)), "z", cmd);
    add_item(mtm, &edit, "Redo", Some(sel!(redo:)), "z", shift_cmd);
    edit.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &edit, "Cut", Some(sel!(cut:)), "x", cmd);
    add_item(mtm, &edit, "Copy", Some(sel!(copy:)), "c", cmd);
    add_item(mtm, &edit, "Paste", Some(sel!(paste:)), "v", cmd);
    add_item(mtm, &edit, "Select All", Some(sel!(selectAll:)), "a", cmd);
    edit.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &edit, "Highlight Selection", Some(sel!(highlightSelection:)), "h", shift_cmd);
    add_item(mtm, &edit, "Highlight with Comment\u{2026}", Some(sel!(highlightWithComment:)), "h", shift_cmd | NSEventModifierFlags::Option);
    edit.addItem(&NSMenuItem::separatorItem(mtm));
    // Text-finder actions (tags: 1 show, 2 next, 3 previous): the reader's
    // find bar takes these; a PDF's find bar is handled by the controller.
    let find = add_item(mtm, &edit, "Find…", Some(sel!(performTextFinderAction:)), "f", cmd);
    find.setTag(1);
    let next = add_item(mtm, &edit, "Find Next", Some(sel!(performTextFinderAction:)), "g", cmd);
    next.setTag(2);
    let previous = add_item(mtm, &edit, "Find Previous", Some(sel!(performTextFinderAction:)), "g", shift_cmd);
    previous.setTag(3);

    let view = submenu(mtm, &bar, "View");
    add_item(mtm, &view, "Explore Highlights", Some(sel!(showExplore:)), "e", shift_cmd);
    view.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &view, "Actual Size", Some(sel!(actualSizeText:)), "0", cmd);
    add_item(mtm, &view, "Bigger Text", Some(sel!(biggerText:)), "+", cmd);
    add_item(mtm, &view, "Smaller Text", Some(sel!(smallerText:)), "-", cmd);
    view.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &view, "Toggle Light / Dark Mode", Some(sel!(toggleTheme:)), "l", cmd);
    add_item(mtm, &view, "Play / Pause Audio", Some(sel!(playPauseAudio:)), "p", NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    view.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &view, "Cycle Highlights", Some(sel!(toggleHighlights:)), "h", NSEventModifierFlags::Command | NSEventModifierFlags::Control);
    {
        let sub = NSMenu::new(mtm);
        sub.setTitle(&ns("Highlights"));
        for mode in HighlightShow::ALL {
            let item = add_item(mtm, &sub, mode.title(), Some(sel!(setHighlightShow:)), "", cmd);
            item.setTag(mode.tag());
        }
        let holder = add_item(mtm, &view, "Highlights", None, "", cmd);
        holder.setSubmenu(Some(&sub));
    }
    add_item(mtm, &view, "Next Highlight", Some(sel!(nextHighlight:)), "]", cmd);
    add_item(mtm, &view, "Previous Highlight", Some(sel!(previousHighlight:)), "[", cmd);
    view.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &view, "Toggle Sidebar", Some(sel!(toggleSidebar:)), "s", NSEventModifierFlags::Command | NSEventModifierFlags::Control);
    add_item(mtm, &view, "Toggle Highlights", Some(sel!(toggleInspector:)), "i", NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    add_item(mtm, &view, "Enter Full Screen", Some(sel!(toggleFullScreen:)), "f", NSEventModifierFlags::Command | NSEventModifierFlags::Control);

    let window = submenu(mtm, &bar, "Window");
    add_item(mtm, &window, "Minimize", Some(sel!(performMiniaturize:)), "m", cmd);
    add_item(mtm, &window, "Zoom", Some(sel!(performZoom:)), "", cmd);
    NSApplication::sharedApplication(mtm).setWindowsMenu(Some(&window));
    bar
}

fn submenu(mtm: MainThreadMarker, bar: &NSMenu, title: &str) -> Retained<NSMenu> {
    let item = NSMenuItem::new(mtm);
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(title));
    item.setSubmenu(Some(&menu));
    bar.addItem(&item);
    menu
}

fn add_item(mtm: MainThreadMarker, menu: &NSMenu, title: &str, action: Option<Sel>, key: &str, mods: NSEventModifierFlags) -> Retained<NSMenuItem> {
    let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(title), action, &ns(key)) };
    item.setKeyEquivalentModifierMask(mods);
    menu.addItem(&item);
    item
}

pub fn run() {
    let mtm = mtm();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let controller = Controller::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    app.run();
}

/// Writes a window (including its toolbar) as a PNG.
fn write_snapshot(window: &NSWindow, path: &str) {
    let Some(content) = window.contentView() else { return };
    let view = unsafe { content.superview() }.unwrap_or(content);
    view.layoutSubtreeIfNeeded();
    view.display();
    let bounds = view.bounds();
    let Some(rep) = view.bitmapImageRepForCachingDisplayInRect(bounds) else { return };
    view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let data = unsafe {
        rep.representationUsingType_properties(objc2_app_kit::NSBitmapImageFileType::PNG, &objc2_foundation::NSDictionary::new())
    };
    if let Some(data) = data {
        let _ = std::fs::write(path, data.to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::looks_like_nip05;

    #[test]
    fn tells_nip05_from_links() {
        for yes in ["name@example.com", "_@dergigi.com", "ak@rejecttheframe.xyz"] {
            assert!(looks_like_nip05(yes), "{yes}");
        }
        for no in ["https://example.com/@user", "example.com", "mastodon.social/@bob", "a b@example.com", "x@localhost", "@example.com"] {
            assert!(!looks_like_nip05(no), "{no}");
        }
    }
}
