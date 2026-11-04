use std::convert::TryFrom;

use prost::Message;
use rand::{CryptoRng, Rng};

use super::curve::{KeyPair, PrivateKey, PublicKey};
use super::error::{Error, Result};
use super::proto;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct IdentityKey(PublicKey);

impl IdentityKey {
    pub fn new(public_key: PublicKey) -> Self {
        Self(public_key)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        PublicKey::deserialize(bytes).map(Self)
    }

    pub fn serialize(&self) -> [u8; 33] {
        self.0.serialize()
    }

    pub fn public_key(&self) -> &PublicKey {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub struct IdentityKeyPair {
    identity_key: IdentityKey,
    private_key: PrivateKey,
}

impl IdentityKeyPair {
    pub fn generate<R: CryptoRng + Rng>(csprng: &mut R) -> Self {
        KeyPair::generate(csprng).into()
    }

    pub fn identity_key(&self) -> &IdentityKey {
        &self.identity_key
    }

    pub fn public_key(&self) -> &PublicKey {
        self.identity_key.public_key()
    }

    pub fn private_key(&self) -> &PrivateKey {
        &self.private_key
    }

    pub fn serialize(&self) -> Box<[u8]> {
        proto::IdentityKeyPairStructure {
            public_key: self.public_key().serialize().to_vec(),
            private_key: self.private_key.serialize(),
        }
        .encode_to_vec()
        .into_boxed_slice()
    }
}

impl From<KeyPair> for IdentityKeyPair {
    fn from(pair: KeyPair) -> Self {
        Self {
            identity_key: IdentityKey::new(pair.public_key),
            private_key: pair.private_key,
        }
    }
}

impl TryFrom<&[u8]> for IdentityKeyPair {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self> {
        let structure = proto::IdentityKeyPairStructure::decode(bytes)
            .map_err(|_| Error::InvalidKey("bad identity key pair encoding"))?;
        Ok(Self {
            identity_key: IdentityKey::decode(&structure.public_key)?,
            private_key: PrivateKey::deserialize(&structure.private_key)?,
        })
    }
}
