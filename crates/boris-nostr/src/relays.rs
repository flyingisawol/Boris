//! The user's relay settings — Boris-only, never published.
//!
//! The list starts as Boris's defaults (`relays.json`) plus the relays from
//! the user's published NIP-65 list (read, not written). The user can toggle
//! read/write per relay, add relays, remove relays (one or all), and restore
//! the defaults. Removed relays are remembered, so they don't come back on
//! the next sync. Stored as `relay-settings.json` next to the event store.

use std::path::{Path, PathBuf};

use nostr_sdk::prelude::RelayUrl;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelaySource {
    /// From Boris's built-in defaults.
    Default,
    /// From the user's published relay list (kind 10002).
    YourList,
    /// Added by the user in Boris.
    Added,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelaySetting {
    pub url: String,
    pub read: bool,
    pub write: bool,
    pub source: RelaySource,
    /// Off = kept in the list but not connected (e.g. a relay that's down).
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

impl RelaySetting {
    fn new(url: String, read: bool, write: bool, source: RelaySource) -> Self {
        RelaySetting { url, read, write, source, enabled: true }
    }

    /// Whether Boris connects to it.
    pub fn active(&self) -> bool {
        self.enabled && (self.read || self.write)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RelaySettings {
    pub relays: Vec<RelaySetting>,
    /// Relays the user removed (defaults or from their list): not re-added.
    #[serde(default)]
    pub removed: Vec<String>,
}

/// Canonical form for comparing relay URLs (`wss://host[:port][/path]`, no trailing slash).
pub fn normalize(url: &str) -> Option<String> {
    let parsed = RelayUrl::parse(url.trim()).ok()?;
    Some(parsed.to_string().trim_end_matches('/').to_string())
}

impl RelaySettings {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("relay-settings.json")
    }

    /// Saved settings, or the defaults on first use.
    pub fn load(dir: &Path) -> Self {
        std::fs::read(Self::path(dir)).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_else(Self::defaults)
    }

    pub fn save(&self, dir: &Path) {
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(Self::path(dir), json);
        }
    }

    /// Boris's built-in defaults: the shared write set publishes and reads;
    /// indexers and search relays are read-only.
    pub fn defaults() -> Self {
        let config = crate::relay_config();
        let mut relays = Vec::new();
        for url in &config.write {
            relays.extend(normalize(url).map(|url| RelaySetting::new(url, true, true, RelaySource::Default)));
        }
        for url in config.indexers.iter().chain(&config.search) {
            relays.extend(normalize(url).map(|url| RelaySetting::new(url, true, false, RelaySource::Default)));
        }
        RelaySettings { relays, removed: Vec::new() }
    }

    pub fn get(&self, url: &str) -> Option<&RelaySetting> {
        let url = normalize(url)?;
        self.relays.iter().find(|r| r.url == url)
    }

    /// Merges relays from the user's published list (url, NIP-65 marker).
    /// Relays already in the settings or removed by the user are left alone.
    /// Returns true if anything was added.
    pub fn merge_your_list(&mut self, entries: &[(String, Option<String>)]) -> bool {
        let mut changed = false;
        for (url, marker) in entries {
            let Some(url) = normalize(url) else { continue };
            if self.relays.iter().any(|r| r.url == url) || self.removed.contains(&url) {
                continue;
            }
            let (read, write) = match marker.as_deref() {
                Some("read") => (true, false),
                Some("write") => (true, true), // we read our own events from our write relays
                _ => (true, true),
            };
            self.relays.push(RelaySetting::new(url, read, write, RelaySource::YourList));
            changed = true;
        }
        changed
    }

    /// Adds a relay (read and write). Errors on an invalid URL or a duplicate.
    pub fn add(&mut self, url: &str) -> Result<String, String> {
        let url = normalize(url).ok_or("That isn't a relay address (wss://…).")?;
        if self.relays.iter().any(|r| r.url == url) {
            return Err("That relay is already in the list.".into());
        }
        self.removed.retain(|r| r != &url);
        self.relays.push(RelaySetting::new(url.clone(), true, true, RelaySource::Added));
        Ok(url)
    }

    pub fn remove(&mut self, url: &str) {
        let Some(url) = normalize(url) else { return };
        let before = self.relays.len();
        self.relays.retain(|r| r.url != url);
        if self.relays.len() != before && !self.removed.contains(&url) {
            self.removed.push(url);
        }
    }

    pub fn remove_all(&mut self) {
        for r in std::mem::take(&mut self.relays) {
            if !self.removed.contains(&r.url) {
                self.removed.push(r.url);
            }
        }
    }

    /// Brings back every default (keeps relays from your list and ones you added).
    pub fn restore_defaults(&mut self) {
        let defaults = Self::defaults();
        for d in defaults.relays {
            self.removed.retain(|r| r != &d.url);
            match self.relays.iter_mut().find(|r| r.url == d.url) {
                Some(existing) => *existing = d,
                None => self.relays.push(d),
            }
        }
    }

    pub fn set(&mut self, url: &str, read: bool, write: bool) {
        if let Some(r) = normalize(url).and_then(|u| self.relays.iter_mut().find(|r| r.url == u)) {
            r.read = read;
            r.write = write;
        }
    }

    /// Turns a relay on or off without forgetting its read/write roles.
    pub fn set_enabled(&mut self, url: &str, enabled: bool) {
        if let Some(r) = normalize(url).and_then(|u| self.relays.iter_mut().find(|r| r.url == u)) {
            r.enabled = enabled;
        }
    }

    pub fn write_relays(&self) -> Vec<String> {
        self.relays.iter().filter(|r| r.enabled && r.write).map(|r| r.url.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_then_your_list_then_edits() {
        let mut s = RelaySettings::defaults();
        assert!(s.get("wss://nos.lol").is_some_and(|r| r.write));
        assert!(s.get("wss://purplepag.es/").is_some_and(|r| r.read && !r.write), "indexers are read-only");

        assert!(s.merge_your_list(&[("wss://my.relay/".into(), None), ("wss://reader.relay".into(), Some("read".into()))]));
        assert!(s.get("wss://my.relay").is_some_and(|r| r.read && r.write && r.source == RelaySource::YourList));
        assert!(s.get("wss://reader.relay").is_some_and(|r| r.read && !r.write));

        // Removed relays stay removed across syncs.
        s.remove("wss://my.relay");
        assert!(!s.merge_your_list(&[("wss://my.relay".into(), None)]));
        assert!(s.get("wss://my.relay").is_none());

        // Toggles, add, duplicates, invalid.
        s.set("wss://nos.lol", true, false);
        assert!(!s.get("wss://nos.lol").unwrap().write);
        assert_eq!(s.add("wss://new.relay/").unwrap(), "wss://new.relay");
        assert!(s.add("wss://new.relay").is_err());
        assert!(s.add("https://not-a-relay").is_err());

        // Disabled: kept, roles remembered, not connected, not written to.
        s.set_enabled("wss://relay.damus.io", false);
        let damus = s.get("wss://relay.damus.io").unwrap();
        assert!(!damus.active() && damus.read && damus.write);
        assert!(!s.write_relays().contains(&"wss://relay.damus.io".to_string()));
        s.set_enabled("wss://relay.damus.io", true);
        assert!(s.get("wss://relay.damus.io").unwrap().active());
        // Old settings files (no `enabled`) load as enabled.
        let old: RelaySetting = serde_json::from_str(r#"{"url":"wss://x.y","read":true,"write":false,"source":"Added"}"#).unwrap();
        assert!(old.enabled);

        // Remove all, then restore defaults: defaults back, added ones gone stay gone.
        s.remove_all();
        assert!(s.relays.is_empty());
        s.restore_defaults();
        assert!(s.get("wss://nos.lol").is_some_and(|r| r.write), "restored with default roles");
        assert!(s.get("wss://new.relay").is_none());
    }
}
