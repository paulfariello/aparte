use prost::Message;

use super::super::proto;
use super::*;

const WIRE_VERSION: u8 = 0x33;
const MAC_LEN: usize = 8;

fn stored_session<P: Party, R: Party>(owner: &P, remote: &R) -> proto::SessionStructure {
    let snapshot = owner.snapshot(&[remote.address()]);
    proto::RecordStructure::decode(snapshot.sessions[0].2.as_slice())
        .unwrap()
        .current_session
        .unwrap()
}

#[test]
fn public_keys_are_prefixed_by_the_curve25519_type() {
    let pair = native::KeyPair::generate(&mut thread_rng());
    let bytes = pair.public_key.serialize();
    assert_eq!(bytes[0], 0x05);
    assert_eq!(
        native::PublicKey::deserialize(&bytes).unwrap(),
        pair.public_key
    );
    assert_eq!(pair.private_key.serialize().len(), 32);
}

#[test]
fn identity_key_pair_serializes_as_protobuf_public_then_private() {
    let pair = native::IdentityKeyPair::generate(&mut thread_rng());
    let mut expected = vec![0x0a, 33];
    expected.extend_from_slice(&pair.public_key().serialize());
    expected.extend_from_slice(&[0x12, 32]);
    expected.extend_from_slice(&pair.private_key().serialize());
    assert_eq!(&*pair.serialize(), expected.as_slice());
}

#[test]
fn signed_pre_key_signature_verifies_under_identity_only_for_its_message() {
    let mut rng = thread_rng();
    let identity = native::IdentityKeyPair::generate(&mut rng);
    let message = native::KeyPair::generate(&mut rng).public_key.serialize();
    let signature = identity
        .private_key()
        .calculate_signature(&message, &mut rng);
    assert!(identity.public_key().verify_signature(&message, &signature));

    let mut tampered = message;
    tampered[5] ^= 1;
    assert!(!identity
        .public_key()
        .verify_signature(&tampered, &signature));
}

#[test]
fn first_message_is_a_version_3_prekey_message() {
    let (mut alice, bob) = connected::<Native, Native>();
    let first = alice.encrypt(&bob.address(), b"hello");
    let prekey = native::PreKeyMessage::try_from(first.bytes.as_slice()).unwrap();
    assert_eq!(first.bytes[0], WIRE_VERSION);
    assert_eq!(prekey.pre_key_id(), Some(1.into()));
    assert_eq!(prekey.signed_pre_key_id(), 1.into());
    assert_eq!(
        prekey.identity_key().serialize(),
        alice
            .store
            .get_identity_key_pair()
            .unwrap()
            .identity_key()
            .serialize()
    );
    assert_eq!(prekey.message().serialized()[0], WIRE_VERSION);
    assert_eq!(prekey.serialized(), first.bytes.as_slice());
}

#[test]
fn ratchet_message_is_version_byte_protobuf_and_8_byte_mac() {
    let (mut alice, mut bob) = connected::<Native, Native>();
    send(&mut alice, &mut bob, b"hello");
    let reply = bob.encrypt(&alice.address(), b"hi");
    assert!(!reply.prekey);
    let message = native::RatchetMessage::try_from(reply.bytes.as_slice()).unwrap();
    assert_eq!(reply.bytes[0], WIRE_VERSION);
    assert_eq!(message.counter(), 0);
    assert_eq!(message.body().len(), 16);
    assert!(reply.bytes.len() > 1 + MAC_LEN);
    assert_eq!(message.serialized(), reply.bytes.as_slice());
}

#[test]
fn ratchet_steps_on_every_change_of_direction() {
    let (mut alice, mut bob) = connected::<Native, Native>();
    let mut ratchet_keys = Vec::new();
    for round in 0..20u32 {
        let text = format!("message {round}");
        let (from, to) = if round % 2 == 0 {
            (&mut alice, &mut bob)
        } else {
            (&mut bob, &mut alice)
        };
        let msg = from.encrypt(&to.address(), text.as_bytes());
        if !msg.prekey {
            let parsed = native::RatchetMessage::try_from(msg.bytes.as_slice()).unwrap();
            ratchet_keys.push(parsed.sender_ratchet_key().serialize());
        }
        assert_eq!(to.decrypt(&from.address(), &msg).unwrap(), text.as_bytes());
    }
    ratchet_keys.dedup();
    assert!(ratchet_keys.len() >= 9);
}

#[test]
fn key_records_roundtrip_their_fields() {
    let kp = native::KeyPair::generate(&mut thread_rng());
    let pre_key = native::PreKeyRecord {
        id: 7.into(),
        key_pair: kp.clone(),
    };
    let restored = native::PreKeyRecord::deserialize(&pre_key.serialize()).unwrap();
    assert_eq!(restored.id, 7.into());
    assert_eq!(restored.key_pair.public_key, kp.public_key);
    assert_eq!(
        restored.key_pair.private_key.serialize(),
        kp.private_key.serialize()
    );

    let signed = native::SignedPreKeyRecord {
        id: 3.into(),
        timestamp: FIXED_TIMESTAMP,
        key_pair: kp.clone(),
        signature: vec![9; 64],
    };
    let restored = native::SignedPreKeyRecord::deserialize(&signed.serialize()).unwrap();
    assert_eq!(restored.id, 3.into());
    assert_eq!(restored.timestamp, FIXED_TIMESTAMP);
    assert_eq!(restored.signature, vec![9; 64]);
    assert_eq!(restored.key_pair.public_key, kp.public_key);
}

fn registration_ids_are_stored_as_libsignal_does<A: Party, B: Party>() {
    let (mut alice, mut bob) = connected::<A, B>();
    let initiator = stored_session(&alice, &bob);
    assert_eq!(initiator.local_registration_id, alice.device());
    assert_eq!(initiator.remote_registration_id, 0);

    send(&mut alice, &mut bob, b"hello");
    let responder = stored_session(&bob, &alice);
    assert_eq!(responder.local_registration_id, bob.device());
    assert_eq!(responder.remote_registration_id, alice.device());
}

#[test]
fn native_stores_registration_ids_as_libsignal_does() {
    registration_ids_are_stored_as_libsignal_does::<Native, Native>();
}

#[test]
fn oracle_stores_registration_ids_as_native_does() {
    registration_ids_are_stored_as_libsignal_does::<Oracle, Oracle>();
}

#[test]
fn decrypt_reports_the_consumed_one_time_pre_key() {
    let (mut alice, mut bob) = connected::<Native, Native>();
    let first = alice.encrypt(&bob.address(), b"hello");
    let prekey_message = native::CiphertextMessage::parse(true, &first.bytes).unwrap();
    let (_, used_pre_key) = native::message_decrypt(
        &prekey_message,
        &native_addr(&alice.address()),
        &mut bob.store,
        &mut thread_rng(),
    )
    .unwrap();
    assert_eq!(used_pre_key, Some(1.into()));

    let reply = bob.encrypt(&alice.address(), b"hi");
    let plain_message = native::CiphertextMessage::parse(false, &reply.bytes).unwrap();
    let (_, used_pre_key) = native::message_decrypt(
        &plain_message,
        &native_addr(&bob.address()),
        &mut alice.store,
        &mut thread_rng(),
    )
    .unwrap();
    assert_eq!(used_pre_key, None);
}
