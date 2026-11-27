//! Stores the user's secret key in the macOS login Keychain.
//!
//! The key is stored as a generic password (service `com.withboris.native`).
//! macOS ties access to the app's code signature: once Boris is signed with a
//! Developer ID, other programs can't read it without the user's approval.

use nostr::prelude::FromBech32;
use nostr::nips::nip49::EncryptedSecretKey;
use nostr::prelude::{Keys, SecretKey, ToBech32};
use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};

const SERVICE: &str = "com.withboris.native";
const ACCOUNT: &str = "nostr-secret-key";
const ERR_ITEM_NOT_FOUND: i32 = -25300;

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("That doesn't look like a valid nsec or hex secret key.")]
    InvalidKey,
    #[error("Wrong password for this ncryptsec.")]
    WrongPassword,
    #[error("This key is encrypted (ncryptsec) — enter its password.")]
    NeedsPassword,
    #[error("Keychain error: {0}")]
    Keychain(String),
}

/// Parses user input: `nsec1…`, 64-char hex, or `ncryptsec1…` with a password.
pub fn parse_secret(input: &str, password: Option<&str>) -> Result<Keys, KeyError> {
    let input = input.trim();
    if input.starts_with("ncryptsec1") {
        let password = password.filter(|p| !p.is_empty()).ok_or(KeyError::NeedsPassword)?;
        let enc = EncryptedSecretKey::from_bech32(input).map_err(|_| KeyError::InvalidKey)?;
        let sk = enc.decrypt(password).map_err(|_| KeyError::WrongPassword)?;
        return Ok(Keys::new(sk));
    }
    let sk = SecretKey::parse(input).map_err(|_| KeyError::InvalidKey)?;
    Ok(Keys::new(sk))
}

/// Saves the key to the Keychain, replacing any existing one.
pub fn save(keys: &Keys) -> Result<(), KeyError> {
    let nsec = keys.secret_key().to_bech32().map_err(|_| KeyError::InvalidKey)?;
    set_generic_password(SERVICE, ACCOUNT, nsec.as_bytes()).map_err(|e| KeyError::Keychain(e.to_string()))
}

/// Loads the key from the Keychain, if one is stored.
pub fn load() -> Result<Option<Keys>, KeyError> {
    match get_generic_password(SERVICE, ACCOUNT) {
        Ok(bytes) => {
            let s = String::from_utf8(bytes).map_err(|_| KeyError::InvalidKey)?;
            parse_secret(&s, None).map(Some)
        }
        Err(e) if e.code() == ERR_ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(KeyError::Keychain(e.to_string())),
    }
}

/// Removes the key from the Keychain (log out).
pub fn forget() -> Result<(), KeyError> {
    match delete_generic_password(SERVICE, ACCOUNT) {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERR_ITEM_NOT_FOUND => Ok(()),
        Err(e) => Err(KeyError::Keychain(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_nsec() {
        let hex = "0000000000000000000000000000000000000000000000000000000000000001";
        let k = parse_secret(hex, None).unwrap();
        let nsec = k.secret_key().to_bech32().unwrap();
        assert_eq!(parse_secret(&nsec, None).unwrap().public_key(), k.public_key());
        assert!(matches!(parse_secret("nope", None), Err(KeyError::InvalidKey)));
        assert!(matches!(parse_secret("ncryptsec1xyz", None), Err(KeyError::NeedsPassword)));
    }
}
