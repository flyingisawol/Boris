//! Diagnostic: every item that would display as "Note", with its content.
use boris_core::events::ItemTarget;
use boris_nostr::Session;
use nostr_sdk::prelude::*;

#[tokio::main]
async fn main() {
    let mut a = std::env::args().skip(1);
    let pk = PublicKey::parse(&a.next().unwrap()).unwrap();
    let dir = std::path::PathBuf::from(a.next().unwrap());
    let s = Session::connect_readonly(pk, &dir).await;
    let list = s.reading_list_local().await;
    for (i, item) in list.iter().enumerate().take(14) {
        println!("{:>3}. {}", i + 1, item.display_title());
    }
    println!("--- items displayed as \"Note\":");
    for (i, item) in list.iter().enumerate() {
        if item.display_title() != "Note" { continue; }
        let ItemTarget::Event { id } = &item.target else { continue };
        let ev = s.events_local(&[id.clone()]).await;
        let what = ev.first().map(|e| format!("kind {} content {:?}", e.kind, e.content.chars().take(120).collect::<String>())).unwrap_or("NOT STORED".into());
        println!("{:>3}. missing={} {}", i + 1, item.missing, what);
    }
}
