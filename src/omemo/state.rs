use std::convert::TryInto;

use prost::Message;
use rand::{CryptoRng, Rng};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::address::{PreKeyId, SignedPreKeyId};
use super::curve::{KeyPair, PrivateKey, PublicKey};
use super::error::{Error, Result};
use super::identity::{IdentityKey, IdentityKeyPair};
use super::proto;
use super::ratchet::{ChainKey, MessageKeys, RootKey};

pub(super) const MAX_FORWARD_JUMPS: u32 = 25_000;
pub(super) const MAX_MESSAGE_KEYS: usize = 2000;
const MAX_RECEIVER_CHAINS: usize = 5;
const ARCHIVED_STATES_MAX_LENGTH: usize = 40;

fn array<const N: usize>(bytes: &[u8], what: &'static str) -> Result<[u8; N]> {
    bytes.try_into().map_err(|_| Error::InvalidState(what))
}

fn chain_key_of(chain: &proto::Chain) -> Result<ChainKey> {
    let stored = chain
        .chain_key
        .as_ref()
        .ok_or(Error::InvalidState("missing chain key"))?;
    Ok(ChainKey {
        key: Zeroizing::new(array(&stored.key, "bad chain key length")?),
        index: stored.index,
    })
}

fn stored_chain_key(chain_key: &ChainKey) -> proto::ChainKey {
    proto::ChainKey {
        index: chain_key.index,
        key: chain_key.key.to_vec(),
    }
}

fn message_keys_of(stored: &proto::MessageKey) -> Result<MessageKeys> {
    Ok(MessageKeys {
        cipher_key: Zeroizing::new(array(&stored.cipher_key, "bad cipher key length")?),
        mac_key: Zeroizing::new(array(&stored.mac_key, "bad mac key length")?),
        iv: Zeroizing::new(array(&stored.iv, "bad iv length")?),
    })
}

pub struct UnacknowledgedPreKeyMessageItems {
    pub pre_key_id: Option<PreKeyId>,
    pub signed_pre_key_id: SignedPreKeyId,
    pub base_key: PublicKey,
}

#[derive(Clone)]
pub struct SessionState {
    session: proto::SessionStructure,
}

impl SessionState {
    pub fn new_initial(
        version: u8,
        local_identity: &IdentityKey,
        remote_identity: &IdentityKey,
        root_key: &RootKey,
        alice_base_key: &PublicKey,
        local_registration_id: u32,
        remote_registration_id: u32,
    ) -> Self {
        Self {
            session: proto::SessionStructure {
                session_version: version.into(),
                local_identity_public: local_identity.serialize().to_vec(),
                remote_identity_public: remote_identity.serialize().to_vec(),
                root_key: root_key.key.to_vec(),
                alice_base_key: alice_base_key.serialize().to_vec(),
                local_registration_id,
                remote_registration_id,
                ..Default::default()
            },
        }
    }

    pub fn session_version(&self) -> u32 {
        match self.session.session_version {
            0 => 2,
            version => version,
        }
    }

    pub fn alice_base_key(&self) -> &[u8] {
        &self.session.alice_base_key
    }

    pub fn local_identity_key(&self) -> Result<IdentityKey> {
        IdentityKey::decode(&self.session.local_identity_public)
    }

    pub fn remote_identity_key(&self) -> Result<IdentityKey> {
        IdentityKey::decode(&self.session.remote_identity_public)
    }

    pub fn previous_counter(&self) -> u32 {
        self.session.previous_counter
    }

    pub fn set_previous_counter(&mut self, counter: u32) {
        self.session.previous_counter = counter;
    }

    pub fn root_key(&self) -> Result<RootKey> {
        Ok(RootKey {
            key: Zeroizing::new(array(&self.session.root_key, "bad root key length")?),
        })
    }

    pub fn set_root_key(&mut self, root_key: &RootKey) {
        self.session.root_key = root_key.key.to_vec();
    }

