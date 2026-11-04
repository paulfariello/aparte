use std::convert::TryFrom;

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use aes::Aes256;
use rand::{CryptoRng, Rng};

use super::address::{PreKeyId, ProtocolAddress};
use super::curve::{KeyPair, PublicKey};
use super::error::{Error, Result};
use super::message::{CiphertextMessage, PreKeyMessage, RatchetMessage, CURRENT_VERSION};
use super::ratchet::{ChainKey, MessageKeys, RootKey};
use super::session::process_prekey;
use super::state::{SessionRecord, SessionState, MAX_FORWARD_JUMPS, MAX_MESSAGE_KEYS};
use super::store::CryptoStore;

fn aes_cbc_encrypt(keys: &MessageKeys, plaintext: &[u8]) -> Vec<u8> {
    cbc::Encryptor::<Aes256>::new_from_slices(&*keys.cipher_key, &*keys.iv)
        .expect("message keys have fixed lengths")
        .encrypt_padded_vec::<Pkcs7>(plaintext)
}

fn aes_cbc_decrypt(keys: &MessageKeys, ciphertext: &[u8]) -> Result<Vec<u8>> {
    cbc::Decryptor::<Aes256>::new_from_slices(&*keys.cipher_key, &*keys.iv)
        .expect("message keys have fixed lengths")
        .decrypt_padded_vec::<Pkcs7>(ciphertext)
        .map_err(|_| Error::InvalidMessage("bad padding"))
}

fn session_not_found(address: &ProtocolAddress) -> Error {
    Error::SessionNotFound(address.to_string())
}

pub fn message_encrypt<S: CryptoStore>(
    plaintext: &[u8],
    remote_address: &ProtocolAddress,
    store: &mut S,
) -> Result<CiphertextMessage> {
    let mut record = store
        .load_session(remote_address)?
        .ok_or_else(|| session_not_found(remote_address))?;
    let state = record
        .session_state_mut()
        .ok_or_else(|| session_not_found(remote_address))?;

    let chain_key = state.sender_chain_key()?;
    let message_keys = chain_key.message_keys();
    let sender_ratchet_key = state.sender_ratchet_key()?;
    let previous_counter = state.previous_counter();
    let version = u8::try_from(state.session_version())
        .map_err(|_| Error::InvalidState("bad session version"))?;
    let local_identity = state.local_identity_key()?;
    let their_identity = state.remote_identity_key()?;

    let ciphertext = aes_cbc_encrypt(&message_keys, plaintext);
    let message = RatchetMessage::new(
        version,
        &*message_keys.mac_key,
        sender_ratchet_key,
        chain_key.index,
        previous_counter,
        &ciphertext,
        &local_identity,
        &their_identity,
    );

    let outgoing = match state.unacknowledged_pre_key_message_items()? {
        Some(items) => CiphertextMessage::PreKeyMessage(PreKeyMessage::new(
            version,
            state.local_registration_id(),
            items.pre_key_id,
            items.signed_pre_key_id,
            items.base_key,
            local_identity,
            message,
        )),
        None => CiphertextMessage::RatchetMessage(message),
    };

    state.set_sender_chain_key(&chain_key.next_chain_key()?)?;

    commit(store, remote_address, &record)?;
    Ok(outgoing)
}

/// Also returns the consumed one time pre key id so the caller can republish its bundle.
pub fn message_decrypt<S: CryptoStore, R: CryptoRng + Rng>(
    message: &CiphertextMessage,
    remote_address: &ProtocolAddress,
    store: &mut S,
    csprng: &mut R,
) -> Result<(Vec<u8>, Option<PreKeyId>)> {
    match message {
        CiphertextMessage::RatchetMessage(message) => {
            let mut record = store
                .load_session(remote_address)?
                .ok_or_else(|| session_not_found(remote_address))?;
            let plaintext = decrypt_with_record(&mut record, message, remote_address, csprng)?;
            commit(store, remote_address, &record)?;
            Ok((plaintext, None))
        }
        CiphertextMessage::PreKeyMessage(message) => {
            let mut record = store.load_session_or_default(remote_address)?;
            let used_pre_key = process_prekey(message, remote_address, &mut record, store)?;
            let plaintext =
                decrypt_with_record(&mut record, message.message(), remote_address, csprng)?;
            commit(store, remote_address, &record)?;
            if let Some(id) = used_pre_key {
                store.remove_pre_key(id)?;
            }
            Ok((plaintext, used_pre_key))
        }
    }
}

