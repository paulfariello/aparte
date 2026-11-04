//! Pins the observable behaviour of the libsignal-backed implementation
//! (wire format, key serialization, ratchet semantics) so that a replacement
//! can be checked against it.

use std::convert::TryFrom;

use futures::executor::block_on;
use libsignal_protocol::{
    message_decrypt, message_encrypt, process_prekey_bundle, CiphertextMessage, IdentityKey,
    IdentityKeyPair, InMemSignalProtocolStore, KeyPair, PreKeyBundle, PreKeyRecord,
    PreKeySignalMessage, PreKeyStore, ProtocolAddress, PublicKey, SessionStore, SignalMessage,
    SignedPreKeyRecord, SignedPreKeyStore,
};
use rand::thread_rng;

const WIRE_VERSION: u8 = 0x33;
const MAC_LEN: usize = 8;

struct Peer {
    store: InMemSignalProtocolStore,
    address: ProtocolAddress,
    identity: IdentityKeyPair,
    bundle: PreKeyBundle,
}

fn peer(name: &str, device_id: u32) -> Peer {
    let mut rng = thread_rng();
    let identity = IdentityKeyPair::generate(&mut rng);
    let mut store = InMemSignalProtocolStore::new(identity, device_id).unwrap();
    let signed_pre_key = KeyPair::generate(&mut rng);
    let signature = identity
        .private_key()
        .calculate_signature(&signed_pre_key.public_key.serialize(), &mut rng)
        .unwrap();
    let pre_key = KeyPair::generate(&mut rng);
    block_on(store.save_pre_key(1.into(), &PreKeyRecord::new(1.into(), &pre_key), None)).unwrap();
    block_on(store.save_signed_pre_key(
        1.into(),
        &SignedPreKeyRecord::new(1.into(), 0, &signed_pre_key, &signature),
        None,
    ))
    .unwrap();
    let bundle = PreKeyBundle::new(
        0,
        device_id.into(),
        Some((1.into(), pre_key.public_key)),
        1.into(),
        signed_pre_key.public_key,
        signature.to_vec(),
        *identity.identity_key(),
    )
    .unwrap();
    Peer {
        store,
        address: ProtocolAddress::new(name.to_string(), device_id.into()),
        identity,
        bundle,
    }
}

fn start_session(from: &mut Peer, to: &Peer) {
    block_on(process_prekey_bundle(
        &to.address,
        &mut from.store.session_store,
        &mut from.store.identity_store,
        &to.bundle,
        &mut thread_rng(),
        None,
    ))
    .unwrap();
}

fn encrypt(from: &mut Peer, to: &Peer, plaintext: &[u8]) -> CiphertextMessage {
    block_on(message_encrypt(
        plaintext,
        &to.address,
        &mut from.store.session_store,
        &mut from.store.identity_store,
        None,
    ))
    .unwrap()
}

fn try_decrypt(
    to: &mut Peer,
    from: &Peer,
    message: &CiphertextMessage,
) -> Result<Vec<u8>, libsignal_protocol::SignalProtocolError> {
    block_on(message_decrypt(
        message,
        &from.address,
        &mut to.store.session_store,
        &mut to.store.identity_store,
        &mut to.store.pre_key_store,
        &mut to.store.signed_pre_key_store,
        &mut thread_rng(),
        None,
    ))
}

fn decrypt(to: &mut Peer, from: &Peer, message: &CiphertextMessage) -> Vec<u8> {
    try_decrypt(to, from, message).unwrap()
}

fn pair() -> (Peer, Peer) {
    let mut alice = peer("alice@example.org", 111);
    let bob = peer("bob@example.org", 222);
    start_session(&mut alice, &bob);
    (alice, bob)
}

fn established_pair() -> (Peer, Peer) {
    let (mut alice, mut bob) = pair();
    let first = encrypt(&mut alice, &bob, b"0");
    decrypt(&mut bob, &alice, &first);
    let reply = encrypt(&mut bob, &alice, b"r");
    decrypt(&mut alice, &bob, &reply);
    (alice, bob)
}

#[test]
fn public_key_is_33_bytes_prefixed_by_curve25519_type() {
    let pair = KeyPair::generate(&mut thread_rng());
    let bytes = pair.public_key.serialize();
    assert_eq!(bytes.len(), 33);
    assert_eq!(bytes[0], 0x05);
    assert_eq!(PublicKey::deserialize(&bytes).unwrap(), pair.public_key);
    assert_eq!(pair.private_key.serialize().len(), 32);
}

