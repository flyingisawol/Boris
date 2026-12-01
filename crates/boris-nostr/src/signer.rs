//! Who signs for the user: a key held locally (from the Keychain), or a
//! remote signer over NIP-46 (Amber, nsec.app, nsecBunker…) that keeps the key
//! and answers signing and encryption requests over relays.

use std::sync::Arc;

use nostr::nips::{nip04, nip44};
use nostr::prelude::*;
use nostr_connect::client::NostrConnect;

#[derive(Clone, Debug)]
pub enum Signer {
    Local(Keys),
    Remote(Arc<NostrConnect>),
}

impl Signer {
    pub fn is_remote(&self) -> bool {
        matches!(self, Signer::Remote(_))
    }

    pub async fn sign(&self, builder: EventBuilder) -> Result<Event, String> {
        match self {
            Signer::Local(keys) => builder.finalize(keys).map_err(|e| e.to_string()),
            Signer::Remote(nc) => builder.finalize_async(nc.as_ref()).await.map_err(|e| e.to_string()),
        }
    }

    pub async fn nip04_encrypt(&self, to: &PublicKey, plain: &str) -> Result<String, String> {
        match self {
            Signer::Local(keys) => nip04::encrypt(keys.secret_key(), to, plain).map_err(|e| e.to_string()),
            Signer::Remote(nc) => nc.nip04_encrypt_async(to, plain).await.map_err(|e| e.to_string()),
        }
    }

    pub async fn nip04_decrypt(&self, from: &PublicKey, payload: &str) -> Result<String, String> {
        match self {
            Signer::Local(keys) => nip04::decrypt(keys.secret_key(), from, payload).map_err(|e| e.to_string()),
            Signer::Remote(nc) => nc.nip04_decrypt_async(from, payload).await.map_err(|e| e.to_string()),
        }
    }

    pub async fn nip44_encrypt(&self, to: &PublicKey, plain: &str) -> Result<String, String> {
        match self {
            Signer::Local(keys) => nip44::encrypt(keys.secret_key(), to, plain, nip44::Version::V2).map_err(|e| e.to_string()),
            Signer::Remote(nc) => nc.nip44_encrypt_async(to, plain).await.map_err(|e| e.to_string()),
        }
    }

    pub async fn nip44_decrypt(&self, from: &PublicKey, payload: &str) -> Result<String, String> {
        match self {
            Signer::Local(keys) => nip44::decrypt(keys.secret_key(), from, payload).map_err(|e| e.to_string()),
            Signer::Remote(nc) => nc.nip44_decrypt_async(from, payload).await.map_err(|e| e.to_string()),
        }
    }
}
