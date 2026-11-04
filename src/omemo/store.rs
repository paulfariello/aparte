use super::address::{PreKeyId, ProtocolAddress, SignedPreKeyId};
use super::error::{Error, Result};
use super::identity::{IdentityKey, IdentityKeyPair};
use super::state::{PreKeyRecord, SessionRecord, SignedPreKeyRecord};

pub trait CryptoStore {
    fn get_identity_key_pair(&self) -> Result<IdentityKeyPair>;
    fn get_local_registration_id(&self) -> Result<u32>;
    fn save_identity(&mut self, address: &ProtocolAddress, identity: &IdentityKey) -> Result<bool>;
    fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<bool>;

    fn load_session(&self, address: &ProtocolAddress) -> Result<Option<SessionRecord>>;
    fn store_session(&mut self, address: &ProtocolAddress, record: &SessionRecord) -> Result<()>;

    fn get_pre_key(&self, id: PreKeyId) -> Result<PreKeyRecord>;
    fn save_pre_key(&mut self, record: &PreKeyRecord) -> Result<()>;
    fn remove_pre_key(&mut self, id: PreKeyId) -> Result<()>;

    fn get_signed_pre_key(&self, id: SignedPreKeyId) -> Result<SignedPreKeyRecord>;
    fn save_signed_pre_key(&mut self, record: &SignedPreKeyRecord) -> Result<()>;

    /// Stores keeping both in one record can override it to read that record once.
    fn get_identity_key_pair_and_registration_id(&self) -> Result<(IdentityKeyPair, u32)> {
        Ok((
            self.get_identity_key_pair()?,
            self.get_local_registration_id()?,
        ))
    }

    /// Trust on first use: returns false, saving nothing, when a different identity
    /// is stored. Stores backed by a database can override it to read the row once.
    fn save_identity_if_trusted(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<bool> {
        if !self.is_trusted_identity(address, identity)? {
            return Ok(false);
        }
        self.save_identity(address, identity)?;
        Ok(true)
    }

    fn ensure_trusted(&self, address: &ProtocolAddress, identity: &IdentityKey) -> Result<()> {
        if self.is_trusted_identity(address, identity)? {
            Ok(())
        } else {
            Err(Error::UntrustedIdentity(address.to_string()))
        }
    }

    /// A record that no longer decodes cannot be repaired; a new session from the
    /// peer replaces it instead of failing every incoming pre key message forever.
    fn load_session_or_default(&self, address: &ProtocolAddress) -> Result<SessionRecord> {
        match self.load_session(address) {
            Ok(record) => Ok(record.unwrap_or_default()),
            Err(Error::InvalidState(why)) => {
                log::warn!("Undecodable session record replaced address={address} error={why}");
                Ok(SessionRecord::default())
            }
            Err(err) => Err(err),
        }
    }
}
