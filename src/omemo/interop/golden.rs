use super::*;

const FIXTURE: &str = include_str!("../fixtures/libsignal_v0_20.txt");

pub(super) fn from_hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn fixture(key: &str) -> Vec<u8> {
    FIXTURE
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| from_hex(v.trim()))
        .unwrap()
}

#[test]
fn session_written_by_libsignal_decrypts_and_reserializes_identically() {
    let session = fixture("session");
    let record = native::SessionRecord::deserialize(&session).unwrap();
    assert_eq!(record.serialize(), session);

    let mut store = MemStore {
        identity_pair: fixture("identity_pair"),
        registration_id: 111,
        ..Default::default()
    };
    let bob = native::ProtocolAddress::new("bob@example.org".to_string(), 222.into());
    store.store_session(&bob, &record).unwrap();

    let message = RatchetMessage::try_from(fixture("peer_message").as_slice()).unwrap();
    let (plaintext, used_pre_key) = native::message_decrypt(
        &native::CiphertextMessage::RatchetMessage(message),
        &bob,
        &mut store,
        &mut thread_rng(),
    )
    .unwrap();
    assert_eq!(plaintext, b"golden plaintext");
    assert_eq!(used_pre_key, None);
}

#[test]
fn key_records_written_by_libsignal_reserialize_identically() {
    let pair = fixture("identity_pair");
    assert_eq!(
        &*native::IdentityKeyPair::try_from(pair.as_slice())
            .unwrap()
            .serialize(),
        pair.as_slice()
    );
    let pre_key = fixture("pre_key");
    assert_eq!(
        native::PreKeyRecord::deserialize(&pre_key)
            .unwrap()
            .serialize(),
        pre_key
    );
    let signed = fixture("signed_pre_key");
    assert_eq!(
        native::SignedPreKeyRecord::deserialize(&signed)
            .unwrap()
            .serialize(),
        signed
    );
}

#[test]
fn failed_decrypt_leaves_stored_session_untouched() {
    let (mut alice, mut bob) = established::<Native, Native>();
    let msg = alice.encrypt(&bob.address(), b"payload");
    let before = bob.store.sessions.clone();

    let mut tampered = msg.clone();
    let last = tampered.bytes.len() - 1;
    tampered.bytes[last] ^= 1;
    assert!(bob.decrypt(&alice.address(), &tampered).is_err());
    assert_eq!(bob.store.sessions, before);
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
#[ignore = "regenerates the checked-in fixture"]
fn regenerate_fixture() {
    let (alice, mut bob) = established::<Oracle, Oracle>();
    let alice_session = alice.snapshot(&[bob.address()]);
    let bob_session = bob.snapshot(&[]);
    let message = bob.encrypt(&alice.address(), b"golden plaintext");
    let peer_identity = oracle::IdentityKeyPair::try_from(bob_session.identity_pair.as_slice())
        .unwrap()
        .public_key()
        .serialize();

    let kp = oracle::KeyPair::generate(&mut thread_rng());
    let pre_key = oracle::PreKeyRecord::new(9.into(), &kp);
    let signed = oracle::SignedPreKeyRecord::new(4.into(), FIXED_TIMESTAMP, &kp, &[7u8; 64]);

    let lines = [
        ("session", alice_session.sessions[0].2.clone()),
        ("peer_message", message.bytes),
        ("peer_identity", peer_identity.to_vec()),
        ("identity_pair", alice_session.identity_pair.clone()),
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
            "/src/omemo/fixtures/libsignal_v0_20.txt"
        ),
        out,
    )
    .unwrap();
}
