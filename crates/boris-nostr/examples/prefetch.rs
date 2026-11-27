//! Runs the app's sync + prefetch against a store and reports untitled items.
use boris_nostr::Session;
use nostr_sdk::prelude::*;
use std::time::Instant;

#[tokio::main]
async fn main() {
    let mut a = std::env::args().skip(1);
    let pk = PublicKey::parse(&a.next().unwrap()).unwrap();
    let dir = std::path::PathBuf::from(a.next().unwrap());
    let s = Session::connect_readonly(pk, &dir).await;
    let t = Instant::now();
    let mut list = s.sync_reading_list().await.unwrap();
    s.prefetch(&mut list).await;
    let untitled = list.iter().filter(|i| i.title.is_none()).count();
    let missing = list.iter().filter(|i| i.missing).count();
    println!("{} items, {} untitled, {} marked missing — sync+prefetch {:.1}s", list.len(), untitled, missing, t.elapsed().as_secs_f64());
    let t = Instant::now();
    let local = s.reading_list_local().await;
    println!("next launch (local): {} items, {} untitled in {:.1} ms", local.len(), local.iter().filter(|i| i.title.is_none()).count(), t.elapsed().as_secs_f64() * 1000.0);
    for i in local.iter().take(12) { println!("  - {}", i.display_title()); }
}
