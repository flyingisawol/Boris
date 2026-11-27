//! Times each stage of the app's startup flow, as the app runs it.
use boris_nostr::Session;
use nostr_sdk::prelude::*;
use std::time::Instant;

#[tokio::main]
async fn main() {
    let mut a = std::env::args().skip(1);
    let pk = PublicKey::parse(&a.next().unwrap()).unwrap();
    let dir = std::path::PathBuf::from(a.next().unwrap());
    let t = Instant::now();
    let stamp = |what: &str| eprintln!("=== {:>6.2}s  {what}", t.elapsed().as_secs_f64());
    let s = Session::connect_readonly(pk, &dir).await;
    let local = s.reading_list_local().await;
    stamp(&format!("local list shown: {} items, {} untitled", local.len(), local.iter().filter(|i| i.title.is_none()).count()));
    let mut list = s.sync_reading_list().await.unwrap();
    stamp(&format!("synced list shown: {} items", list.len()));
    s.prefetch(&mut list).await;
    stamp(&format!("prefetch done: {} untitled", list.iter().filter(|i| i.title.is_none()).count()));
}
