use std::convert::TryInto;

use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use super::curve::{KeyPair, PublicKey};
use super::error::{Error, Result};
use super::identity::{IdentityKey, IdentityKeyPair};

const MESSAGE_KEY_SEED: u8 = 0x01;
const CHAIN_KEY_SEED: u8 = 0x02;

fn hkdf<const N: usize>(salt: Option<&[u8]>, ikm: &[u8], info: &[u8]) -> Zeroizing<[u8; N]> {
    let mut okm = Zeroizing::new([0u8; N]);
    Hkdf::<Sha256>::new(salt, ikm)
        .expand(info, &mut *okm)
        .expect("fixed output length is below the HKDF limit");
    okm
}

fn hmac(key: &[u8], seed: u8) -> Zeroizing<[u8; 32]> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&[seed]);
    Zeroizing::new(mac.finalize().into_bytes().into())
}

#[derive(Clone)]
pub struct ChainKey {
    pub(super) key: Zeroizing<[u8; 32]>,
    pub(super) index: u32,
}

impl ChainKey {
    pub fn next_chain_key(&self) -> Result<Self> {
        let index = self
            .index
            .checked_add(1)
            .ok_or(Error::InvalidState("chain index overflow"))?;
        #[cfg(test)]
        work::count(&work::CHAIN_STEPS);
        Ok(Self {
            key: hmac(&*self.key, CHAIN_KEY_SEED),
            index,
        })
    }

    pub fn message_keys(&self) -> MessageKeys {
        #[cfg(test)]
        work::count(&work::MESSAGE_KEYS);
        let seed = hmac(&*self.key, MESSAGE_KEY_SEED);
        let okm = hkdf::<80>(None, &*seed, b"WhisperMessageKeys");
        MessageKeys {
            cipher_key: Zeroizing::new(okm[..32].try_into().expect("32 byte slice")),
            mac_key: Zeroizing::new(okm[32..64].try_into().expect("32 byte slice")),
            iv: Zeroizing::new(okm[64..].try_into().expect("16 byte slice")),
        }
    }
}

/// Per-thread key derivation counters so tests can bound the work an input causes.
#[cfg(test)]
pub(super) mod work {
    use std::cell::Cell;
    use std::thread::LocalKey;

    thread_local! {
        pub static CHAIN_STEPS: Cell<u64> = const { Cell::new(0) };
        pub static MESSAGE_KEYS: Cell<u64> = const { Cell::new(0) };
    }

    pub fn count(counter: &'static LocalKey<Cell<u64>>) {
        counter.with(|cell| cell.set(cell.get() + 1));
    }

    /// Returns (chain steps, message key derivations) since the previous call.
    pub fn take() -> (u64, u64) {
        (CHAIN_STEPS.with(Cell::take), MESSAGE_KEYS.with(Cell::take))
    }
}

#[derive(Clone)]
pub struct MessageKeys {
    pub(super) cipher_key: Zeroizing<[u8; 32]>,
    pub(super) mac_key: Zeroizing<[u8; 32]>,
    pub(super) iv: Zeroizing<[u8; 16]>,
}

#[derive(Clone)]
pub struct RootKey {
    pub(super) key: Zeroizing<[u8; 32]>,
}

impl RootKey {
    pub fn create_chain(
        &self,
        their_ratchet_key: &PublicKey,
        our_ratchet_key: &KeyPair,
    ) -> Result<(RootKey, ChainKey)> {
        let shared = our_ratchet_key
            .private_key
            .calculate_agreement(their_ratchet_key)?;
        Ok(split_root_and_chain(&hkdf::<64>(
            Some(&*self.key),
            &*shared,
            b"WhisperRatchet",
        )))
    }
}

fn split_root_and_chain(okm: &[u8; 64]) -> (RootKey, ChainKey) {
    let root = RootKey {
        key: Zeroizing::new(okm[..32].try_into().expect("32 byte slice")),
    };
    let chain = ChainKey {
        key: Zeroizing::new(okm[32..].try_into().expect("32 byte slice")),
        index: 0,
    };
    (root, chain)
}

fn derive_initial_keys(agreements: &[Zeroizing<[u8; 32]>]) -> (RootKey, ChainKey) {
    let mut secrets = Zeroizing::new(vec![0xFF; 32]);
    for agreement in agreements {
        secrets.extend_from_slice(&**agreement);
    }
    split_root_and_chain(&hkdf::<64>(None, &secrets, b"WhisperText"))
}

pub fn derive_alice_keys(
    our_identity: &IdentityKeyPair,
    our_base_key: &KeyPair,
    their_identity: &IdentityKey,
    their_signed_pre_key: &PublicKey,
    their_one_time_pre_key: Option<&PublicKey>,
) -> Result<(RootKey, ChainKey)> {
    let mut agreements = vec![
        our_identity
            .private_key()
            .calculate_agreement(their_signed_pre_key)?,
        our_base_key
            .private_key
            .calculate_agreement(their_identity.public_key())?,
        our_base_key
            .private_key
            .calculate_agreement(their_signed_pre_key)?,
    ];
    if let Some(one_time) = their_one_time_pre_key {
        agreements.push(our_base_key.private_key.calculate_agreement(one_time)?);
    }
    Ok(derive_initial_keys(&agreements))
}

pub fn derive_bob_keys(
    our_identity: &IdentityKeyPair,
    our_signed_pre_key: &KeyPair,
    our_one_time_pre_key: Option<&KeyPair>,
    their_identity: &IdentityKey,
    their_base_key: &PublicKey,
) -> Result<(RootKey, ChainKey)> {
    let mut agreements = vec![
        our_signed_pre_key
            .private_key
            .calculate_agreement(their_identity.public_key())?,
        our_identity
            .private_key()
            .calculate_agreement(their_base_key)?,
        our_signed_pre_key
            .private_key
            .calculate_agreement(their_base_key)?,
    ];
    if let Some(one_time) = our_one_time_pre_key {
        agreements.push(one_time.private_key.calculate_agreement(their_base_key)?);
    }
    Ok(derive_initial_keys(&agreements))
}