    pub fn local_registration_id(&self) -> u32 {
        self.session.local_registration_id
    }

    pub fn has_sender_chain(&self) -> bool {
        self.session.sender_chain.is_some()
    }

    fn sender_chain(&self) -> Result<&proto::Chain> {
        self.session
            .sender_chain
            .as_ref()
            .ok_or(Error::InvalidState("missing sender chain"))
    }

    pub fn sender_ratchet_key(&self) -> Result<PublicKey> {
        PublicKey::deserialize(&self.sender_chain()?.sender_ratchet_key)
    }

    pub fn sender_ratchet_key_pair(&self) -> Result<KeyPair> {
        let chain = self.sender_chain()?;
        Ok(KeyPair::new(
            PublicKey::deserialize(&chain.sender_ratchet_key)?,
            PrivateKey::deserialize(&chain.sender_ratchet_key_private)?,
        ))
    }

    pub fn sender_chain_key(&self) -> Result<ChainKey> {
        chain_key_of(self.sender_chain()?)
    }

    pub fn set_sender_chain_key(&mut self, chain_key: &ChainKey) -> Result<()> {
        self.session
            .sender_chain
            .as_mut()
            .ok_or(Error::InvalidState("missing sender chain"))?
            .chain_key = Some(stored_chain_key(chain_key));
        Ok(())
    }

    pub fn set_sender_chain(&mut self, ratchet_key: &KeyPair, chain_key: &ChainKey) {
        self.session.sender_chain = Some(proto::Chain {
            sender_ratchet_key: ratchet_key.public_key.serialize().to_vec(),
            sender_ratchet_key_private: ratchet_key.private_key.serialize(),
            chain_key: Some(stored_chain_key(chain_key)),
            message_keys: Vec::new(),
        });
    }

    fn receiver_chain_index(&self, sender: &PublicKey) -> Option<usize> {
        let wanted = sender.serialize();
        self.session
            .receiver_chains
            .iter()
            .position(|chain| bool::from(chain.sender_ratchet_key.ct_eq(&wanted[..])))
    }

    pub fn get_receiver_chain_key(&self, sender: &PublicKey) -> Result<Option<ChainKey>> {
        self.receiver_chain_index(sender)
            .map(|index| chain_key_of(&self.session.receiver_chains[index]))
            .transpose()
    }

    pub fn add_receiver_chain(&mut self, sender: &PublicKey, chain_key: &ChainKey) {
        self.session.receiver_chains.push(proto::Chain {
            sender_ratchet_key: sender.serialize().to_vec(),
            sender_ratchet_key_private: Vec::new(),
            chain_key: Some(stored_chain_key(chain_key)),
            message_keys: Vec::new(),
        });
        if self.session.receiver_chains.len() > MAX_RECEIVER_CHAINS {
            self.session.receiver_chains.remove(0);
        }
    }

    pub fn set_receiver_chain_key(
        &mut self,
        sender: &PublicKey,
        chain_key: &ChainKey,
    ) -> Result<()> {
        let index = self
            .receiver_chain_index(sender)
            .ok_or(Error::InvalidState("missing receiver chain"))?;
        self.session.receiver_chains[index].chain_key = Some(stored_chain_key(chain_key));
        Ok(())
    }

    fn stored_message_key_position(
        &self,
        sender: &PublicKey,
        counter: u32,
    ) -> Option<(usize, usize)> {
        let chain = self.receiver_chain_index(sender)?;
        let position = self.session.receiver_chains[chain]
            .message_keys
            .iter()
            .position(|k| k.index == counter)?;
        Some((chain, position))
    }

    pub fn peek_message_keys(
        &self,
        sender: &PublicKey,
        counter: u32,
    ) -> Result<Option<MessageKeys>> {
        self.stored_message_key_position(sender, counter)
            .map(|(chain, position)| {
                message_keys_of(&self.session.receiver_chains[chain].message_keys[position])
            })
            .transpose()
    }

