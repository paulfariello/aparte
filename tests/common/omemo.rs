use std::collections::HashMap;

use aes_gcm::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    Aes128Gcm,
};
use rand::random;
use rusty_ratchet::{
    message_decrypt, message_encrypt, process_prekey_bundle, CiphertextMessage, CryptoStore,
    IdentityKey, IdentityKeyPair, KeyPair, PreKeyBundle, PreKeyId, PreKeyRecord, ProtocolAddress,
    PublicKey, SessionRecord, SignedPreKeyId, SignedPreKeyRecord,
};
use xmpp_parsers::{jid::BareJid, legacy_omemo};

struct MemoryStore {
    identity_key_pair: IdentityKeyPair,
    registration_id: u32,
    identities: HashMap<String, IdentityKey>,
    sessions: HashMap<String, SessionRecord>,
    pre_keys: HashMap<u32, PreKeyRecord>,
    signed_pre_keys: HashMap<u32, SignedPreKeyRecord>,
}

impl MemoryStore {
    fn new(identity_key_pair: IdentityKeyPair, registration_id: u32) -> Self {
        Self {
            identity_key_pair,
            registration_id,
            identities: HashMap::new(),
            sessions: HashMap::new(),
            pre_keys: HashMap::new(),
            signed_pre_keys: HashMap::new(),
        }
    }
}

impl CryptoStore for MemoryStore {
    fn get_identity_key_pair(&self) -> rusty_ratchet::Result<IdentityKeyPair> {
        Ok(self.identity_key_pair.clone())
    }

    fn get_local_registration_id(&self) -> rusty_ratchet::Result<u32> {
        Ok(self.registration_id)
    }

    fn save_identity(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> rusty_ratchet::Result<bool> {
        let replaced = self.identities.insert(address.to_string(), *identity);
        Ok(replaced.is_some_and(|previous| previous != *identity))
    }

    fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> rusty_ratchet::Result<bool> {
        Ok(self
            .identities
            .get(&address.to_string())
            .is_none_or(|stored| stored == identity))
    }

    fn load_session(
        &self,
        address: &ProtocolAddress,
    ) -> rusty_ratchet::Result<Option<SessionRecord>> {
        Ok(self.sessions.get(&address.to_string()).cloned())
    }

    fn store_session(
        &mut self,
        address: &ProtocolAddress,
        record: &SessionRecord,
    ) -> rusty_ratchet::Result<()> {
        self.sessions.insert(address.to_string(), record.clone());
        Ok(())
    }

    fn get_pre_key(&self, id: PreKeyId) -> rusty_ratchet::Result<PreKeyRecord> {
        self.pre_keys
            .get(&u32::from(id))
            .cloned()
            .ok_or_else(|| rusty_ratchet::Error::store(format!("missing pre key {id}")))
    }

    fn save_pre_key(&mut self, record: &PreKeyRecord) -> rusty_ratchet::Result<()> {
        self.pre_keys.insert(u32::from(record.id), record.clone());
        Ok(())
    }

    fn remove_pre_key(&mut self, id: PreKeyId) -> rusty_ratchet::Result<()> {
        self.pre_keys.remove(&u32::from(id));
        Ok(())
    }

    fn get_signed_pre_key(&self, id: SignedPreKeyId) -> rusty_ratchet::Result<SignedPreKeyRecord> {
        self.signed_pre_keys
            .get(&u32::from(id))
            .cloned()
            .ok_or_else(|| rusty_ratchet::Error::store(format!("missing signed pre key {id}")))
    }

    fn save_signed_pre_key(&mut self, record: &SignedPreKeyRecord) -> rusty_ratchet::Result<()> {
        self.signed_pre_keys
            .insert(u32::from(record.id), record.clone());
        Ok(())
    }
}

/// Keys and Signal store for a simulated remote contact in tests.
pub struct ContactKeys {
    pub device_id: u32,
    pub bundle: legacy_omemo::Bundle,
    store: MemoryStore,
}

impl ContactKeys {
    pub fn generate() -> Self {
        let mut rng = rand::rng();
        let device_id: u32 = random::<u32>() % (2u32.pow(31) - 1) + 1;
        let identity = IdentityKeyPair::generate(&mut rng);
        let signed_pre_key = KeyPair::generate(&mut rng);
        let signed_pre_key_id = 1u32;
        let sig: Vec<u8> = identity
            .private_key()
            .calculate_signature(&signed_pre_key.public_key.serialize(), &mut rng)
            .to_vec();
        let pre_key = KeyPair::generate(&mut rng);
        let pre_key_id = 1u32;

        let bundle = legacy_omemo::Bundle {
            signed_pre_key_public: Some(legacy_omemo::SignedPreKeyPublic {
                signed_pre_key_id: Some(signed_pre_key_id),
                data: signed_pre_key.public_key.serialize().to_vec(),
            }),
            signed_pre_key_signature: Some(legacy_omemo::SignedPreKeySignature {
                data: sig.to_vec(),
            }),
            identity_key: Some(legacy_omemo::IdentityKey {
                data: identity.public_key().serialize().to_vec(),
            }),
            prekeys: Some(legacy_omemo::Prekeys {
                keys: vec![legacy_omemo::PreKeyPublic {
                    pre_key_id,
                    data: pre_key.public_key.serialize().to_vec(),
                }],
            }),
        };

        let mut store = MemoryStore::new(identity, device_id);
        store
            .save_pre_key(&PreKeyRecord {
                id: pre_key_id.into(),
                key_pair: pre_key,
            })
            .expect("save pre key");
        store
            .save_signed_pre_key(&SignedPreKeyRecord {
                id: signed_pre_key_id.into(),
                timestamp: 0,
                key_pair: signed_pre_key,
                signature: sig,
            })
            .expect("save signed pre key");

        Self {
            device_id,
            bundle,
            store,
        }
    }

