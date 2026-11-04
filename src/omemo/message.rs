use std::convert::TryFrom;

use hmac::{Hmac, KeyInit, Mac};
use prost::Message;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use super::address::{PreKeyId, SignedPreKeyId};
use super::curve::PublicKey;
use super::error::{Error, Result};
use super::identity::IdentityKey;
use super::proto;

pub const CURRENT_VERSION: u8 = 3;
const MAC_LEN: usize = 8;

fn version_byte(version: u8) -> u8 {
    (version << 4) | CURRENT_VERSION
}

fn check_version(byte: u8) -> Result<u8> {
    let version = byte >> 4;
    if version == CURRENT_VERSION {
        Ok(version)
    } else {
        Err(Error::InvalidMessage("unsupported message version"))
    }
}

fn mac(mac_key: &[u8], sender: &IdentityKey, receiver: &IdentityKey, body: &[u8]) -> [u8; MAC_LEN] {
    let mut hmac = Hmac::<Sha256>::new_from_slice(mac_key).expect("HMAC accepts any key length");
    hmac.update(&sender.serialize());
    hmac.update(&receiver.serialize());
    hmac.update(body);
    let full = hmac.finalize().into_bytes();
    let mut truncated = [0u8; MAC_LEN];
    truncated.copy_from_slice(&full[..MAC_LEN]);
    truncated
}

#[derive(Clone, Debug)]
pub struct RatchetMessage {
    message_version: u8,
    sender_ratchet_key: PublicKey,
    counter: u32,
    body: Box<[u8]>,
    serialized: Box<[u8]>,
}

impl RatchetMessage {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        message_version: u8,
        mac_key: &[u8],
        sender_ratchet_key: PublicKey,
        counter: u32,
        previous_counter: u32,
        body: &[u8],
        sender_identity_key: &IdentityKey,
        receiver_identity_key: &IdentityKey,
    ) -> Self {
        let structure = proto::RatchetMessageStructure {
            ratchet_key: Some(sender_ratchet_key.serialize().to_vec()),
            counter: Some(counter),
            previous_counter: Some(previous_counter),
            ciphertext: Some(body.to_vec()),
        };
        let mut serialized = Vec::with_capacity(1 + structure.encoded_len() + MAC_LEN);
        serialized.push(version_byte(message_version));
        structure
            .encode(&mut serialized)
            .expect("Vec grows as needed");
        let tag = mac(
            mac_key,
            sender_identity_key,
            receiver_identity_key,
            &serialized,
        );
        serialized.extend_from_slice(&tag);
        Self {
            message_version,
            sender_ratchet_key,
            counter,
            body: body.into(),
            serialized: serialized.into_boxed_slice(),
        }
    }

    pub fn message_version(&self) -> u8 {
        self.message_version
    }

    pub fn sender_ratchet_key(&self) -> &PublicKey {
        &self.sender_ratchet_key
    }

    pub fn counter(&self) -> u32 {
        self.counter
    }
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn serialized(&self) -> &[u8] {
        &self.serialized
    }

    pub fn verify_mac(
        &self,
        sender_identity_key: &IdentityKey,
        receiver_identity_key: &IdentityKey,
        mac_key: &[u8],
    ) -> bool {
        let (body, received) = self.serialized.split_at(self.serialized.len() - MAC_LEN);
        let expected = mac(mac_key, sender_identity_key, receiver_identity_key, body);
        expected.ct_eq(received).into()
    }
}

