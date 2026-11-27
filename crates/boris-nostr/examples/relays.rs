//! Diagnostic: how long each relay takes to connect.
use std::time::{Duration, Instant};
use nostr_sdk::prelude::*;

#[tokio::main]
async fn main() {
    let client = Client::new();
    let c = boris_nostr::relay_config();
    let relays: Vec<&str> = c.write.iter().chain(&c.indexers).chain(&c.search).map(String::as_str).collect();
    for url in &relays {
        let _ = client.add_relay(*url).await;
    }
    let t = Instant::now();
    client.connect().await;
    let mut done = std::collections::HashSet::new();
    while t.elapsed() < Duration::from_secs(15) && done.len() < relays.len() {
        for (url, relay) in client.relays().await {
            if !done.contains(&url) && relay.status() != RelayStatus::Connecting && relay.status() != RelayStatus::Pending && relay.status() != RelayStatus::Initialized {
                println!("{:>6.2}s  {:?}  {url}", t.elapsed().as_secs_f64(), relay.status());
                done.insert(url);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