#[test]
fn identity_key_pair_serializes_as_protobuf_public_then_private() {
    let pair = IdentityKeyPair::generate(&mut thread_rng());
    let bytes = pair.serialize();

    let mut expected = vec![0x0a, 33];
    expected.extend_from_slice(&pair.public_key().serialize());
    expected.extend_from_slice(&[0x12, 32]);
    expected.extend_from_slice(&pair.private_key().serialize());
    assert_eq!(&*bytes, expected.as_slice());

    let restored = IdentityKeyPair::try_from(&bytes[..]).unwrap();
    assert_eq!(restored.public_key(), pair.public_key());
    assert_eq!(
        restored.private_key().serialize(),
        pair.private_key().serialize()
    );
}

#[test]
fn identity_key_roundtrips_through_its_public_encoding() {
    let pair = IdentityKeyPair::generate(&mut thread_rng());
    let decoded = IdentityKey::decode(&pair.identity_key().serialize()).unwrap();
    assert_eq!(&decoded, pair.identity_key());
}

#[test]
fn signed_pre_key_signature_is_64_bytes_and_verifies_under_identity() {
    let mut rng = thread_rng();
    let identity = IdentityKeyPair::generate(&mut rng);
    let spk = KeyPair::generate(&mut rng);
    let message = spk.public_key.serialize();
    let signature = identity
        .private_key()
        .calculate_signature(&message, &mut rng)
        .unwrap();
    assert_eq!(signature.len(), 64);
    assert!(identity
        .public_key()
        .verify_signature(&message, &signature)
        .unwrap());

    let mut tampered = message.to_vec();
    tampered[5] ^= 1;
    assert!(!identity
        .public_key()
        .verify_signature(&tampered, &signature)
        .unwrap());
}

#[test]
fn bundle_with_forged_signature_is_rejected() {
    let mut alice = peer("alice@example.org", 1);
    let bob = peer("bob@example.org", 2);
    let mallory = IdentityKeyPair::generate(&mut thread_rng());
    let spk = KeyPair::generate(&mut thread_rng());
    let bad_signature = mallory
        .private_key()
        .calculate_signature(&spk.public_key.serialize(), &mut thread_rng())
        .unwrap();
    let forged = PreKeyBundle::new(
        0,
        2.into(),
        None,
        1.into(),
        spk.public_key,
        bad_signature.to_vec(),
        *bob.identity.identity_key(),
    )
    .unwrap();

    let res = block_on(process_prekey_bundle(
        &bob.address,
        &mut alice.store.session_store,
        &mut alice.store.identity_store,
        &forged,
        &mut thread_rng(),
        None,
    ));
    assert!(res.is_err());
}

#[test]
fn first_message_is_a_version_3_prekey_message() {
    let (mut alice, bob) = pair();
    let message = encrypt(&mut alice, &bob, b"hello");
    let CiphertextMessage::PreKeySignalMessage(prekey) = message else {
        panic!("first message must be a prekey message");
    };
    let bytes = prekey.serialized();
    assert_eq!(bytes[0], WIRE_VERSION);
    assert_eq!(prekey.pre_key_id(), Some(1.into()));
    assert_eq!(prekey.signed_pre_key_id(), 1.into());
    assert_eq!(
        prekey.identity_key().serialize(),
        alice.identity.public_key().serialize()
    );
    assert_eq!(prekey.message().serialized()[0], WIRE_VERSION);
}

#[test]
fn signal_message_is_version_byte_protobuf_and_8_byte_mac() {
    let (mut alice, mut bob) = pair();
    let first = encrypt(&mut alice, &bob, b"hello");
    decrypt(&mut bob, &alice, &first);
    let reply = encrypt(&mut bob, &alice, b"hi");
    let CiphertextMessage::SignalMessage(msg) = reply else {
        panic!("reply must be a plain signal message");
    };
    let bytes = msg.serialized();
    assert_eq!(bytes[0], WIRE_VERSION);
    assert_eq!(msg.counter(), 0);
    assert_eq!(msg.sender_ratchet_key().serialize().len(), 33);
    assert_eq!(msg.body().len(), 16);
    assert!(bytes.len() > 1 + MAC_LEN);
    let parsed = SignalMessage::try_from(bytes).unwrap();
    assert_eq!(parsed.serialized(), bytes);
}

#[test]
fn prekey_message_roundtrips_through_its_serialization() {
    let (mut alice, bob) = pair();
    let CiphertextMessage::PreKeySignalMessage(msg) = encrypt(&mut alice, &bob, b"x") else {
        panic!("expected prekey message");
    };
    let parsed = PreKeySignalMessage::try_from(msg.serialized()).unwrap();
    assert_eq!(parsed.serialized(), msg.serialized());
}

