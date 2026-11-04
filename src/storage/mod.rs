/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */
mod models;
mod schema;

use std::collections::HashMap;
use std::convert::{TryFrom, TryInto};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use aes_gcm::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    Aes256Gcm,
};
use anyhow::{anyhow, Error, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use diesel::prelude::*;
use diesel::r2d2::{ConnectionManager, Pool};
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use secrecy::{ExposeSecret, Secret};
use xmpp_parsers::jid::BareJid;

use crate::account::{Account, Password};
use crate::omemo::{
    CryptoStore, IdentityKey, IdentityKeyPair, PreKeyId, PreKeyRecord, ProtocolAddress,
    Result as OmemoResult, SessionRecord, SignedPreKeyId, SignedPreKeyRecord,
};

const NONCE_LEN: usize = 12;
const DEK_LEN: usize = 32;
const KDF_SALT_LEN: usize = 16;
const KDF_MEMORY: u32 = 65536;
const KDF_TIME: u32 = 3;
const KDF_PARALLELISM: u32 = 1;

#[derive(Debug)]
pub struct PasswordMismatch;

impl std::fmt::Display for PasswordMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "password mismatch: stored DEK cannot be decrypted with the provided password"
        )
    }
}

impl std::error::Error for PasswordMismatch {}

pub use models::{
    OmemoContactDevice, OmemoIdentity, OmemoOwnDevice, OmemoPreKey, OmemoSession, OmemoSignedPreKey,
};

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!();

#[derive(Clone)]
pub struct Storage {
    pub(crate) pool: Pool<ConnectionManager<SqliteConnection>>,
    deks: Arc<Mutex<HashMap<String, Secret<Vec<u8>>>>>,
}

impl Storage {
    #[allow(clippy::unnecessary_debug_formatting)]
    pub fn new(path: PathBuf) -> Result<Self> {
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|e| Error::msg(format!("Invalid path {e:?}")))?;
        let manager = ConnectionManager::<SqliteConnection>::new(path);
        let pool = Pool::builder().build(manager)?;

        let mut conn = pool.get()?;
        conn.run_pending_migrations(MIGRATIONS).unwrap();

        Ok(Self {
            pool,
            deks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn derive_kek(password: &Password, salt: &[u8]) -> Result<[u8; DEK_LEN]> {
        let params = Params::new(KDF_MEMORY, KDF_TIME, KDF_PARALLELISM, Some(DEK_LEN))
            .map_err(|e| anyhow!("Invalid Argon2 params: {e}"))?;
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        let mut kek = [0u8; DEK_LEN];
        argon2
            .hash_password_into(password.expose_secret().as_bytes(), salt, &mut kek)
            .map_err(|e| anyhow!("Argon2 KDF failed: {e}"))?;
        Ok(kek)
    }

    fn aes256gcm_encrypt(key: &[u8; DEK_LEN], plaintext: &[u8]) -> Result<Vec<u8>> {
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("AES key error: {e}"))?;
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext)
            .map_err(|e| anyhow!("Encryption failed: {e}"))?;
        let mut out = nonce.to_vec();
        out.extend(ciphertext);
        Ok(out)
    }

