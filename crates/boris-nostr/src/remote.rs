//! Signing in with a remote signer (NIP-46 / Nostr Connect).
//!
//! Two ways to pair:
//! - **nostrconnect://** — Boris shows a link/QR code; the signer app scans it
//!   and answers on the listed relays.
//! - **bunker://** — the signer gives the user a link to paste into Boris.
//!
//! Either way Boris ends up with its own app key (to talk to the signer) and
//! the signer's address. Both are saved in the Keychain so the next launch
//! reconnects without pairing again; the user's secret key never reaches Boris.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nostr::prelude::*;
use nostr_connect::client::{AuthUrlHandler, NostrConnect};
use serde::{Deserialize, Serialize};

use crate::signer::Signer;

/// Relays offered to signers in a nostrconnect:// link.
pub const CONNECT_RELAYS: [&str; 2] = ["wss://relay.nsec.app", "wss://relay.damus.io"];

/// How long pairing waits for the user to approve in their signer.
const PAIR_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a signing/decryption request waits for the signer (it may need
/// the user's approval on their phone).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// What the Keychain keeps for a remote-signer login.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteCredential {
    /// bunker:// URI of the signer (without the one-time secret).
    pub bunker: String,
    /// Boris's app key for this pairing (hex secret key).
    pub app_secret: String,
    /// The user's public key (hex), as reported by the signer.
    pub user: String,
}

/// A paired remote signer, ready for a session.
pub struct RemoteLogin {
    pub signer: Signer,
    pub pubkey: PublicKey,
    pub credential: RemoteCredential,
}

/// A client-initiated pairing: show [`uri`](Self::uri), then [`wait`](Self::wait).
pub struct Pairing {
    pub uri: String,
    connect_uri: NostrConnectUri,
    app_keys: Keys,
}

impl Pairing {
    pub fn new() -> Self {
        Self::with_relays(CONNECT_RELAYS.iter().filter_map(|r| RelayUrl::parse(r).ok()).collect())
    }

    fn with_relays(relays: Vec<RelayUrl>) -> Self {
        let app_keys = Keys::generate();
        let secret = Keys::generate().public_key().to_hex()[..16].to_string();
        let connect_uri = NostrConnectUri::Client {
            public_key: app_keys.public_key(),
            relays,
            metadata: NostrConnectMetadata::new("Boris"),
            secret,
        };
        Pairing { uri: connect_uri.to_string(), connect_uri, app_keys }
    }

    /// Waits for a signer to scan the link and accept.
    pub async fn wait(self) -> Result<RemoteLogin, String> {
        pair(self.connect_uri, self.app_keys).await
    }
}

impl Default for Pairing {
    fn default() -> Self {
        Self::new()
    }
}

/// Pairs with a signer from a pasted bunker:// link.
pub async fn pair_bunker(link: &str) -> Result<RemoteLogin, String> {
    let uri = NostrConnectUri::parse(link.trim()).map_err(|_| "That doesn't look like a bunker:// link.".to_string())?;
    if !matches!(uri, NostrConnectUri::Bunker { .. }) {
        return Err("Paste a bunker:// link from your signer.".into());
    }
    pair(uri, Keys::generate()).await
}

async fn pair(uri: NostrConnectUri, app_keys: Keys) -> Result<RemoteLogin, String> {
    let mut nc = NostrConnect::new(uri, app_keys.clone(), PAIR_TIMEOUT, None).map_err(|e| e.to_string())?;
    nc.auth_url_handler(OpenInBrowser);
    let pubkey = nc.get_public_key_async().await.map_err(describe)?;
    let bunker = nc.bunker_uri().await.map_err(describe)?.to_string();
    let credential = RemoteCredential { bunker, app_secret: app_keys.secret_key().to_secret_hex(), user: pubkey.to_hex() };
    // Keep this (already connected) client for the session; the next launch
    // reconnects from the credential.
    Ok(RemoteLogin { signer: Signer::Remote(Arc::new(nc)), pubkey, credential })
}

/// Reconnects to a saved signer. Connection happens on the first request.
pub fn restore(cred: &RemoteCredential) -> Result<(Signer, PublicKey), String> {
    let uri = NostrConnectUri::parse(&cred.bunker).map_err(|e| e.to_string())?;
    let app_keys = Keys::parse(&cred.app_secret).map_err(|e| e.to_string())?;
    let user = PublicKey::from_hex(&cred.user).map_err(|e| e.to_string())?;
    let mut nc = NostrConnect::new(uri, app_keys, REQUEST_TIMEOUT, None).map_err(|e| e.to_string())?;
    nc.auth_url_handler(OpenInBrowser);
    // The signer reported this key when pairing; skip asking again.
    nc.non_secure_set_user_public_key(user).map_err(|e| e.to_string())?;
    Ok((Signer::Remote(Arc::new(nc)), user))
}

fn describe(e: nostr_connect::error::Error) -> String {
    let s = e.to_string();
    if s.to_lowercase().contains("timeout") {
        "The signer didn't respond in time.".into()
    } else {
        s
    }
}

/// Some signers (nsec.app) ask the user to approve in a web page.
#[derive(Debug)]
struct OpenInBrowser;