/// Persists a session after a successful encrypt or decrypt: trust is checked and the
/// remote identity saved only now, never on the strength of an unverified message.
fn commit<S: CryptoStore>(
    store: &mut S,
    remote_address: &ProtocolAddress,
    record: &SessionRecord,
) -> Result<()> {
    let their_identity = record
        .session_state()
        .ok_or(Error::InvalidState("missing session to commit"))?
        .remote_identity_key()?;
    if !store.save_identity_if_trusted(remote_address, &their_identity)? {
        return Err(Error::UntrustedIdentity(remote_address.to_string()));
    }
    store.store_session(remote_address, record)
}

/// Tries the current session then archived ones. Nothing is mutated until the
/// MAC and padding verified, so failed attempts need no copy of the state.
fn decrypt_with_record<R: CryptoRng + Rng>(
    record: &mut SessionRecord,
    message: &RatchetMessage,
    remote_address: &ProtocolAddress,
    csprng: &mut R,
) -> Result<Vec<u8>> {
    if let Some(current) = record.session_state_mut() {
        if let Some(plaintext) = attempt(current, message, remote_address, None, csprng)? {
            return Ok(plaintext);
        }
    }

    let mut promoted = None;
    for (index, candidate) in record.previous_session_states().enumerate() {
        let mut candidate = match candidate {
            Ok(candidate) => candidate,
            Err(err) => {
                log::warn!(
                    "Archived session skipped address={remote_address} index={index} error={err}"
                );
                continue;
            }
        };
        if let Some(plaintext) =
            attempt(&mut candidate, message, remote_address, Some(index), csprng)?
        {
            promoted = Some((index, candidate, plaintext));
            break;
        }
    }

    match promoted {
        Some((index, state, plaintext)) => {
            log::info!("Archived session promoted address={remote_address} index={index}");
            record.promote_old_session(index, state);
            Ok(plaintext)
        }
        None => Err(Error::InvalidMessage(
            "no session could decrypt the message",
        )),
    }
}

/// Broken local state must stay visible in the logs instead of passing for a forged message.
fn failure_level(err: &Error) -> log::Level {
    match err {
        Error::InvalidState(_) | Error::Store(_) => log::Level::Warn,
        _ => log::Level::Debug,
    }
}

/// A duplicate is final for every session, any other failure just moves on to the next one.
fn attempt<R: CryptoRng + Rng>(
    state: &mut SessionState,
    message: &RatchetMessage,
    remote_address: &ProtocolAddress,
    archived_index: Option<usize>,
    csprng: &mut R,
) -> Result<Option<Vec<u8>>> {
    match authenticate(state, message, csprng) {
        Ok(verified) => apply(state, message, verified).map(Some),
        Err(err @ Error::DuplicateMessage { .. }) => Err(err),
        Err(err) => {
            log::log!(
                failure_level(&err),
                "Session failed address={remote_address} archived_index={archived_index:?} error={err}"
            );
            Ok(None)
        }
    }
}

struct RatchetStep {
    root_key: RootKey,
    receiver_chain: ChainKey,
    previous_counter: u32,
    sender_ratchet_key: KeyPair,
    sender_chain: ChainKey,
}

enum ReceiverUpdate {
    ConsumeStoredKey,
    Advance {
        first_retained: Option<ChainKey>,
        next: ChainKey,
    },
}

struct Verified {
    ratchet_step: Option<RatchetStep>,
    receiver_update: ReceiverUpdate,
    plaintext: Vec<u8>,
}