#[test]
fn alice_keeps_sending_prekey_messages_until_bob_answers() {
    let (mut alice, mut bob) = pair();
    for i in 0..3u8 {
        let m = encrypt(&mut alice, &bob, &[i]);
        assert!(matches!(m, CiphertextMessage::PreKeySignalMessage(_)));
        assert_eq!(decrypt(&mut bob, &alice, &m), vec![i]);
    }
    let reply = encrypt(&mut bob, &alice, b"ack");
    assert!(matches!(reply, CiphertextMessage::SignalMessage(_)));
    assert_eq!(decrypt(&mut alice, &bob, &reply), b"ack");
    let next = encrypt(&mut alice, &bob, b"after ack");
    assert!(matches!(next, CiphertextMessage::SignalMessage(_)));
    assert_eq!(decrypt(&mut bob, &alice, &next), b"after ack");
}

#[test]
fn prekey_is_consumed_by_first_decrypt() {
    let (mut alice, mut bob) = pair();
    let m = encrypt(&mut alice, &bob, b"x");
    decrypt(&mut bob, &alice, &m);
    assert!(block_on(bob.store.pre_key_store.get_pre_key(1.into(), None)).is_err());
}

#[test]
fn long_ping_pong_conversation_advances_the_ratchet() {
    let (mut alice, mut bob) = pair();
    let mut seen_ratchet_keys = Vec::new();
    for round in 0..20u32 {
        let (from, to) = if round % 2 == 0 {
            (&mut alice, &mut bob)
        } else {
            (&mut bob, &mut alice)
        };
        let text = format!("message {round}");
        let m = encrypt(from, to, text.as_bytes());
        if let CiphertextMessage::SignalMessage(s) = &m {
            seen_ratchet_keys.push(s.sender_ratchet_key().serialize());
        }
        assert_eq!(decrypt(to, from, &m), text.as_bytes());
    }
    seen_ratchet_keys.dedup();
    assert!(
        seen_ratchet_keys.len() >= 9,
        "DH ratchet must step on every direction change"
    );
}

#[test]
fn out_of_order_messages_within_a_chain_decrypt() {
    let (mut alice, mut bob) = established_pair();
    let m: Vec<_> = (1..=4u8).map(|i| encrypt(&mut alice, &bob, &[i])).collect();
    for i in [3usize, 0, 2, 1] {
        assert_eq!(decrypt(&mut bob, &alice, &m[i]), vec![i as u8 + 1]);
    }
}

#[test]
fn skipped_messages_survive_a_ratchet_step() {
    let (mut alice, mut bob) = established_pair();
    let late = encrypt(&mut alice, &bob, b"late");
    let on_time = encrypt(&mut alice, &bob, b"on time");
    decrypt(&mut bob, &alice, &on_time);

    let bob_reply = encrypt(&mut bob, &alice, b"bob again");
    decrypt(&mut alice, &bob, &bob_reply);
    let alice_new_chain = encrypt(&mut alice, &bob, b"new chain");
    decrypt(&mut bob, &alice, &alice_new_chain);

    assert_eq!(decrypt(&mut bob, &alice, &late), b"late");
}

#[test]
fn replayed_message_is_rejected() {
    let (mut alice, mut bob) = established_pair();
    let m = encrypt(&mut alice, &bob, b"once");
    decrypt(&mut bob, &alice, &m);
    assert!(try_decrypt(&mut bob, &alice, &m).is_err());
}

#[test]
fn tampered_ciphertext_fails_mac_and_does_not_corrupt_session() {
    let (mut alice, mut bob) = established_pair();
    let m = encrypt(&mut alice, &bob, b"payload");
    let CiphertextMessage::SignalMessage(msg) = &m else {
        panic!("expected signal message");
    };
    let mut bytes = msg.serialized().to_vec();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    let tampered = SignalMessage::try_from(bytes.as_slice()).unwrap();
    let res = try_decrypt(
        &mut bob,
        &alice,
        &CiphertextMessage::SignalMessage(tampered),
    );
    assert!(res.is_err());
    assert_eq!(decrypt(&mut bob, &alice, &m), b"payload");
}

#[test]
fn session_record_roundtrips_and_keeps_working() {
    let (mut alice, mut bob) = established_pair();
    let record = block_on(alice.store.session_store.load_session(&bob.address, None))
        .unwrap()
        .unwrap();
    let bytes = record.serialize().unwrap();
    let restored = libsignal_protocol::SessionRecord::deserialize(&bytes).unwrap();
    assert_eq!(restored.serialize().unwrap(), bytes);
    block_on(
        alice
            .store
            .session_store
            .store_session(&bob.address, &restored, None),
    )
    .unwrap();

    let m = encrypt(&mut alice, &bob, b"after reload");
    assert_eq!(decrypt(&mut bob, &alice, &m), b"after reload");
}

