#![allow(dead_code, unused_imports)]

mod address;
mod cipher;
mod curve;
mod error;
mod identity;
mod message;
mod proto;
mod ratchet;
mod session;
mod state;
mod store;

pub use address::{DeviceId, PreKeyId, ProtocolAddress, SignedPreKeyId};
pub use cipher::{message_decrypt, message_encrypt};
pub use curve::{KeyPair, PublicKey};
pub use error::{Error, Result};
pub use identity::{IdentityKey, IdentityKeyPair};
pub use message::{CiphertextMessage, PreKeyMessage, RatchetMessage};
pub use session::process_prekey_bundle;
pub use state::{PreKeyBundle, PreKeyRecord, SessionRecord, SignedPreKeyRecord};
pub use store::CryptoStore;

#[cfg(test)]
mod characterization;
#[cfg(test)]
mod interop;