/// Read only: the expensive part an unauthenticated sender can trigger is one
/// HMAC per skipped counter; skipped message keys are derived only after the MAC verified.
fn authenticate<R: CryptoRng + Rng>(
    state: &SessionState,
    message: &RatchetMessage,
    csprng: &mut R,
) -> Result<Verified> {
    if !state.has_sender_chain() {
        return Err(Error::InvalidState("session without sender chain"));
    }
    if message.message_version() != CURRENT_VERSION
        || state.session_version() != u32::from(CURRENT_VERSION)
    {
        return Err(Error::InvalidMessage("message version mismatch"));
    }

    let their_ratchet_key = message.sender_ratchet_key();
    let (chain_key, ratchet_step) = match state.get_receiver_chain_key(their_ratchet_key)? {
        Some(chain_key) => (chain_key, None),
        None => {
            let step = ratchet_step(state, their_ratchet_key, csprng)?;
            (step.receiver_chain.clone(), Some(step))
        }
    };

    let counter = message.counter();
    let (message_keys, receiver_update) = if chain_key.index > counter {
        let keys = state.peek_message_keys(their_ratchet_key, counter)?.ok_or(
            Error::DuplicateMessage {
                chain_index: chain_key.index,
                counter,
            },
        )?;
        (keys, ReceiverUpdate::ConsumeStoredKey)
    } else {
        let (target, first_retained) = advance_to(chain_key, counter)?;
        let next = target.next_chain_key()?;
        (
            target.message_keys(),
            ReceiverUpdate::Advance {
                first_retained,
                next,
            },
        )
    };

    let their_identity = state.remote_identity_key()?;
    let our_identity = state.local_identity_key()?;
    if !message.verify_mac(&their_identity, &our_identity, &*message_keys.mac_key) {
        return Err(Error::BadMac);
    }
    let plaintext = aes_cbc_decrypt(&message_keys, message.body())?;

    Ok(Verified {
        ratchet_step,
        receiver_update,
        plaintext,
    })
}

fn ratchet_step<R: CryptoRng + Rng>(
    state: &SessionState,
    their_ratchet_key: &PublicKey,
    csprng: &mut R,
) -> Result<RatchetStep> {
    let root_key = state.root_key()?;
    let our_ratchet_key = state.sender_ratchet_key_pair()?;
    let (receiver_root, receiver_chain) =
        root_key.create_chain(their_ratchet_key, &our_ratchet_key)?;

    let sender_ratchet_key = KeyPair::generate(csprng);
    let (root_key, sender_chain) =
        receiver_root.create_chain(their_ratchet_key, &sender_ratchet_key)?;

    Ok(RatchetStep {
        root_key,
        receiver_chain,
        previous_counter: state.sender_chain_key()?.index.saturating_sub(1),
        sender_ratchet_key,
        sender_chain,
    })
}

/// Returns the chain key at `counter` and, when keys get skipped, the chain key
/// of the oldest skipped counter that survives the per chain cap.
fn advance_to(chain_key: ChainKey, counter: u32) -> Result<(ChainKey, Option<ChainKey>)> {
    let chain_index = chain_key.index;
    if counter - chain_index > MAX_FORWARD_JUMPS {
        return Err(Error::TooFarAhead {
            chain_index,
            counter,
        });
    }
    let first_retained_index = counter
        .saturating_sub(MAX_MESSAGE_KEYS as u32)
        .max(chain_index);
    let mut chain = chain_key;
    let mut first_retained = None;
    while chain.index < counter {
        if chain.index == first_retained_index {
            first_retained = Some(chain.clone());
        }
        chain = chain.next_chain_key()?;
    }
    Ok((chain, first_retained))
}

/// Same mutation order as libsignal v0.20 so records stay byte identical. It only
/// fails on invariants `authenticate` already established, hence never on input.
fn apply(
    state: &mut SessionState,
    message: &RatchetMessage,
    verified: Verified,
) -> Result<Vec<u8>> {
    let their_ratchet_key = message.sender_ratchet_key();
    if let Some(step) = verified.ratchet_step {
        state.set_root_key(&step.root_key);
        state.add_receiver_chain(their_ratchet_key, &step.receiver_chain);
        state.set_previous_counter(step.previous_counter);
        state.set_sender_chain(&step.sender_ratchet_key, &step.sender_chain);
    }
    match verified.receiver_update {
        ReceiverUpdate::ConsumeStoredKey => {
            state.discard_message_keys(their_ratchet_key, message.counter());
        }
        ReceiverUpdate::Advance {
            first_retained,
            next,
        } => {
            if let Some(first) = first_retained {
                state.store_skipped_message_keys(their_ratchet_key, first, message.counter())?;
            }
            state.set_receiver_chain_key(their_ratchet_key, &next)?;
        }
    }
    state.clear_unacknowledged_pre_key_message();
    Ok(verified.plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_faults_are_logged_louder_than_rejected_input() {
        assert_eq!(failure_level(&Error::InvalidState("x")), log::Level::Warn);
        assert_eq!(failure_level(&Error::Store("x".into())), log::Level::Warn);
        assert_eq!(failure_level(&Error::BadMac), log::Level::Debug);
        assert_eq!(
            failure_level(&Error::InvalidMessage("bad padding")),
            log::Level::Debug
        );
    }
}