impl AuthUrlHandler for OpenInBrowser {
    fn on_auth_url(&self, auth_url: Url) -> Pin<Box<dyn Future<Output = Result<(), nostr_connect::error::Error>> + Send + '_>> {
        Box::pin(async move {
            let _ = std::process::Command::new("open").arg(auth_url.as_str()).status();
            Ok(())
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn pairing_link_round_trips() {
        let p = Pairing::new();
        assert!(p.uri.starts_with("nostrconnect://"));
        assert!(matches!(NostrConnectUri::parse(&p.uri).unwrap(), NostrConnectUri::Client { .. }));
    }

    #[tokio::test]
    async fn rejects_non_bunker_links() {
        assert!(pair_bunker("nope").await.is_err());
        assert!(pair_bunker(&Pairing::new().uri).await.is_err());
    }

    #[test]
    fn restores_saved_credential() {
        let signer = Keys::generate();
        let user = Keys::generate().public_key();
        let cred = RemoteCredential {
            bunker: format!("bunker://{}?relay=wss://relay.nsec.app", signer.public_key().to_hex()),
            app_secret: Keys::generate().secret_key().to_secret_hex(),
            user: user.to_hex(),
        };
        let (s, pk) = restore(&cred).unwrap();
        assert!(s.is_remote());
        assert_eq!(pk, user);
    }

    #[derive(Debug)]
    pub(crate) struct ApproveAll;

    impl nostr_connect::prelude::NostrConnectSignerActions for ApproveAll {
        fn approve(&self, _: &PublicKey, _: &nostr_connect::prelude::NostrConnectRequest) -> bool {
            true
        }
    }

    /// A real NIP-46 signer on a local relay. `secret` = one-time pairing secret.
    pub(crate) async fn run_signer(user: &Keys, secret: Option<&str>) -> (MockRelayHandle, String) {
        use nostr_connect::prelude::{NostrConnectKeys, NostrConnectRemoteSigner};
        let relay = nostr_sdk::prelude::MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let signer = NostrConnectRemoteSigner::new(NostrConnectKeys::new(Keys::generate(), user.clone()), [&url], secret.map(String::from), None).unwrap();
        let link = signer.bunker_uri().to_string();
        tokio::spawn(async move { signer.serve(ApproveAll).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        (relay, link)
    }
    type MockRelayHandle = nostr_sdk::prelude::MockRelay;

    async fn check_signs(s: &Signer, user: &Keys) {
        let ev = s.sign(EventBuilder::new(Kind::TextNote, "hi")).await.unwrap();
        assert_eq!(ev.pubkey, user.public_key());
        ev.verify().unwrap();
        let c = s.nip44_encrypt(&user.public_key(), "secret list").await.unwrap();
        assert_eq!(s.nip44_decrypt(&user.public_key(), &c).await.unwrap(), "secret list");
    }

    /// Pairing from a bunker:// link (with its one-time secret), then signing
    /// and NIP-44 round trips through the signer.
    #[tokio::test]
    async fn pairs_with_bunker_then_signs() {
        let user = Keys::generate();
        let (_relay, link) = run_signer(&user, Some("s3cret")).await;
        let login = tokio::time::timeout(Duration::from_secs(20), pair_bunker(&link)).await.expect("pairing timed out").unwrap();
        assert_eq!(login.pubkey, user.public_key());
        assert!(!login.credential.bunker.contains("s3cret"), "the one-time secret isn't saved");
        check_signs(&login.signer, &user).await;
    }

    /// The next launch: reconnecting from the saved credential works.
    #[tokio::test]
    async fn restored_credential_signs() {
        let user = Keys::generate();
        let (_relay, link) = run_signer(&user, None).await;
        let login = pair_bunker(&link).await.unwrap();
        let (signer, pk) = restore(&login.credential).unwrap();
        assert_eq!(pk, user.public_key());
        check_signs(&signer, &user).await;
    }

    /// Pairing from a nostrconnect:// link (the QR code): the signer scans it
    /// and connects; Boris accepts only if the signer echoes the secret.
    #[tokio::test]
    async fn pairs_from_nostrconnect_link() {
        use nostr_connect::prelude::{NostrConnectKeys, NostrConnectRemoteSigner};
        let relay = nostr_sdk::prelude::MockRelay::run().await.unwrap();
        let pairing = Pairing::with_relays(vec![relay.url().await]);
        let uri = NostrConnectUri::parse(&pairing.uri).unwrap();
        let waiting = tokio::spawn(pairing.wait());
        tokio::time::sleep(Duration::from_millis(300)).await;

        let user = Keys::generate();
        let signer = NostrConnectRemoteSigner::from_uri(uri, NostrConnectKeys::new(Keys::generate(), user.clone()), None).unwrap();
        tokio::spawn(async move { signer.serve(ApproveAll).await });

        let login = tokio::time::timeout(Duration::from_secs(20), waiting).await.expect("pairing timed out").unwrap().unwrap();
        assert_eq!(login.pubkey, user.public_key());
        check_signs(&login.signer, &user).await;
    }
}
