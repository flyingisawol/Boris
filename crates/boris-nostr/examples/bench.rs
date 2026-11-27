//! Times the app's startup and open-a-note flows against a store directory.
//! Run twice to compare cold (empty store) and warm (populated) behaviour:
//!   cargo run -p boris-nostr --example bench -- <npub> /tmp/boris-bench-db
use std::path::PathBuf;
use std::time::Instant;

use boris_core::events::ItemTarget;
use boris_nostr::Session;
use nostr_sdk::prelude::*;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let pk = PublicKey::parse(&args.next().expect("npub")).expect("npub");
    let dir = PathBuf::from(args.next().unwrap_or_else(|| "/tmp/boris-bench-db".into()));
    let t = Instant::now();
    let ms = |t: &Instant| t.elapsed().as_secs_f64() * 1000.0;

    let s = Session::connect_readonly(pk, &dir).await;
    println!("{:>8.1} ms  session open", ms(&t));

    let local = s.reading_list_local().await;
    let titled = local.iter().filter(|i| i.title.is_some()).count();
    println!("{:>8.1} ms  local list: {} items ({} with titles)", ms(&t), local.len(), titled);

    let mut list = s.sync_reading_list().await.expect("sync");
    println!("{:>8.1} ms  synced list: {} items", ms(&t), list.len());

    let t2 = Instant::now();
    s.prefetch(&mut list).await;
    let notes: Vec<_> = list.iter().filter(|i| matches!(i.target, ItemTarget::Event { .. })).collect();
    let missing = notes.iter().filter(|i| i.title.is_none()).count();
    println!("{:>8.1} ms  prefetch: {} notes, {} still untitled", ms(&t2), notes.len(), missing);

    // Open every bookmarked note, as a click would.
    let t3 = Instant::now();
    let mut found = 0;
    for item in &notes {
        if let ItemTarget::Event { id } = &item.target {
            if s.fetch_event(id, item.relay_hint.as_deref()).await.ok().flatten().is_some() {
                found += 1;
            }
        }
    }
    println!(
        "{:>8.1} ms  opened {} notes ({} found), avg {:.1} ms each",
        ms(&t3),
        notes.len(),
        found,
        ms(&t3) / notes.len().max(1) as f64
    );
}
