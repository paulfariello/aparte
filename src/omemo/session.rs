use rand::{CryptoRng, Rng};

use super::address::{PreKeyId, ProtocolAddress};
use super::curve::KeyPair;
use super::error::{Error, Result};
use super::identity::IdentityKey;
use super::message::{PreKeyMessage, CURRENT_VERSION};
use super::ratchet::{derive_alice_keys, derive_bob_keys};
use super::state::{PreKeyBundle, SessionRecord, SessionState};
use super::store::CryptoStore;

pub fn process_prekey_bundle<S: CryptoStore, R: CryptoRng + Rng>(
    remote_address: &ProtocolAddress,
    store: &mut S,
    bundle: &PreKeyBundle,
    csprng: &mut R,
) -> Result<()> {
    let their_identity = &bundle.identity_key;
    store.ensure_trusted(remote_address, their_identity)?;

    if !their_identity.public_key().verify_signature(
        &bundle.signed_pre_key_public.serialize(),
        &bundle.signed_pre_key_signature,
    ) {
        return Err(Error::InvalidSignature);
    }

    let mut record = store.load_session_or_default(remote_address)?;

    let (our_identity, our_registration_id) = store.get_identity_key_pair_and_registration_id()?;
    let our_base_key = KeyPair::generate(csprng);
    let their_signed_pre_key = &bundle.signed_pre_key_public;
    let their_one_time_pre_key = bundle.pre_key.as_ref().map(|(_, key)| key);

    let (root_key, chain_key) = derive_alice_keys(
        &our_identity,
        &our_base_key,
        their_identity,
        their_signed_pre_key,
        their_one_time_pre_key,
    )?;

    let sending_ratchet_key = KeyPair::generate(csprng);
    let (sending_root_key, sending_chain_key) =
        root_key.create_chain(their_signed_pre_key, &sending_ratchet_key)?;

    let mut state = SessionState::new_initial(
        CURRENT_VERSION,
        our_identity.identity_key(),
        their_identity,
        &sending_root_key,
        &our_base_key.public_key,
        our_registration_id,
        0, // libsignal v0.20 leaves the initiator's remote registration id unset
    );
    state.add_receiver_chain(their_signed_pre_key, &chain_key);
    state.set_sender_chain(&sending_ratchet_key, &sending_chain_key);
    state.set_unacknowledged_pre_key_message(
        bundle.pre_key.map(|(id, _)| id),
        bundle.signed_pre_key_id,
        &our_base_key.public_key,
    );

    record.promote_state(state);

    store.save_identity(remote_address, their_identity)?;
    store.store_session(remote_address, &record)?;
    log::debug!(
        "Session initiated address={remote_address} signed_pre_key_id={} pre_key_used={}",
        bundle.signed_pre_key_id,
        their_one_time_pre_key.is_some()
    );
    Ok(())
}

/// Returns the one time pre key the caller must delete once the message decrypted.
pub(super) fn process_prekey<S: CryptoStore>(
    message: &PreKeyMessage,
    remote_address: &ProtocolAddress,
    record: &mut SessionRecord,
    store: &mut S,
) -> Result<Option<PreKeyId>> {
    let their_identity: &IdentityKey = message.identity_key();

    store.ensure_trusted(remote_address, their_identity)?;

    let version = u32::from(message.message_version());
    let base_key = message.base_key();
    if record.has_session_state(version, &base_key.serialize()) {
        log::debug!("Pre key message for known session address={remote_address}");
        return Ok(None);
    }

    let our_signed_pre_key = store
        .get_signed_pre_key(message.signed_pre_key_id())?
        .key_pair;
    let our_one_time_pre_key = message
        .pre_key_id()
        .map(|id| store.get_pre_key(id).map(|record| record.key_pair))
        .transpose()?;

    let (our_identity, our_registration_id) = store.get_identity_key_pair_and_registration_id()?;
    let (root_key, chain_key) = derive_bob_keys(
        &our_identity,
        &our_signed_pre_key,
        our_one_time_pre_key.as_ref(),
        their_identity,
        base_key,
    )?;

    let mut state = SessionState::new_initial(
        CURRENT_VERSION,
        our_identity.identity_key(),
        their_identity,
        &root_key,
        base_key,
        our_registration_id,
        message.registration_id(),
    );
    state.set_sender_chain(&our_signed_pre_key, &chain_key);

    record.promote_state(state);
    log::debug!(
        "Session accepted address={remote_address} signed_pre_key_id={} pre_key_id={:?}",
        message.signed_pre_key_id(),
        message.pre_key_id()
    );
    Ok(message.pre_key_id())
}
