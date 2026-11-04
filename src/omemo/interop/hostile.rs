//! Forged, replayed and corrupted inputs: each must be rejected, or tolerated,
//! without touching persisted state and within bounded work.

use prost::Message;

use super::super::message::{PreKeyMessage, RatchetMessage};
use super::super::proto;
use super::super::ratchet::work;
use super::super::state::{MAX_FORWARD_JUMPS, MAX_MESSAGE_KEYS};
use super::*;

fn key_of(address: &Address) -> String {
    native_addr(address).to_string()
}

fn mallory_bundle() -> Bundle {
    Native::generate("mallory@example.org", 333).bundle()
}

fn foreign_public_key() -> native::PublicKey {
    native::PublicKey::deserialize(&mallory_bundle().signed_pre_key).unwrap()
}

fn ratchet_key_of(msg: &Msg) -> native::PublicKey {
    *RatchetMessage::try_from(msg.bytes.as_slice())
        .unwrap()
        .sender_ratchet_key()
}

/// A message no session can authenticate: the MAC key is unknown to the sender too.
fn forged(ratchet_key: native::PublicKey, counter: u32) -> Msg {
    let identity = native::IdentityKey::decode(&mallory_bundle().identity).unwrap();
    let message = RatchetMessage::new(
        3,
        &[0x42; 32],
        ratchet_key,
        counter,
        0,
        &[0u8; 16],
        &identity,
        &identity,
    );
    Msg {
        prekey: false,
        bytes: message.serialized().to_vec(),
    }
}

fn with_bad_inner_mac(msg: &Msg) -> Msg {
    let genuine = PreKeyMessage::try_from(msg.bytes.as_slice()).unwrap();
    let mut inner = genuine.message().serialized().to_vec();
    *inner.last_mut().unwrap() ^= 0x01;
    let tampered = PreKeyMessage::new(
        genuine.message_version(),
        genuine.registration_id(),
        genuine.pre_key_id(),
        genuine.signed_pre_key_id(),
        *genuine.base_key(),
        *genuine.identity_key(),
        RatchetMessage::try_from(inner.as_slice()).unwrap(),
    );
    Msg {
        prekey: true,
        bytes: tampered.serialized().to_vec(),
    }
}

/// Alice ends with a current session plus the archived one Bob replaced; returns
/// Bob's message delivered on the old session and one still in flight on it.
fn alice_with_archived_session() -> (Native, Native, Msg, Msg) {
    let (mut alice, mut bob) = connected::<Native, Native>();
    assert_eq!(send(&mut alice, &mut bob, b"first"), b"first");
    let delivered = bob.encrypt(&alice.address(), b"reply");
    assert_eq!(alice.decrypt(&bob.address(), &delivered).unwrap(), b"reply");
    let in_flight = bob.encrypt(&alice.address(), b"late on old session");

    bob.start_session(&alice.address(), &alice.bundle())
        .expect("bob restarts the session");
    let restart = bob.encrypt(&alice.address(), b"restart");
    assert!(restart.prekey);
    assert_eq!(alice.decrypt(&bob.address(), &restart).unwrap(), b"restart");
    (alice, bob, delivered, in_flight)
}

fn assert_rejected_untouched(receiver: &mut Native, from: &Address, attack: &Msg) {
    let before = receiver.store.sessions.clone();
    assert!(receiver.decrypt(from, attack).is_err());
    assert_eq!(receiver.store.sessions, before);
}

#[test]
fn rejected_forward_jump_on_a_new_ratchet_key_derives_no_skipped_keys() {
    let (alice, mut bob) = established::<Native, Native>();

    let attack = forged(foreign_public_key(), MAX_FORWARD_JUMPS);
    work::take();
    assert_rejected_untouched(&mut bob, &alice.address(), &attack);

    let (chain_steps, message_keys) = work::take();
    assert_eq!(
        message_keys, 1,
        "only the target counter's keys before the MAC"
    );
    assert!(chain_steps <= u64::from(MAX_FORWARD_JUMPS) + 1);
}

#[test]
fn rejected_forward_jump_on_a_known_chain_leaves_state_untouched() {
    let (mut alice, mut bob) = established::<Native, Native>();
    let genuine = alice.encrypt(&bob.address(), b"sets the chain");
    assert!(bob.decrypt(&alice.address(), &genuine).is_ok());

    let attack = forged(ratchet_key_of(&genuine), MAX_FORWARD_JUMPS);
    work::take();
    assert_rejected_untouched(&mut bob, &alice.address(), &attack);

    let (_, message_keys) = work::take();
    assert_eq!(message_keys, 1);
    assert_eq!(send(&mut alice, &mut bob, b"still fine"), b"still fine");
}

#[test]
fn forged_counter_leaves_state_untouched() {
    let (mut alice, mut bob) = established::<Native, Native>();
    let genuine = alice.encrypt(&bob.address(), b"one");
    let next = alice.encrypt(&bob.address(), b"two");
    assert!(bob.decrypt(&alice.address(), &genuine).is_ok());

    let attack = forged(ratchet_key_of(&genuine), 5);
    assert_rejected_untouched(&mut bob, &alice.address(), &attack);
    assert_eq!(bob.decrypt(&alice.address(), &next).unwrap(), b"two");
}