    pub fn discard_message_keys(&mut self, sender: &PublicKey, counter: u32) {
        if let Some((chain, position)) = self.stored_message_key_position(sender, counter) {
            self.session.receiver_chains[chain]
                .message_keys
                .remove(position);
        }
    }

    /// Stores the keys of counters `from.index..until`, newest first like libsignal,
    /// keeping at most MAX_MESSAGE_KEYS per chain by dropping the oldest.
    pub fn store_skipped_message_keys(
        &mut self,
        sender: &PublicKey,
        from: ChainKey,
        until: u32,
    ) -> Result<()> {
        let index = self
            .receiver_chain_index(sender)
            .ok_or(Error::InvalidState("missing receiver chain"))?;
        let mut keys = Vec::with_capacity(MAX_MESSAGE_KEYS);
        let mut chain = from;
        while chain.index < until {
            let derived = chain.message_keys();
            keys.push(proto::MessageKey {
                index: chain.index,
                cipher_key: derived.cipher_key.to_vec(),
                mac_key: derived.mac_key.to_vec(),
                iv: derived.iv.to_vec(),
            });
            chain = chain.next_chain_key()?;
        }
        keys.reverse();
        let stored = &mut self.session.receiver_chains[index].message_keys;
        let room = MAX_MESSAGE_KEYS.saturating_sub(keys.len());
        keys.extend(stored.drain(..).take(room));
        keys.truncate(MAX_MESSAGE_KEYS);
        *stored = keys;
        Ok(())
    }

    pub fn set_unacknowledged_pre_key_message(
        &mut self,
        pre_key_id: Option<PreKeyId>,
        signed_pre_key_id: SignedPreKeyId,
        base_key: &PublicKey,
    ) {
        self.session.pending_pre_key = Some(proto::PendingPreKey {
            pre_key_id: pre_key_id.map_or(0, u32::from),
            signed_pre_key_id: u32::from(signed_pre_key_id) as i32,
            base_key: base_key.serialize().to_vec(),
        });
    }

    pub fn unacknowledged_pre_key_message_items(
        &self,
    ) -> Result<Option<UnacknowledgedPreKeyMessageItems>> {
        self.session
            .pending_pre_key
            .as_ref()
            .map(|pending| {
                Ok(UnacknowledgedPreKeyMessageItems {
                    pre_key_id: match pending.pre_key_id {
                        0 => None,
                        id => Some(id.into()),
                    },
                    signed_pre_key_id: (pending.signed_pre_key_id as u32).into(),
                    base_key: PublicKey::deserialize(&pending.base_key)?,
                })
            })
            .transpose()
    }

    pub fn clear_unacknowledged_pre_key_message(&mut self) {
        self.session.pending_pre_key = None;
    }
}

#[derive(Clone, Default)]
pub struct SessionRecord {
    current_session: Option<SessionState>,
    previous_sessions: Vec<Vec<u8>>,
}

