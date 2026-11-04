#![allow(dead_code, unused_imports)]

mod address;
mod curve;
mod error;
mod identity;
mod message;
mod proto;

pub use address::{DeviceId, PreKeyId, ProtocolAddress, SignedPreKeyId};
pub use curve::{KeyPair, PublicKey};
pub use error::{Error, Result};
pub use identity::{IdentityKey, IdentityKeyPair};
pub use message::{CiphertextMessage, PreKeyMessage, RatchetMessage};

#[cfg(test)]
mod characterization;
