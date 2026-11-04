#![allow(dead_code, unused_imports)]

mod address;
mod curve;
mod error;

pub use address::{DeviceId, PreKeyId, ProtocolAddress, SignedPreKeyId};
pub use curve::{KeyPair, PublicKey};
pub use error::{Error, Result};

#[cfg(test)]
mod characterization;
