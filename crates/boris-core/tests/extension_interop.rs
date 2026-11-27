//! An event signed by the browser extension (fixture written by
//! `extension/test/nostr.test.mjs`) must parse into the app's reading list.

use boris_core::events::{build_reading_list, RawEvent, WebBookmark};

#[test]
fn extension_bookmark_parses_and_deletion_applies() {
    let json: serde_json::Value = serde_json::from_str(include_str!("fixtures/extension_bookmark.json")).unwrap();
    let bookmark: RawEvent = serde_json::from_value(json["bookmark"].clone()).unwrap();
    let deletion: RawEvent = serde_json::from_value(json["deletion"].clone()).unwrap();

    let b = WebBookmark::from_event(&bookmark).expect("parses");
    assert_eq!(b.url, "https://example.org/read-me?x=1");
    assert_eq!(b.title.as_deref(), Some("Read me"));
    assert_eq!(b.description, "A thing to read");

    let list = build_reading_list(std::slice::from_ref(&bookmark));
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_title(), "Read me");

    // Undo in the extension (kind 5) removes it from the app's list.
    let mut del = deletion.clone();
    del.created_at = bookmark.created_at; // same second as the save
    assert!(build_reading_list(&[bookmark, del]).is_empty());
}