    /// Encrypt `body` for `aparte`'s device and return the OMEMO Encrypted element.
    pub fn encrypt_for(
        &mut self,
        aparte_jid: &BareJid,
        aparte_device_id: u32,
        aparte_bundle: &legacy_omemo::Bundle,
        body: &str,
    ) -> legacy_omemo::Encrypted {
        let aparte_addr = ProtocolAddress::new(aparte_jid.to_string(), aparte_device_id.into());
        let prekey_bundle = bundle_to_prekey_bundle(aparte_bundle);

        process_prekey_bundle(
            &aparte_addr,
            &mut self.store,
            &prekey_bundle,
            &mut rand::rng(),
        )
        .expect("process_prekey_bundle");

        const KEY_SIZE: usize = 16;
        const MAC_SIZE: usize = 16;

        let dek = Aes128Gcm::generate_key(OsRng);
        let nonce = Aes128Gcm::generate_nonce(&mut OsRng);
        let cipher = Aes128Gcm::new(&dek);
        let encrypted_body = cipher
            .encrypt(&nonce, body.as_bytes())
            .expect("encrypt body");

        let mut dek_and_mac = vec![0u8; KEY_SIZE + MAC_SIZE];
        dek_and_mac[..KEY_SIZE].copy_from_slice(&dek);
        dek_and_mac[KEY_SIZE..].copy_from_slice(&encrypted_body[body.len()..]);

        let ciphertext =
            message_encrypt(&dek_and_mac, &aparte_addr, &mut self.store).expect("message_encrypt");
        let (prekey, data) = (ciphertext.is_prekey(), ciphertext.serialized().to_vec());

        legacy_omemo::Encrypted {
            header: legacy_omemo::Header {
                sid: self.device_id,
                iv: legacy_omemo::IV {
                    data: nonce.to_vec(),
                },
                keys: vec![legacy_omemo::Key {
                    rid: aparte_device_id,
                    prekey,
                    data,
                }],
            },
            payload: Some(legacy_omemo::Payload {
                data: encrypted_body[..body.len()].to_vec(),
            }),
        }
    }

    /// Decrypt an OMEMO-encrypted stanza sent to this contact's device.
    pub fn decrypt_from(
        &mut self,
        sender_jid: &BareJid,
        sender_device_id: u32,
        encrypted: &legacy_omemo::Encrypted,
    ) -> anyhow::Result<String> {
        const KEY_SIZE: usize = 16;
        const MAC_SIZE: usize = 16;

        let key = encrypted
            .header
            .keys
            .iter()
            .find(|k| k.rid == self.device_id)
            .ok_or_else(|| anyhow::anyhow!("no key for device {}", self.device_id))?;

        let ciphertext_message = CiphertextMessage::parse(key.prekey, key.data.as_slice())
            .map_err(|e| anyhow::anyhow!("invalid key message: {e}"))?;

        let remote_address = ProtocolAddress::new(sender_jid.to_string(), sender_device_id.into());

        let (dek_and_mac, _) = message_decrypt(
            &ciphertext_message,
            &remote_address,
            &mut self.store,
            &mut rand::rng(),
        )
        .map_err(|e| anyhow::anyhow!("Signal decryption failed: {e}"))?;

        anyhow::ensure!(
            dek_and_mac.len() == KEY_SIZE + MAC_SIZE,
            "unexpected DEK+MAC length {}",
            dek_and_mac.len()
        );

        let dek = aes_gcm::Key::<Aes128Gcm>::from_slice(&dek_and_mac[..KEY_SIZE]);
        let mac = &dek_and_mac[KEY_SIZE..KEY_SIZE + MAC_SIZE];

        let payload = encrypted
            .payload
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no payload in encrypted element"))?;

        let mut payload_and_mac = Vec::with_capacity(payload.data.len() + MAC_SIZE);
        payload_and_mac.extend(&payload.data);
        payload_and_mac.extend(mac);

        let nonce = aes_gcm::Nonce::<<Aes128Gcm as AeadCore>::NonceSize>::from_slice(
            &encrypted.header.iv.data,
        );
        let cipher = Aes128Gcm::new(dek);
        let cleartext = cipher
            .decrypt(nonce, payload_and_mac.as_slice())
            .map_err(|_| anyhow::anyhow!("AES-GCM decryption failed"))?;

        String::from_utf8(cleartext).map_err(|e| anyhow::anyhow!("utf-8 error: {e}"))
    }
}

fn bundle_to_prekey_bundle(bundle: &legacy_omemo::Bundle) -> PreKeyBundle {
    let spk = bundle.signed_pre_key_public.as_ref().expect("spk");
    let signed_pre_key_id = spk.signed_pre_key_id.expect("spk id");
    let signed_pre_key = PublicKey::deserialize(&spk.data).expect("spk pubkey");
    let sig = &bundle
        .signed_pre_key_signature
        .as_ref()
        .expect("spk sig")
        .data;
    let identity_key =
        IdentityKey::decode(&bundle.identity_key.as_ref().expect("identity key").data)
            .expect("identity key decode");
    let prekey = bundle
        .prekeys
        .as_ref()
        .expect("prekeys")
        .keys
        .first()
        .expect("at least one prekey");
    let pre_key_id = prekey.pre_key_id;
    let pre_key_pub = PublicKey::deserialize(&prekey.data).expect("prekey pubkey");

    PreKeyBundle {
        pre_key: Some((pre_key_id.into(), pre_key_pub)),
        signed_pre_key_id: signed_pre_key_id.into(),
        signed_pre_key_public: signed_pre_key,
        signed_pre_key_signature: sig.to_vec(),
        identity_key,
    }
}