    fn aes256gcm_decrypt(key: &[u8; DEK_LEN], data: &[u8]) -> Result<Vec<u8>> {
        if data.len() < NONCE_LEN {
            return Err(anyhow!("Ciphertext too short"));
        }
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("AES key error: {e}"))?;
        let nonce = aes_gcm::Nonce::from_slice(&data[..NONCE_LEN]);
        cipher
            .decrypt(nonce, &data[NONCE_LEN..])
            .map_err(|_| anyhow!("Decryption failed"))
    }

    pub fn init_account_crypto(&mut self, account: &Account, password: &Password) -> Result<()> {
        use schema::account_crypto_config;
        let bare = account.to_bare().to_string();
        let mut conn = self.pool.get()?;

        let config: Option<models::AccountCryptoConfig> = account_crypto_config::table
            .filter(account_crypto_config::account.eq(&bare))
            .first(&mut conn)
            .optional()?;

        let dek: [u8; DEK_LEN] = if let Some(cfg) = config {
            let salt: [u8; KDF_SALT_LEN] = cfg
                .kdf_salt
                .as_slice()
                .try_into()
                .map_err(|_| anyhow!("Invalid salt length"))?;
            let kek = Self::derive_kek(password, &salt)?;
            let dek_bytes =
                Self::aes256gcm_decrypt(&kek, &cfg.wrapped_dek).map_err(|_| PasswordMismatch)?;
            dek_bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow!("Invalid DEK length in storage"))?
        } else {
            let dek: [u8; DEK_LEN] = rand::random();
            let salt: [u8; KDF_SALT_LEN] = rand::random();
            let kek = Self::derive_kek(password, &salt)?;
            let wrapped_dek = Self::aes256gcm_encrypt(&kek, &dek)?;
            diesel::insert_into(account_crypto_config::table)
                .values((
                    account_crypto_config::account.eq(&bare),
                    account_crypto_config::kdf_salt.eq(salt.as_slice()),
                    account_crypto_config::wrapped_dek.eq(&wrapped_dek),
                ))
                .execute(&mut conn)?;
            dek
        };

        self.deks
            .lock()
            .unwrap()
            .insert(bare, Secret::new(dek.to_vec()));
        Ok(())
    }

    pub fn rewrap_dek(&mut self, account: &Account, new_password: &Password) -> Result<()> {
        use schema::account_crypto_config;
        let bare = account.to_bare().to_string();

        let dek_bytes = self
            .deks
            .lock()
            .unwrap()
            .get(&bare)
            .map(|s| s.expose_secret().clone())
            .ok_or_else(|| {
                anyhow!("No DEK in memory for {bare}; call init_account_crypto first")
            })?;

        let salt: [u8; KDF_SALT_LEN] = rand::random();
        let kek = Self::derive_kek(new_password, &salt)?;
        let wrapped_dek = Self::aes256gcm_encrypt(&kek, &dek_bytes)?;

        let mut conn = self.pool.get()?;
        diesel::update(
            account_crypto_config::table.filter(account_crypto_config::account.eq(&bare)),
        )
        .set((
            account_crypto_config::kdf_salt.eq(salt.as_slice()),
            account_crypto_config::wrapped_dek.eq(&wrapped_dek),
        ))
        .execute(&mut conn)?;
        Ok(())
    }

    /// Re-wrap the DEK when a password change is detected: decrypt with the old password,
    /// re-encrypt with the new password, then cache the DEK for this session.
    pub fn rewrap_dek_with_old(
        &mut self,
        account: &BareJid,
        old_password: &Password,
        new_password: &Password,
    ) -> Result<()> {
        use schema::account_crypto_config;
        let bare = account.to_string();
        let mut conn = self.pool.get()?;

        let cfg: models::AccountCryptoConfig = account_crypto_config::table
            .filter(account_crypto_config::account.eq(&bare))
            .first(&mut conn)?;

        let old_salt: [u8; KDF_SALT_LEN] = cfg
            .kdf_salt
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("Invalid salt length"))?;
        let old_kek = Self::derive_kek(old_password, &old_salt)?;
        let dek_bytes =
            Self::aes256gcm_decrypt(&old_kek, &cfg.wrapped_dek).map_err(|_| PasswordMismatch)?;

        let new_salt: [u8; KDF_SALT_LEN] = rand::random();
        let new_kek = Self::derive_kek(new_password, &new_salt)?;
        let wrapped_dek = Self::aes256gcm_encrypt(&new_kek, &dek_bytes)?;

        diesel::update(
            account_crypto_config::table.filter(account_crypto_config::account.eq(&bare)),
        )
        .set((
            account_crypto_config::kdf_salt.eq(new_salt.as_slice()),
            account_crypto_config::wrapped_dek.eq(&wrapped_dek),
        ))
        .execute(&mut conn)?;

        let dek: [u8; DEK_LEN] = dek_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("Invalid DEK length"))?;
        self.deks
            .lock()
            .unwrap()
            .insert(bare, Secret::new(dek.to_vec()));
        Ok(())
    }

    fn get_dek(&self, bare: &str) -> Result<[u8; DEK_LEN]> {
        let deks = self.deks.lock().unwrap();
        let bytes = deks
            .get(bare)
            .ok_or_else(|| anyhow!("No DEK for account {bare}; was init_account_crypto called?"))?
            .expose_secret();
        bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("Corrupt DEK length"))
    }

    pub fn get_omemo_own_device(&self, account: &Account) -> Result<Option<OmemoOwnDevice>> {
        use schema::omemo_own_device;
        let mut conn = self.pool.get()?;
        let res = omemo_own_device::table
            .filter(omemo_own_device::account.eq(account.to_string()))
            .first(&mut conn)
            .optional()?;
        Ok(res)
    }

    pub fn set_omemo_current_device(
        &mut self,
        account: &Account,
        device_id: u32,
        identity_key_pair: Vec<u8>,
    ) -> Result<OmemoOwnDevice> {
        use schema::omemo_own_device;
        let mut conn = self.pool.get()?;
        let device = diesel::insert_into(omemo_own_device::table)
            .values((
                omemo_own_device::account.eq(account.to_string()),
                omemo_own_device::id.eq::<i64>(device_id.into()),
                omemo_own_device::identity.eq(Some(identity_key_pair)),
            ))
            .get_result(&mut conn)?;
        Ok(device)
    }

    pub fn upsert_omemo_contact_device(
        &mut self,
        account: &Account,
        contact: &BareJid,
        device_id: u32,
    ) -> Result<OmemoContactDevice> {
        use schema::omemo_contact_device;
        let mut conn = self.pool.get()?;
        let result = diesel::insert_into(omemo_contact_device::table)
            .values((
                omemo_contact_device::account.eq(account.to_string()),
                omemo_contact_device::contact.eq(contact.to_string()),
                omemo_contact_device::id.eq::<i64>(device_id.into()),
            ))
            .on_conflict((
                omemo_contact_device::account,
                omemo_contact_device::contact,
                omemo_contact_device::id,
            ))
            .do_nothing()
            .get_result(&mut conn)
            .optional()?;

        let device = match result {
            Some(device) => device,
            None => omemo_contact_device::table
                .filter(omemo_contact_device::account.eq(account.to_string()))
                .filter(omemo_contact_device::contact.eq(contact.to_string()))
                .filter(omemo_contact_device::id.eq::<i64>(device_id.into()))
                .first(&mut conn)?,
        };

        Ok(device)
    }

    pub fn get_all_omemo_contacts(&self, account: &Account) -> Result<Vec<BareJid>> {
        use schema::omemo_contact_device;
        let mut conn = self.pool.get()?;

        Ok(omemo_contact_device::table
            .group_by(omemo_contact_device::contact)
            .select(omemo_contact_device::contact)
            .filter(omemo_contact_device::account.eq(account.to_string()))
            .get_results::<String>(&mut conn)?
            .iter()
            .filter_map(|contact| BareJid::from_str(contact).ok())
            .collect())
    }

    pub fn add_omemo_muc_room(&self, account: &Account, room: &BareJid) -> Result<()> {
        use schema::omemo_muc_room;
        let mut conn = self.pool.get()?;
        diesel::insert_into(omemo_muc_room::table)
            .values((
                omemo_muc_room::account.eq(account.to_string()),
                omemo_muc_room::room.eq(room.to_string()),
            ))
            .on_conflict((omemo_muc_room::account, omemo_muc_room::room))
            .do_nothing()
            .execute(&mut conn)?;
        Ok(())
    }

    pub fn remove_omemo_muc_room(&self, account: &Account, room: &BareJid) -> Result<()> {
        use schema::omemo_muc_room;
        let mut conn = self.pool.get()?;
        diesel::delete(
            omemo_muc_room::table
                .filter(omemo_muc_room::account.eq(account.to_string()))
                .filter(omemo_muc_room::room.eq(room.to_string())),
        )
        .execute(&mut conn)?;
        Ok(())
    }

    pub fn get_omemo_muc_rooms(&self, account: &Account) -> Result<Vec<BareJid>> {
        use schema::omemo_muc_room;
        let mut conn = self.pool.get()?;
        Ok(omemo_muc_room::table
            .filter(omemo_muc_room::account.eq(account.to_string()))
            .select(omemo_muc_room::room)
            .get_results::<String>(&mut conn)?
            .iter()
            .filter_map(|room| BareJid::from_str(room).ok())
            .collect())
    }

    pub fn get_omemo_contact_devices(
        &self,
        account: &Account,
        contact: &BareJid,
    ) -> Result<Vec<OmemoContactDevice>> {
        use schema::omemo_contact_device;
        let mut conn = self.pool.get()?;

        Ok(omemo_contact_device::table
            .filter(omemo_contact_device::account.eq(account.to_string()))
            .filter(omemo_contact_device::contact.eq(contact.to_string()))
            .get_results(&mut conn)?)
    }

    pub fn get_omemo_contact_identities(
        &self,
        account: &Account,
        contact: &BareJid,
    ) -> Result<Vec<IdentityKey>> {
        use schema::omemo_identity;
        let mut conn = self.pool.get()?;

        Ok(omemo_identity::table
            .filter(omemo_identity::account.eq(account.to_string()))
            .filter(omemo_identity::user_id.eq(contact.to_string()))
            .get_results(&mut conn)?
            .into_iter()
            .filter_map(|identity: OmemoIdentity| IdentityKey::decode(&identity.identity).ok())
            .collect())
    }

    pub fn get_omemo_identity_key_pair(&self, account: &Account) -> Result<IdentityKeyPair> {
        log::debug!("Get own identity key pair");
        Ok(self
            .get_omemo_identity_key_pair_and_registration_id(account)?
            .0)
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn get_omemo_identity_key_pair_and_registration_id(
        &self,
        account: &Account,
    ) -> Result<(IdentityKeyPair, u32)> {
        let (id, identity) = self
            .get_omemo_own_device(account)?
            .and_then(|device| Some((device.id, device.identity?)))
            .ok_or(anyhow!("Missing own device identity"))?;
        Ok((IdentityKeyPair::try_from(identity.as_ref())?, id as u32))
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn get_omemo_local_registration_id(&self, account: &Account) -> Result<u32> {
        log::debug!("Get local registration id");
        self.get_omemo_own_device(account)?
            .map(|device| device.id as u32)
            .ok_or(anyhow!("Missing own device"))
    }

    pub fn save_omemo_identity(
        &mut self,
        account: &Account,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<bool> {
        log::debug!("Save {address}'s identity");
        let replaced = match self.get_omemo_identity(account, address)? {
            Some(stored) if &stored == identity => return Ok(false),
            Some(_) => true,
            None => false,
        };
        self.upsert_omemo_identity(account, address, identity)?;
        Ok(replaced)
    }

    /// Trust on first use with a single read: saves `identity` only when no identity
    /// is stored yet, and reports it untrusted when a different one is.
    pub fn save_omemo_identity_if_trusted(
        &mut self,
        account: &Account,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<bool> {
        log::debug!("Save {address}'s identity if trusted");
        match self.get_omemo_identity(account, address)? {
            Some(stored) => Ok(&stored == identity),
            None => {
                self.upsert_omemo_identity(account, address, identity)?;
                Ok(true)
            }
        }
    }

    fn upsert_omemo_identity(
        &mut self,
        account: &Account,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<()> {
        use schema::omemo_identity;
        let mut conn = self.pool.get()?;
        let bytes = identity.serialize();
        diesel::insert_into(omemo_identity::table)
            .values((
                omemo_identity::account.eq(account.to_string()),
                omemo_identity::user_id.eq(address.name()),
                omemo_identity::device_id.eq(i64::from(u32::from(address.device_id()))),
                omemo_identity::identity.eq(&bytes[..]),
            ))
            .on_conflict((
                omemo_identity::account,
                omemo_identity::user_id,
                omemo_identity::device_id,
            ))
            .do_update()
            .set(omemo_identity::identity.eq(&bytes[..]))
            .execute(&mut conn)?;
        Ok(())
    }

    pub fn is_omemo_trusted_identity(
        &self,
        account: &Account,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<bool> {
        log::debug!("Is {address}'s identity trusted?");
        Ok(match self.get_omemo_identity(account, address)? {
            Some(stored) => &stored == identity,
            // TOFU: no stored identity means first contact with this device — trust it.
            None => true,
        })
    }

    pub fn get_omemo_identity(
        &self,
        account: &Account,
        address: &ProtocolAddress,
    ) -> Result<Option<IdentityKey>> {
        use schema::omemo_identity;
        log::debug!("Get {address}'s identity");
        let mut conn = self.pool.get()?;

        Ok(omemo_identity::table
            .filter(omemo_identity::account.eq(account.to_string()))
            .filter(omemo_identity::user_id.eq(address.name()))
            .filter(omemo_identity::device_id.eq(i64::from(u32::from(address.device_id()))))
            .first(&mut conn)
            .optional()?
            .map(|identity: OmemoIdentity| IdentityKey::decode(&identity.identity))
            .transpose()?)
    }

    pub fn load_omemo_session(
        &self,
        account: &Account,
        address: &ProtocolAddress,
    ) -> Result<Option<SessionRecord>> {
        use schema::omemo_session;
        log::debug!("Load session for {address}");
        let mut conn = self.pool.get()?;

        Ok(omemo_session::table
            .filter(omemo_session::account.eq(account.to_string()))
            .filter(omemo_session::user_id.eq(address.name()))
            .filter(omemo_session::device_id.eq(i64::from(u32::from(address.device_id()))))
            .first(&mut conn)
            .optional()?
            .map(|session: OmemoSession| SessionRecord::deserialize(&session.session))
            .transpose()?)
    }

    pub fn store_omemo_session(
        &mut self,
        account: &Account,
        address: &ProtocolAddress,
        session: &SessionRecord,
    ) -> Result<()> {
        use schema::omemo_session;
        log::debug!("Store session for {address}");
        let mut conn = self.pool.get()?;
        let bytes = session.serialize();
        diesel::insert_into(omemo_session::table)
            .values((
                omemo_session::account.eq(account.to_string()),
                omemo_session::user_id.eq(address.name()),
                omemo_session::device_id.eq(i64::from(u32::from(address.device_id()))),
                omemo_session::session.eq(&bytes[..]),
            ))
            .on_conflict((
                omemo_session::account,
                omemo_session::user_id,
                omemo_session::device_id,
            ))
            .do_update()
            .set(omemo_session::session.eq(&bytes[..]))
            .execute(&mut conn)?;

        Ok(())
    }

    pub fn get_omemo_pre_key(
        &self,
        account: &Account,
        pre_key_id: PreKeyId,
    ) -> Result<PreKeyRecord> {
        use schema::omemo_pre_key;
        log::debug!("Get pre key {pre_key_id}");
        let mut conn = self.pool.get()?;

        let stored: OmemoPreKey = omemo_pre_key::table
            .filter(omemo_pre_key::account.eq(account.to_string()))
            .filter(omemo_pre_key::pre_key_id.eq(i64::from(u32::from(pre_key_id))))
            .first(&mut conn)
            .optional()?
            .ok_or_else(|| anyhow!("Pre key {pre_key_id} not found"))?;
        Ok(PreKeyRecord::deserialize(&stored.pre_key)?)
    }

    pub fn get_all_omemo_pre_key(&self, account: &Account) -> Result<Vec<PreKeyRecord>> {
        use schema::omemo_pre_key;
        log::debug!("Get all pre key");
        let mut conn = self.pool.get()?;

        Ok(omemo_pre_key::table
            .filter(omemo_pre_key::account.eq(account.to_string()))
            .get_results(&mut conn)?
            .into_iter()
            .filter_map(|pre_key: OmemoPreKey| {
                PreKeyRecord::deserialize(&pre_key.pre_key)
                    .map_err(|err| {
                        log::warn!(
                            "Undecodable pre key skipped row={} pre_key_id={} error={err}",
                            pre_key.pre_key_pk,
                            pre_key.pre_key_id
                        )
                    })
                    .ok()
            })
            .collect())
    }

    pub fn save_omemo_pre_key(&mut self, account: &Account, pre_key: &PreKeyRecord) -> Result<()> {
        use schema::omemo_pre_key;
        log::debug!("Save pre key {}", pre_key.id);
        let mut conn = self.pool.get()?;
        let bytes = pre_key.serialize();
        diesel::insert_into(omemo_pre_key::table)
            .values((
                omemo_pre_key::account.eq(account.to_string()),
                omemo_pre_key::pre_key_id.eq(i64::from(u32::from(pre_key.id))),
                omemo_pre_key::pre_key.eq(&bytes[..]),
            ))
            .on_conflict((omemo_pre_key::account, omemo_pre_key::pre_key_id))
            .do_update()
            .set(omemo_pre_key::pre_key.eq(&bytes[..]))
            .execute(&mut conn)?;

        Ok(())
    }

    pub fn remove_omemo_pre_key(&mut self, account: &Account, pre_key_id: PreKeyId) -> Result<()> {
        use schema::omemo_pre_key;
        log::debug!("Remove pre key {pre_key_id}");
        let mut conn = self.pool.get()?;

        diesel::delete(
            omemo_pre_key::table
                .filter(omemo_pre_key::account.eq(account.to_string()))
                .filter(omemo_pre_key::pre_key_id.eq(i64::from(u32::from(pre_key_id)))),
        )
        .execute(&mut conn)?;

        Ok(())
    }

    pub fn get_omemo_signed_pre_key(
        &self,
        account: &Account,
        signed_pre_key_id: SignedPreKeyId,
    ) -> Result<SignedPreKeyRecord> {
        use schema::omemo_signed_pre_key;
        log::debug!("Get signed pre key {signed_pre_key_id}");
        let mut conn = self.pool.get()?;

        let stored: OmemoSignedPreKey = omemo_signed_pre_key::table
            .filter(omemo_signed_pre_key::account.eq(account.to_string()))
            .filter(
                omemo_signed_pre_key::signed_pre_key_id.eq(i64::from(u32::from(signed_pre_key_id))),
            )
            .first(&mut conn)
            .optional()?
            .ok_or_else(|| anyhow!("Signed pre key {signed_pre_key_id} not found"))?;
        Ok(SignedPreKeyRecord::deserialize(&stored.signed_pre_key)?)
    }

    pub fn save_omemo_signed_pre_key(
        &mut self,
        account: &Account,
        signed_pre_key: &SignedPreKeyRecord,
    ) -> Result<()> {
        use schema::omemo_signed_pre_key;
        log::debug!("Save signed pre key {}", signed_pre_key.id);
        let mut conn = self.pool.get()?;
        let bytes = signed_pre_key.serialize();
        diesel::insert_into(omemo_signed_pre_key::table)
            .values((
                omemo_signed_pre_key::account.eq(account.to_string()),
                omemo_signed_pre_key::signed_pre_key_id.eq(i64::from(u32::from(signed_pre_key.id))),
                omemo_signed_pre_key::signed_pre_key.eq(&bytes[..]),
            ))
            .on_conflict((
                omemo_signed_pre_key::account,
                omemo_signed_pre_key::signed_pre_key_id,
            ))
            .do_update()
            .set(omemo_signed_pre_key::signed_pre_key.eq(&bytes[..]))
            .execute(&mut conn)?;

        Ok(())
    }

    pub fn save_message_cleartext(
        &mut self,
        account: &Account,
        message_id: &str,
        conversation_jid: &str,
        body: &str,
        from_jid: &str,
        timestamp: &str,
        encrypted: bool,
    ) -> Result<()> {
        use schema::archives;
        let bare = account.to_bare().to_string();
        let dek = self.get_dek(&bare)?;
        let body_enc = Self::aes256gcm_encrypt(&dek, body.as_bytes())?;
        let mut conn = self.pool.get()?;
        diesel::insert_into(archives::table)
            .values((
                archives::account.eq(&bare),
                archives::message_id.eq(message_id),
                archives::conversation_jid.eq(conversation_jid),
                archives::body_enc.eq(&body_enc),
                archives::from_jid.eq(from_jid),
                archives::timestamp.eq(timestamp),
                archives::encrypted.eq(encrypted),
            ))
            .on_conflict((archives::account, archives::message_id))
            .do_update()
            .set(archives::body_enc.eq(&body_enc))
            .execute(&mut conn)?;
        Ok(())
    }

    pub fn get_message_cleartext(
        &self,
        account: &Account,
        message_id: &str,
    ) -> Result<Option<String>> {
        use schema::archives;
        let bare = account.to_bare().to_string();
        let dek = self.get_dek(&bare)?;
        let mut conn = self.pool.get()?;
        let maybe_blob: Option<Vec<u8>> = archives::table
            .filter(archives::account.eq(&bare))
            .filter(archives::message_id.eq(message_id))
            .select(archives::body_enc)
            .first(&mut conn)
            .optional()?;
        match maybe_blob {
            None => Ok(None),
            Some(blob) => {
                let plaintext = Self::aes256gcm_decrypt(&dek, &blob)?;
                Ok(Some(String::from_utf8(plaintext)?))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn make_storage() -> (Storage, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let storage = Storage::new(file.path().to_path_buf()).unwrap();
        (storage, file)
    }

    fn password(s: &str) -> Password {
        Secret::new(s.to_string())
    }

    /// Encrypted message saved under one resource must be decryptable when looked up with a
    /// different resource for the same bare JID.
    #[test]
    fn cleartext_lookup_succeeds_across_resources() {
        let (mut storage, _file) = make_storage();

        let account1 = Account::from_str("alice@example.org/aparte_AAAAA").unwrap();
        let account2 = Account::from_str("alice@example.org/aparte_BBBBB").unwrap();
        let pw = password("hunter2");

        storage.init_account_crypto(&account1, &pw).unwrap();

        storage
            .save_message_cleartext(
                &account1,
                "msg-uuid-x1",
                "bob@example.org",
                "Hello across resources",
                "alice@example.org",
                "2024-01-01T00:00:00Z",
                true,
            )
            .unwrap();

        let result = storage
            .get_message_cleartext(&account2, "msg-uuid-x1")
            .unwrap();
        assert_eq!(
            result.as_deref(),
            Some("Hello across resources"),
            "cleartext stored in one session must be found in a new session with a different resource"
        );
    }

    #[test]
    fn crypto_roundtrip() {
        let (mut storage, _file) = make_storage();
        let account = Account::from_str("alice@example.org/aparte_AAAAA").unwrap();
        let pw = password("correcthorsebatterystaple");

        storage.init_account_crypto(&account, &pw).unwrap();
        storage
            .save_message_cleartext(
                &account,
                "msg-1",
                "bob@example.org",
                "Secret message",
                "alice@example.org",
                "2025-01-01T00:00:00Z",
                true,
            )
            .unwrap();

        let body = storage.get_message_cleartext(&account, "msg-1").unwrap();
        assert_eq!(body.as_deref(), Some("Secret message"));
    }

    #[test]
    fn rewrap_dek_allows_new_password() {
        let (mut storage, _file) = make_storage();
        let account = Account::from_str("alice@example.org/aparte_AAAAA").unwrap();
        let pw_a = password("old_password");
        let pw_b = password("new_password");

        // First session: init + save with password A
        storage.init_account_crypto(&account, &pw_a).unwrap();
        storage
            .save_message_cleartext(
                &account,
                "msg-rekey",
                "bob@example.org",
                "Rekeyed body",
                "alice@example.org",
                "2025-01-01T00:00:00Z",
                true,
            )
            .unwrap();

        // Simulate password change
        storage.rewrap_dek(&account, &pw_b).unwrap();

        // Second session: fresh storage, init with password B
        let path = {
            // We need to reopen with a new storage instance using the same DB file.
            // Clone the pool to simulate "same file but fresh in-memory state".
            let mut storage2 = Storage {
                pool: storage.pool.clone(),
                deks: Arc::new(Mutex::new(HashMap::new())),
            };
            storage2.init_account_crypto(&account, &pw_b).unwrap();
            let body = storage2
                .get_message_cleartext(&account, "msg-rekey")
                .unwrap();
            assert_eq!(body.as_deref(), Some("Rekeyed body"));
        };
        let _ = path;
    }

    #[test]
    fn wrong_password_returns_mismatch() {
        let (mut storage, _file) = make_storage();
        let account = Account::from_str("alice@example.org/aparte_AAAAA").unwrap();
        let pw_a = password("correct");
        let pw_b = password("wrong");

        storage.init_account_crypto(&account, &pw_a).unwrap();

        // Simulate new session with wrong password
        let mut storage2 = Storage {
            pool: storage.pool.clone(),
            deks: Arc::new(Mutex::new(HashMap::new())),
        };
        let err = storage2.init_account_crypto(&account, &pw_b).unwrap_err();
        assert!(
            err.downcast_ref::<PasswordMismatch>().is_some(),
            "expected PasswordMismatch, got: {err}"
        );
    }

    mod omemo_store {
        use super::*;
        use crate::omemo::{
            message_decrypt, message_encrypt, process_prekey_bundle, CiphertextMessage, DeviceId,
            KeyPair, PreKeyBundle,
        };
        use rand::thread_rng;

        const FIXED_TIMESTAMP: u64 = 1_700_000_000;

        struct Device {
            omemo: OmemoStorage,
            _file: tempfile::NamedTempFile,
            address: ProtocolAddress,
            identity: IdentityKeyPair,
            signed_pre_key: KeyPair,
            signature: Vec<u8>,
            pre_key: KeyPair,
        }

        fn provision(jid: &str, device_id: u32) -> Device {
            let (mut storage, file) = make_storage();
            let account = Account::from_str(&format!("{jid}/aparte_AAAAA")).unwrap();
            let mut rng = thread_rng();
            let identity = IdentityKeyPair::generate(&mut rng);
            storage
                .set_omemo_current_device(&account, device_id, identity.serialize().to_vec())
                .unwrap();
            let mut omemo = OmemoStorage::new(account, storage);

            let pre_key = KeyPair::generate(&mut rng);
            omemo
                .save_pre_key(&PreKeyRecord {
                    id: 1.into(),
                    key_pair: pre_key.clone(),
                })
                .unwrap();
            let signed =
                SignedPreKeyRecord::generate(0.into(), FIXED_TIMESTAMP, &identity, &mut rng);
            omemo.save_signed_pre_key(&signed).unwrap();

            Device {
                omemo,
                _file: file,
                address: ProtocolAddress::new(jid.to_string(), DeviceId::from(device_id)),
                identity,
                signed_pre_key: signed.key_pair,
                signature: signed.signature,
                pre_key,
            }
        }

        fn bundle_of(device: &Device) -> PreKeyBundle {
            PreKeyBundle {
                pre_key: Some((1.into(), device.pre_key.public_key)),
                signed_pre_key_id: 0.into(),
                signed_pre_key_public: device.signed_pre_key.public_key,
                signed_pre_key_signature: device.signature.clone(),
                identity_key: *device.identity.identity_key(),
            }
        }

        fn start_session(from: &mut Device, to: &Device) {
            process_prekey_bundle(
                &to.address,
                &mut from.omemo,
                &bundle_of(to),
                &mut thread_rng(),
            )
            .unwrap();
        }

        fn encrypt(from: &mut Device, to: &Device, plaintext: &[u8]) -> CiphertextMessage {
            message_encrypt(plaintext, &to.address, &mut from.omemo).unwrap()
        }

        fn decrypt(
            to: &mut Device,
            from: &Device,
            message: &CiphertextMessage,
        ) -> OmemoResult<Vec<u8>> {
            message_decrypt(message, &from.address, &mut to.omemo, &mut thread_rng())
                .map(|(plaintext, _)| plaintext)
        }

        fn devices() -> (Device, Device) {
            (
                provision("alice@example.org", 7),
                provision("bob@example.org", 4242),
            )
        }

        #[test]
        fn own_identity_key_pair_roundtrips_through_storage() {
            let (_, bob) = devices();
            let stored = bob.omemo.get_identity_key_pair().unwrap();
            assert_eq!(stored.serialize(), bob.identity.serialize());
            assert_eq!(bob.omemo.get_local_registration_id().unwrap(), 4242);
            let (pair, registration_id) = bob
                .omemo
                .get_identity_key_pair_and_registration_id()
                .unwrap();
            assert_eq!(pair.serialize(), bob.identity.serialize());
            assert_eq!(registration_id, 4242);
        }

        #[test]
        fn remote_identity_is_stored_and_trusted_on_first_use_only() {
            let (alice, mut bob) = devices();
            let first = *IdentityKeyPair::generate(&mut thread_rng()).identity_key();
            let other = *IdentityKeyPair::generate(&mut thread_rng()).identity_key();
            let address = &alice.address;

            assert!(bob.omemo.is_trusted_identity(address, &first).unwrap());
            assert!(!bob.omemo.save_identity(address, &first).unwrap());
            assert_eq!(
                bob.omemo
                    .storage
                    .get_omemo_identity(&bob.omemo.account, address)
                    .unwrap(),
                Some(first)
            );
            assert!(bob.omemo.is_trusted_identity(address, &first).unwrap());
            assert!(!bob.omemo.is_trusted_identity(address, &other).unwrap());
            assert!(bob.omemo.save_identity(address, &other).unwrap());
            assert_eq!(
                bob.omemo
                    .storage
                    .get_omemo_identity(&bob.omemo.account, address)
                    .unwrap(),
                Some(other)
            );
        }

        #[test]
        fn identity_is_saved_if_trusted_on_first_use_only() {
            let (alice, mut bob) = devices();
            let first = *IdentityKeyPair::generate(&mut thread_rng()).identity_key();
            let other = *IdentityKeyPair::generate(&mut thread_rng()).identity_key();
            let address = &alice.address;
            let stored = |bob: &Device| {
                bob.omemo
                    .storage
                    .get_omemo_identity(&bob.omemo.account, address)
                    .unwrap()
            };

            assert!(bob.omemo.save_identity_if_trusted(address, &first).unwrap());
            assert_eq!(stored(&bob), Some(first));
            assert!(bob.omemo.save_identity_if_trusted(address, &first).unwrap());
            assert!(!bob.omemo.save_identity_if_trusted(address, &other).unwrap());
            assert_eq!(stored(&bob), Some(first));
        }

        #[test]
        fn pre_key_and_signed_pre_key_roundtrip_through_storage() {
            let (_, bob) = devices();
            let pre_key = bob.omemo.get_pre_key(1.into()).unwrap();
            assert_eq!(pre_key.key_pair.public_key, bob.pre_key.public_key);
            assert_eq!(
                pre_key.key_pair.private_key.serialize(),
                bob.pre_key.private_key.serialize()
            );
            let account = bob.omemo.account.clone();
            assert_eq!(
                bob.omemo
                    .storage
                    .get_all_omemo_pre_key(&account)
                    .unwrap()
                    .len(),
                1
            );

            let signed = bob.omemo.get_signed_pre_key(0.into()).unwrap();
            assert_eq!(signed.key_pair.public_key, bob.signed_pre_key.public_key);
            assert_eq!(signed.signature, bob.signature);
            assert_eq!(signed.timestamp, FIXED_TIMESTAMP);
        }

        #[test]
        fn removed_pre_key_is_gone() {
            let (_, mut bob) = devices();
            bob.omemo.remove_pre_key(1.into()).unwrap();
            assert!(bob.omemo.get_pre_key(1.into()).is_err());
        }

        #[test]
        fn incoming_prekey_message_establishes_a_persisted_session() {
            let (mut alice, mut bob) = devices();
            start_session(&mut alice, &bob);

            let first = encrypt(&mut alice, &bob, b"hello bob");
            assert_eq!(decrypt(&mut bob, &alice, &first).unwrap(), b"hello bob");

            assert!(bob.omemo.get_pre_key(1.into()).is_err());
            assert!(bob.omemo.load_session(&alice.address).unwrap().is_some());
            assert!(bob
                .omemo
                .storage
                .get_omemo_identity(&bob.omemo.account, &alice.address)
                .unwrap()
                .is_some());
        }

        fn write_raw_session(device: &Device, remote: &ProtocolAddress, bytes: &[u8]) {
            use schema::omemo_session;
            let mut conn = device.omemo.storage.pool.get().unwrap();
            diesel::insert_into(omemo_session::table)
                .values((
                    omemo_session::account.eq(device.omemo.account.to_string()),
                    omemo_session::user_id.eq(remote.name()),
                    omemo_session::device_id.eq(i64::from(u32::from(remote.device_id()))),
                    omemo_session::session.eq(bytes),
                ))
                .execute(&mut conn)
                .unwrap();
        }

        fn write_raw_pre_key(device: &Device, pre_key_id: i64, bytes: &[u8]) {
            use schema::omemo_pre_key;
            let mut conn = device.omemo.storage.pool.get().unwrap();
            diesel::insert_into(omemo_pre_key::table)
                .values((
                    omemo_pre_key::account.eq(device.omemo.account.to_string()),
                    omemo_pre_key::pre_key_id.eq(pre_key_id),
                    omemo_pre_key::pre_key.eq(bytes),
                ))
                .execute(&mut conn)
                .unwrap();
        }

        #[test]
        fn undecodable_session_is_reported_as_invalid_state() {
            let (alice, bob) = devices();
            write_raw_session(&bob, &alice.address, &[0xFF; 8]);
            let err = bob.omemo.load_session(&alice.address).err().unwrap();
            assert!(
                err.to_string().starts_with("invalid session state"),
                "{}",
                err
            );
        }

        #[test]
        fn incoming_prekey_message_replaces_an_undecodable_session() {
            let (mut alice, mut bob) = devices();
            write_raw_session(&bob, &alice.address, &[0xFF; 8]);
            start_session(&mut alice, &bob);

            let first = encrypt(&mut alice, &bob, b"hello bob");
            assert_eq!(decrypt(&mut bob, &alice, &first).unwrap(), b"hello bob");
            assert!(bob.omemo.load_session(&alice.address).unwrap().is_some());
        }

        #[test]
        fn undecodable_pre_key_rows_are_skipped() {
            let (_, bob) = devices();
            write_raw_pre_key(&bob, 2, &[0xFF; 8]);
            let account = bob.omemo.account.clone();
            let pre_keys = bob.omemo.storage.get_all_omemo_pre_key(&account).unwrap();
            assert_eq!(pre_keys.len(), 1);
            assert_eq!(pre_keys[0].key_pair.public_key, bob.pre_key.public_key);
        }

        #[test]
        fn conversation_continues_after_reopening_storage() {
            let (mut alice, mut bob) = devices();
            start_session(&mut alice, &bob);
            let first = encrypt(&mut alice, &bob, b"one");
            decrypt(&mut bob, &alice, &first).unwrap();

            let account = bob.omemo.account.clone();
            bob.omemo = OmemoStorage::new(account, bob.omemo.storage.clone());

            let reply = encrypt(&mut bob, &alice, b"two");
            assert_eq!(decrypt(&mut alice, &bob, &reply).unwrap(), b"two");

            let third = encrypt(&mut alice, &bob, b"three");
            assert!(matches!(third, CiphertextMessage::RatchetMessage(_)));
            assert_eq!(decrypt(&mut bob, &alice, &third).unwrap(), b"three");
        }
    }
}

#[derive(Clone)]
pub struct OmemoStorage {
    pub account: Account,
    pub storage: Storage,
}

impl OmemoStorage {
    pub fn new(account: Account, storage: Storage) -> Self {
        Self { account, storage }
    }
}

impl CryptoStore for OmemoStorage {
    fn get_identity_key_pair(&self) -> OmemoResult<IdentityKeyPair> {
        Ok(self.storage.get_omemo_identity_key_pair(&self.account)?)
    }

    fn get_local_registration_id(&self) -> OmemoResult<u32> {
        Ok(self
            .storage
            .get_omemo_local_registration_id(&self.account)?)
    }

    fn get_identity_key_pair_and_registration_id(&self) -> OmemoResult<(IdentityKeyPair, u32)> {
        Ok(self
            .storage
            .get_omemo_identity_key_pair_and_registration_id(&self.account)?)
    }

    fn save_identity(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> OmemoResult<bool> {
        Ok(self
            .storage
            .save_omemo_identity(&self.account, address, identity)?)
    }

    fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> OmemoResult<bool> {
        Ok(self
            .storage
            .is_omemo_trusted_identity(&self.account, address, identity)?)
    }

    fn save_identity_if_trusted(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> OmemoResult<bool> {
        Ok(self
            .storage
            .save_omemo_identity_if_trusted(&self.account, address, identity)?)
    }

    fn load_session(&self, address: &ProtocolAddress) -> OmemoResult<Option<SessionRecord>> {
        Ok(self.storage.load_omemo_session(&self.account, address)?)
    }

    fn store_session(
        &mut self,
        address: &ProtocolAddress,
        session: &SessionRecord,
    ) -> OmemoResult<()> {
        Ok(self
            .storage
            .store_omemo_session(&self.account, address, session)?)
    }

    fn get_pre_key(&self, pre_key_id: PreKeyId) -> OmemoResult<PreKeyRecord> {
        Ok(self.storage.get_omemo_pre_key(&self.account, pre_key_id)?)
    }

    fn save_pre_key(&mut self, pre_key: &PreKeyRecord) -> OmemoResult<()> {
        Ok(self.storage.save_omemo_pre_key(&self.account, pre_key)?)
    }

    fn remove_pre_key(&mut self, pre_key_id: PreKeyId) -> OmemoResult<()> {
        Ok(self
            .storage
            .remove_omemo_pre_key(&self.account, pre_key_id)?)
    }

    fn get_signed_pre_key(
        &self,
        signed_pre_key_id: SignedPreKeyId,
    ) -> OmemoResult<SignedPreKeyRecord> {
        Ok(self
            .storage
            .get_omemo_signed_pre_key(&self.account, signed_pre_key_id)?)
    }

    fn save_signed_pre_key(&mut self, signed_pre_key: &SignedPreKeyRecord) -> OmemoResult<()> {
        Ok(self
            .storage
            .save_omemo_signed_pre_key(&self.account, signed_pre_key)?)
    }
}