impl TryFrom<&[u8]> for RatchetMessage {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self> {
        if bytes.len() <= 1 + MAC_LEN {
            return Err(Error::InvalidMessage("message too short"));
        }
        let message_version = check_version(bytes[0])?;
        let structure = proto::RatchetMessageStructure::decode(&bytes[1..bytes.len() - MAC_LEN])
            .map_err(|_| Error::InvalidMessage("bad protobuf"))?;
        let sender_ratchet_key = structure
            .ratchet_key
            .as_deref()
            .ok_or(Error::InvalidMessage("missing ratchet key"))
            .and_then(PublicKey::deserialize)?;
        Ok(Self {
            message_version,
            sender_ratchet_key,
            counter: structure
                .counter
                .ok_or(Error::InvalidMessage("missing counter"))?,
            body: structure
                .ciphertext
                .ok_or(Error::InvalidMessage("missing ciphertext"))?
                .into(),
            serialized: bytes.into(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct PreKeyMessage {
    message_version: u8,
    registration_id: u32,
    pre_key_id: Option<PreKeyId>,
    signed_pre_key_id: SignedPreKeyId,
    base_key: PublicKey,
    identity_key: IdentityKey,
    message: RatchetMessage,
    serialized: Box<[u8]>,
}

impl PreKeyMessage {
    pub fn new(
        message_version: u8,
        registration_id: u32,
        pre_key_id: Option<PreKeyId>,
        signed_pre_key_id: SignedPreKeyId,
        base_key: PublicKey,
        identity_key: IdentityKey,
        message: RatchetMessage,
    ) -> Self {
        let structure = proto::PreKeyMessageStructure {
            registration_id: Some(registration_id),
            pre_key_id: pre_key_id.map(u32::from),
            signed_pre_key_id: Some(signed_pre_key_id.into()),
            base_key: Some(base_key.serialize().to_vec()),
            identity_key: Some(identity_key.serialize().to_vec()),
            message: Some(message.serialized().to_vec()),
        };
        let mut serialized = Vec::with_capacity(1 + structure.encoded_len());
        serialized.push(version_byte(message_version));
        structure
            .encode(&mut serialized)
            .expect("Vec grows as needed");
        Self {
            message_version,
            registration_id,
            pre_key_id,
            signed_pre_key_id,
            base_key,
            identity_key,
            message,
            serialized: serialized.into_boxed_slice(),
        }
    }

    pub fn message_version(&self) -> u8 {
        self.message_version
    }

    pub fn registration_id(&self) -> u32 {
        self.registration_id
    }

    pub fn pre_key_id(&self) -> Option<PreKeyId> {
        self.pre_key_id
    }

    pub fn signed_pre_key_id(&self) -> SignedPreKeyId {
        self.signed_pre_key_id
    }

    pub fn base_key(&self) -> &PublicKey {
        &self.base_key
    }

    pub fn identity_key(&self) -> &IdentityKey {
        &self.identity_key
    }

    pub fn message(&self) -> &RatchetMessage {
        &self.message
    }

    pub fn serialized(&self) -> &[u8] {
        &self.serialized
    }
}

impl TryFrom<&[u8]> for PreKeyMessage {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self> {
        let first = *bytes
            .first()
            .ok_or(Error::InvalidMessage("empty message"))?;
        let message_version = check_version(first)?;
        let structure = proto::PreKeyMessageStructure::decode(&bytes[1..])
            .map_err(|_| Error::InvalidMessage("bad protobuf"))?;
        let missing = |what| Error::InvalidMessage(what);
        Ok(Self {
            message_version,
            registration_id: structure.registration_id.unwrap_or(0),
            pre_key_id: structure.pre_key_id.map(PreKeyId::from),
            signed_pre_key_id: structure
                .signed_pre_key_id
                .map(SignedPreKeyId::from)
                .ok_or_else(|| missing("missing signed pre key id"))?,
            base_key: PublicKey::deserialize(
                structure
                    .base_key
                    .as_deref()
                    .ok_or_else(|| missing("missing base key"))?,
            )?,
            identity_key: IdentityKey::decode(
                structure
                    .identity_key
                    .as_deref()
                    .ok_or_else(|| missing("missing identity key"))?,
            )?,
            message: RatchetMessage::try_from(
                structure
                    .message
                    .as_deref()
                    .ok_or_else(|| missing("missing inner message"))?,
            )?,
            serialized: bytes.into(),
        })
    }
}

#[derive(Clone, Debug)]
pub enum CiphertextMessage {
    RatchetMessage(RatchetMessage),
    PreKeyMessage(PreKeyMessage),
}

impl CiphertextMessage {
    pub fn parse(prekey: bool, bytes: &[u8]) -> Result<Self> {
        Ok(if prekey {
            Self::PreKeyMessage(PreKeyMessage::try_from(bytes)?)
        } else {
            Self::RatchetMessage(RatchetMessage::try_from(bytes)?)
        })
    }

    pub fn is_prekey(&self) -> bool {
        matches!(self, Self::PreKeyMessage(_))
    }

    pub fn serialized(&self) -> &[u8] {
        match self {
            Self::RatchetMessage(message) => message.serialized(),
            Self::PreKeyMessage(message) => message.serialized(),
        }
    }
}
