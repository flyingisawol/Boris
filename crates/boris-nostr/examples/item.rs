//! Diagnostic: show the Nth reading-list item (1-based) and its stored event.
use boris_core::events::ItemTarget;
use boris_nostr::Session;
use nostr_sdk::prelude::*;

#[tokio::main]
async fn main() {
    let mut a = std::env::args().skip(1);
    let pk = PublicKey::parse(&a.next().unwrap()).unwrap();
    let dir = std::path::PathBuf::from(a.next().unwrap());
    let n: usize = a.next().unwrap().parse().unwrap();
    let s = Session::connect_readonly(pk, &dir).await;
    let list = s.reading_list_local().await;
    let item = &list[n - 1];
    println!("#{n}: title={:?} missing={} hint={:?}\n  target={:?}", item.title, item.missing, item.relay_hint, item.target);
    if let ItemTarget::Event { id } = &item.target {
        for e in s.events_local(&[id.clone()]).await {
            println!("  stored: kind {} by {}\n  content: {:?}\n  tags: {:?}", e.kind, e.pubkey, e.content, e.tags);
        }
    }
}