#[test]
fn pre_key_and_signed_pre_key_records_roundtrip() {
    let kp = KeyPair::generate(&mut thread_rng());
    let record = PreKeyRecord::new(7.into(), &kp);
    let restored = PreKeyRecord::deserialize(&record.serialize().unwrap()).unwrap();
    assert_eq!(restored.id().unwrap(), 7.into());
    assert_eq!(restored.public_key().unwrap(), kp.public_key);
    assert_eq!(
        restored.private_key().unwrap().serialize(),
        kp.private_key.serialize()
    );

    let sig = [9u8; 64];
    let signed = SignedPreKeyRecord::new(3.into(), 1_700_000_000, &kp, &sig);
    let restored = SignedPreKeyRecord::deserialize(&signed.serialize().unwrap()).unwrap();
    assert_eq!(restored.id().unwrap(), 3.into());
    assert_eq!(restored.timestamp().unwrap(), 1_700_000_000);
    assert_eq!(restored.signature().unwrap(), sig.to_vec());
    assert_eq!(restored.public_key().unwrap(), kp.public_key);
}

mod golden {
    use super::*;
    use std::collections::BTreeMap;

    const FIXTURE: &str = include_str!("fixtures/libsignal_v0_20.txt");
    const PLAINTEXT: &[u8] = b"golden plaintext";

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn from_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fixture() -> BTreeMap<&'static str, Vec<u8>> {
        FIXTURE
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k, from_hex(v.trim())))
            .collect()
    }

    #[test]
    #[ignore = "regenerates the checked-in fixture"]
    fn regenerate_fixture() {
        let (alice, mut bob) = established_pair();
        let record = block_on(alice.store.session_store.load_session(&bob.address, None))
            .unwrap()
            .unwrap();
        let message = encrypt(&mut bob, &alice, PLAINTEXT);
        let CiphertextMessage::SignalMessage(message) = message else {
            panic!("expected signal message");
        };
        let kp = KeyPair::generate(&mut thread_rng());
        let pre_key = PreKeyRecord::new(9.into(), &kp);
        let signed = SignedPreKeyRecord::new(4.into(), 1_700_000_000, &kp, &[7u8; 64]);

        let lines = [
            ("session", record.serialize().unwrap()),
            ("peer_message", message.serialized().to_vec()),
            (
                "peer_identity",
                bob.identity.public_key().serialize().to_vec(),
            ),
            ("identity_pair", alice.identity.serialize().to_vec()),
            ("pre_key", pre_key.serialize().unwrap()),
            ("signed_pre_key", signed.serialize().unwrap()),
            ("key_public", kp.public_key.serialize().to_vec()),
        ];
        let out: String = lines
            .iter()
            .map(|(k, v)| format!("{k}={}\n", to_hex(v)))
            .collect();
        std::fs::write(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/signal/fixtures/libsignal_v0_20.txt"
            ),
            out,
        )
        .unwrap();
    }

    #[test]
    fn stored_session_decrypts_a_message_recorded_with_libsignal() {
        let f = fixture();
        let record = libsignal_protocol::SessionRecord::deserialize(&f["session"]).unwrap();
        let mut store = InMemSignalProtocolStore::new(
            IdentityKeyPair::try_from(&f["identity_pair"][..]).unwrap(),
            111,
        )
        .unwrap();
        let bob = ProtocolAddress::new("bob@example.org".to_string(), 222.into());
        block_on(store.session_store.store_session(&bob, &record, None)).unwrap();

        let message = SignalMessage::try_from(&f["peer_message"][..]).unwrap();
        let plaintext = block_on(message_decrypt(
            &CiphertextMessage::SignalMessage(message),
            &bob,
            &mut store.session_store,
            &mut store.identity_store,
            &mut store.pre_key_store,
            &mut store.signed_pre_key_store,
            &mut thread_rng(),
            None,
        ))
        .unwrap();
        assert_eq!(plaintext, PLAINTEXT);
    }

    #[test]
    fn stored_key_records_keep_their_serialized_form() {
        let f = fixture();
        let identity = IdentityKeyPair::try_from(&f["identity_pair"][..]).unwrap();
        assert_eq!(&*identity.serialize(), &f["identity_pair"][..]);
        assert_eq!(
            PreKeyRecord::deserialize(&f["pre_key"])
                .unwrap()
                .public_key()
                .unwrap()
                .serialize()
                .to_vec(),
            f["key_public"]
        );
        let signed = SignedPreKeyRecord::deserialize(&f["signed_pre_key"]).unwrap();
        assert_eq!(signed.id().unwrap(), 4.into());
        assert_eq!(signed.signature().unwrap(), vec![7u8; 64]);
        assert!(IdentityKey::decode(&f["peer_identity"]).is_ok());
    }
}