#[test]
fn forged_ratchet_key_leaves_state_untouched() {
    let (mut alice, mut bob) = established::<Native, Native>();
    let attack = forged(foreign_public_key(), 0);
    assert_rejected_untouched(&mut bob, &alice.address(), &attack);
    assert_eq!(send(&mut alice, &mut bob, b"still fine"), b"still fine");
}

#[test]
fn accepted_forward_jump_materializes_only_the_retained_keys() {
    let (mut alice, mut bob) = established::<Native, Native>();
    let msgs: Vec<Msg> = (0..4000u32)
        .map(|i| alice.encrypt(&bob.address(), &i.to_be_bytes()))
        .collect();
    work::take();

    assert!(bob.decrypt(&alice.address(), msgs.last().unwrap()).is_ok());

    let (_, message_keys) = work::take();
    assert_eq!(message_keys, MAX_MESSAGE_KEYS as u64 + 1);
    let oldest_kept = msgs.len() - 1 - MAX_MESSAGE_KEYS;
    assert!(bob
        .decrypt(&alice.address(), &msgs[oldest_kept - 1])
        .is_err());
    assert!(bob.decrypt(&alice.address(), &msgs[oldest_kept]).is_ok());
    assert!(bob.decrypt(&alice.address(), &msgs[msgs.len() - 2]).is_ok());
}

#[test]
fn prekey_message_with_bad_mac_leaves_no_trace() {
    let (mut alice, mut bob) = connected::<Native, Native>();
    let genuine = alice.encrypt(&bob.address(), b"hello");

    assert!(bob
        .decrypt(&alice.address(), &with_bad_inner_mac(&genuine))
        .is_err());
    assert!(
        bob.store.identities.is_empty(),
        "identity saved before auth"
    );
    assert!(bob.store.sessions.is_empty());
    assert!(bob.has_pre_key(1));

    assert_eq!(bob.decrypt(&alice.address(), &genuine).unwrap(), b"hello");
    assert!(bob.store.identities.contains_key(&key_of(&alice.address())));
}

#[test]
fn replay_after_the_session_was_archived_is_rejected() {
    let (mut alice, bob, delivered, _) = alice_with_archived_session();
    assert_rejected_untouched(&mut alice, &bob.address(), &delivered);
}

#[test]
fn late_message_reaches_an_archived_session_past_an_undecodable_one() {
    let (mut alice, bob, _, in_flight) = alice_with_archived_session();
    let key = key_of(&bob.address());
    let mut record = proto::RecordStructure::decode(alice.store.sessions[&key].as_slice()).unwrap();
    let undecodable = vec![0xFF; 8];
    let target = record.previous_sessions[0].clone();
    record.previous_sessions.insert(0, undecodable.clone());
    alice
        .store
        .sessions
        .insert(key.clone(), record.encode_to_vec());

    assert_eq!(
        alice.decrypt(&bob.address(), &in_flight).unwrap(),
        b"late on old session"
    );
    let after = proto::RecordStructure::decode(alice.store.sessions[&key].as_slice()).unwrap();
    assert_eq!(after.previous_sessions.len(), 2);
    assert_eq!(after.previous_sessions[1], undecodable);
    assert!(
        !after.previous_sessions.contains(&target),
        "promoted blob stays archived"
    );
}

#[test]
fn prekey_message_replaces_an_undecodable_session() {
    let (mut alice, mut bob) = connected::<Native, Native>();
    bob.store
        .sessions
        .insert(key_of(&alice.address()), vec![0xFF; 8]);
    let first = alice.encrypt(&bob.address(), b"hello");
    assert_eq!(bob.decrypt(&alice.address(), &first).unwrap(), b"hello");
    assert_eq!(send(&mut bob, &mut alice, b"reply"), b"reply");
}

#[test]
fn changed_identity_in_a_prekey_message_is_untrusted() {
    let (alice, mut bob) = established::<Native, Native>();
    let mut impostor = Native::generate("alice@example.org", 111);
    impostor
        .start_session(&bob.address(), &bob.bundle_for_pre_key(2))
        .unwrap();
    let msg = impostor.encrypt(&bob.address(), b"trust me");
    let sessions = bob.store.sessions.clone();
    let identities = bob.store.identities.clone();

    let err = bob.decrypt(&alice.address(), &msg).unwrap_err();
    assert!(err.contains("untrusted identity"), "{}", err);
    assert_eq!(bob.store.sessions, sessions);
    assert_eq!(bob.store.identities, identities);
    assert!(bob.has_pre_key(2));
}

#[test]
fn changed_identity_in_a_bundle_is_untrusted() {
    let (mut alice, bob) = established::<Native, Native>();
    let impostor = Native::generate("bob@example.org", 222);
    let sessions = alice.store.sessions.clone();

    let err = alice
        .start_session(&bob.address(), &impostor.bundle())
        .unwrap_err();
    assert!(err.contains("untrusted identity"), "{}", err);
    assert_eq!(alice.store.sessions, sessions);
}

#[test]
fn encrypting_to_a_no_longer_trusted_identity_fails() {
    let (mut alice, bob) = established::<Native, Native>();
    let impostor = Native::generate("bob@example.org", 222);
    alice
        .store
        .identities
        .insert(key_of(&bob.address()), impostor.bundle().identity);
    let sessions = alice.store.sessions.clone();

    let result = native::message_encrypt(b"secret", &native_addr(&bob.address()), &mut alice.store);
    assert!(matches!(result, Err(Error::UntrustedIdentity(_))));
    assert_eq!(alice.store.sessions, sessions);
}
