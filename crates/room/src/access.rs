//! Who may use a server that someone runs for themselves. Its operator makes an auth key and types it into
//! nori on each device. The server is given only a hash made from it: enough to know a device by, and no
//! help with reading what the devices store, which they seal with another secret made from the same key.

use hkdf::Hkdf;
use sha2::{Digest, Sha256};

/// The setting with the hash, the same name in both shells.
const SETTING: &str = "NORI_SYNC_AUTH_HASH";

/// What an auth key is written in: digits and capitals without the look-alikes 0, O, 1, I and L.
const ALPHABET: &[u8; 31] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
/// The characters of a key: all random but the last, which checks them, so nori knows a typo at once.
const LENGTH: usize = 25;
const GROUP: usize = 5;

/// Who may open rooms on this server and join a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    Everyone,
    /// Devices that present what this is the SHA-256 of.
    Key([u8; 32]),
    /// The setting is not a hash. The server stays closed: its operator wanted it private.
    NoOne,
}

impl Access {
    /// The operator's choice. An error comes with a setting that [`Access::NoOne`] stands for.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Access, String> {
        match var(SETTING).as_deref().map(str::trim) {
            None | Some("") => Ok(Access::Everyone),
            Some(hash) => from_hex(hash).map(Access::Key).ok_or_else(|| format!("{SETTING} is not a hash that `nori-sync-server auth-key` printed")),
        }
    }

    /// Whether a connection that presented `auth` is one of the operator's devices.
    pub fn admits(&self, auth: Option<&str>) -> bool {
        match self {
            Access::Everyone => true,
            Access::Key(hash) => auth.is_some_and(|a| crate::room::same(&Sha256::digest(a), hash)),
            Access::NoOne => false,
        }
    }
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    let mut hash = [0; 32];
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for (byte, pair) in hash.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(hash)
}

/// An auth key, as nori takes it.
pub struct AuthKey([u8; LENGTH]);

impl AuthKey {
    /// A new key from `random`, a source of random bytes.
    pub fn new(mut random: impl FnMut() -> u8) -> AuthKey {
        let mut key = [0; LENGTH];
        for c in &mut key[..LENGTH - 1] {
            // 248 is the largest multiple of 31 a byte holds: each character is equally likely.
            let b = std::iter::repeat_with(&mut random).find(|b| *b < 248).unwrap_or_default();
            *c = ALPHABET[usize::from(b % 31)];
        }
        key[LENGTH - 1] = check(&key[..LENGTH - 1]);
        AuthKey(key)
    }

    /// As a person types it: five groups of five.
    pub fn text(&self) -> String {
        self.0.chunks(GROUP).map(|g| String::from_utf8_lossy(g)).collect::<Vec<_>>().join("-")
    }

    /// What a device presents: 32 bytes made one way from the key, as base64url.
    pub fn access(&self) -> String {
        let mut out = [0; 32];
        Hkdf::<Sha256>::new(None, &self.0).expand(b"nori sync access", &mut out).expect("32 bytes is a valid HKDF length");
        base64url(&out)
    }

    /// The setting that lets this key's devices in.
    pub fn setting(&self) -> String {
        let hash: String = Sha256::digest(self.access()).iter().map(|b| format!("{b:02x}")).collect();
        format!("{SETTING}={hash}")
    }
}

/// The last character of a key whose others are `random`.
fn check(random: &[u8]) -> u8 {
    ALPHABET[usize::from(Sha256::digest(random)[0] % 31)]
}

fn base64url(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    bytes
        .chunks(3)
        .flat_map(|c| {
            let bits = c.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - c.len()));
            (0..=c.len()).map(move |i| char::from(DIGITS[(bits >> (18 - 6 * i) & 63) as usize]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PROTOCOL.md's example: a client written from it alone must make the same bytes.
    #[test]
    fn a_key_s_text_and_what_is_made_from_it() {
        let mut n = 0u8;
        let key = AuthKey::new(|| {
            n += 1;
            n
        });
        assert_eq!(key.text(), "34567-89ABC-DEFGH-JKMNP-QRSTH");
        assert_eq!(key.access(), "s8jlUKVH7Bn_gdKo0u2nb_XQh7pUYqKs-wGrFjQ4ts0");
        assert_eq!(key.setting(), "NORI_SYNC_AUTH_HASH=467835d65be3b02da88549bac551baf8e92939a384b12ce15bcb939b46cbb0bc");
        let access = Access::from_vars(|name| key.setting().strip_prefix(&format!("{name}=")).map(str::to_string)).unwrap();
        assert!(access.admits(Some(&key.access())));
        for other in [None, Some(""), Some(key.text().as_str()), Some(&key.access()[1..])] {
            assert!(!access.admits(other), "{other:?}");
        }
        assert_ne!(AuthKey::new(|| 7).access(), key.access());
    }

    #[test]
    fn a_server_without_a_hash_is_open_and_one_with_a_broken_hash_is_an_error() {
        let with = |value: Option<&str>| Access::from_vars(|_| value.map(str::to_string));
        assert_eq!((with(None), with(Some(" "))), (Ok(Access::Everyone), Ok(Access::Everyone)));
        assert_eq!(with(Some(&format!(" {} ", "aB".repeat(32)))), Ok(Access::Key([0xab; 32])));
        for broken in ["3456789", &"g".repeat(64), &"a".repeat(63), &"é".repeat(32)] {
            assert!(with(Some(broken)).unwrap_err().starts_with(SETTING), "{broken}");
        }
        assert!(Access::Everyone.admits(None) && !Access::NoOne.admits(Some("x")));
    }
}