impl SessionRecord {
    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        let record = proto::RecordStructure::decode(bytes)
            .map_err(|_| Error::InvalidState("bad session record encoding"))?;
        Ok(Self {
            current_session: record
                .current_session
                .map(|session| SessionState { session }),
            previous_sessions: record.previous_sessions,
        })
    }

    pub fn serialize(&self) -> Vec<u8> {
        proto::RecordStructure {
            current_session: self.current_session.as_ref().map(|s| s.session.clone()),
            previous_sessions: self.previous_sessions.clone(),
        }
        .encode_to_vec()
    }

    /// Undecodable archived sessions cannot match and are skipped.
    pub fn has_session_state(&self, version: u32, alice_base_key: &[u8]) -> bool {
        let matches = |state: &SessionState| {
            state.session_version() == version
                && bool::from(alice_base_key.ct_eq(state.alice_base_key()))
        };
        self.current_session.as_ref().is_some_and(matches)
            || self
                .previous_session_states()
                .any(|previous| previous.is_ok_and(|state| matches(&state)))
    }

    pub fn session_state(&self) -> Option<&SessionState> {
        self.current_session.as_ref()
    }

    pub fn session_state_mut(&mut self) -> Option<&mut SessionState> {
        self.current_session.as_mut()
    }

    pub fn previous_session_states(&self) -> impl Iterator<Item = Result<SessionState>> + '_ {
        self.previous_sessions.iter().map(|bytes| {
            proto::SessionStructure::decode(bytes.as_slice())
                .map(|session| SessionState { session })
                .map_err(|_| Error::InvalidState("bad archived session encoding"))
        })
    }

    pub fn promote_old_session(&mut self, old_session: usize, updated: SessionState) {
        self.previous_sessions.remove(old_session);
        self.promote_state(updated);
    }

    pub fn promote_state(&mut self, state: SessionState) {
        if let Some(current) = self.current_session.take() {
            if self.previous_sessions.len() >= ARCHIVED_STATES_MAX_LENGTH {
                self.previous_sessions.pop();
            }
            self.previous_sessions
                .insert(0, current.session.encode_to_vec());
        }
        self.current_session = Some(state);
    }
}

#[derive(Clone, Debug)]
pub struct PreKeyRecord {
    pub id: PreKeyId,
    pub key_pair: KeyPair,
}

impl PreKeyRecord {
    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        let record = proto::PreKeyRecordStructure::decode(bytes)
            .map_err(|_| Error::InvalidState("bad pre key encoding"))?;
        Ok(Self {
            id: record.id.into(),
            key_pair: KeyPair::new(
                PublicKey::deserialize(&record.public_key)?,
                PrivateKey::deserialize(&record.private_key)?,
            ),
        })
    }

    pub fn serialize(&self) -> Vec<u8> {
        proto::PreKeyRecordStructure {
            id: self.id.into(),
            public_key: self.key_pair.public_key.serialize().to_vec(),
            private_key: self.key_pair.private_key.serialize(),
        }
        .encode_to_vec()
    }
}

#[derive(Clone, Debug)]
pub struct SignedPreKeyRecord {
    pub id: SignedPreKeyId,
    pub timestamp: u64,
    pub key_pair: KeyPair,
    pub signature: Vec<u8>,
}

impl SignedPreKeyRecord {
    pub fn generate<R: CryptoRng + Rng>(
        id: SignedPreKeyId,
        timestamp: u64,
        identity: &IdentityKeyPair,
        csprng: &mut R,
    ) -> Self {
        let key_pair = KeyPair::generate(csprng);
        let signature = identity
            .private_key()
            .calculate_signature(&key_pair.public_key.serialize(), csprng)
            .to_vec();
        Self {
            id,
            timestamp,
            key_pair,
            signature,
        }
    }

    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        let record = proto::SignedPreKeyRecordStructure::decode(bytes)
            .map_err(|_| Error::InvalidState("bad signed pre key encoding"))?;
        Ok(Self {
            id: record.id.into(),
            timestamp: record.timestamp,
            key_pair: KeyPair::new(
                PublicKey::deserialize(&record.public_key)?,
                PrivateKey::deserialize(&record.private_key)?,
            ),
            signature: record.signature,
        })
    }

    pub fn serialize(&self) -> Vec<u8> {
        proto::SignedPreKeyRecordStructure {
            id: self.id.into(),
            public_key: self.key_pair.public_key.serialize().to_vec(),
            private_key: self.key_pair.private_key.serialize(),
            signature: self.signature.clone(),
            timestamp: self.timestamp,
        }
        .encode_to_vec()
    }
}

#[derive(Clone, Debug)]
pub struct PreKeyBundle {
    pub pre_key: Option<(PreKeyId, PublicKey)>,
    pub signed_pre_key_id: SignedPreKeyId,
    pub signed_pre_key_public: PublicKey,
    pub signed_pre_key_signature: Vec<u8>,
    pub identity_key: IdentityKey,
}
