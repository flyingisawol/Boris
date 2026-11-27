//! Diagnostic: breaks down a user's bookmark lists and why items lack titles.
use std::collections::BTreeMap;
use boris_core::events::ItemTarget;
use boris_nostr::Session;
use nostr_sdk::prelude::*;

#[tokio::main]
async fn main() {
    let mut a = std::env::args().skip(1);
    let pk = PublicKey::parse(&a.next().unwrap()).unwrap();
    let dir = std::path::PathBuf::from(a.next().unwrap());
    let s = Session::connect_readonly(pk, &dir).await;
    let lists = s.raw_bookmark_lists_local().await;
    println!("bookmark list events stored: {}", lists.len());
    for ev in &lists {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for t in &ev.tags { *counts.entry(t[0].clone()).or_default() += 1; }
        println!("  kind {} d={:?} created {} tags {:?} private-content {} bytes",
            ev.kind, ev.tag("d"), ev.created_at, counts, ev.content.len());
    }
    let list = s.reading_list_local().await;
    let mut by: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for i in &list {
        let k = match i.target { ItemTarget::Web{..} => "web", ItemTarget::Article{..} => "article", ItemTarget::Event{..} => "event" };
        let e = by.entry(k).or_default(); e.0 += 1; if i.title.is_none() { e.1 += 1; }
    }
    println!("reading list (local): {} items; by type (total, untitled): {:?}", list.len(), by);
    // Sample untitled events: what kind are they, if we have them at all?
    let untitled: Vec<String> = list.iter().filter(|i| i.title.is_none()).filter_map(|i| match &i.target { ItemTarget::Event{id} => Some(id.clone()), _ => None }).collect();
    let found = s.events_local(&untitled).await;
    let mut kinds: BTreeMap<u16, usize> = BTreeMap::new();
    for e in &found { *kinds.entry(e.kind).or_default() += 1; }
    println!("untitled event items: {}, present in store: {} (kinds {:?})", untitled.len(), found.len(), kinds);
    for e in found.iter().take(5) { println!("   kind {} content {:?}", e.kind, e.content.chars().take(80).collect::<String>()); }
}
