use std::convert::TryInto;

use curve25519_dalek::constants::ED25519_BASEPOINT_TABLE;
use curve25519_dalek::edwards::EdwardsPoint;
use curve25519_dalek::montgomery::MontgomeryPoint;
use curve25519_dalek::scalar::{clamp_integer, Scalar};
use rand::{CryptoRng, Rng};
use sha2::{Digest, Sha512};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::error::{Error, Result};

const KEY_TYPE_CURVE25519: u8 = 0x05;
const KEY_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PublicKey([u8; KEY_LEN]);

impl PublicKey {
    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        match bytes.split_first() {
            Some((&KEY_TYPE_CURVE25519, key)) if key.len() == KEY_LEN => {
                let mut raw = [0u8; KEY_LEN];
                raw.copy_from_slice(key);
                if has_small_order(&raw) {
                    return Err(Error::InvalidKey("small order public key"));
                }
                Ok(Self(raw))
            }
            Some((&KEY_TYPE_CURVE25519, _)) => Err(Error::InvalidKey("bad key length")),
            Some(_) => Err(Error::InvalidKey("unknown key type")),
            None => Err(Error::InvalidKey("empty key")),
        }
    }

    pub fn serialize(&self) -> [u8; KEY_LEN + 1] {
        let mut out = [KEY_TYPE_CURVE25519; KEY_LEN + 1];
        out[1..].copy_from_slice(&self.0);
        out
    }

    /// Accepts signatures whose sign bit travels in the top bit of the last byte,
    /// as produced by libsignal-protocol-java based clients.
    pub fn verify_signature(&self, message: &[u8], signature: &[u8]) -> bool {
        let signature: &[u8; SIGNATURE_LEN] = match signature.try_into() {
            Ok(signature) => signature,
            Err(_) => return false,
        };
        let sign_bit = (signature[SIGNATURE_LEN - 1] & 0x80) >> 7;
        let a = match MontgomeryPoint(self.0).to_edwards(sign_bit) {
            Some(point) => point,
            None => return false,
        };
        let mut s = [0u8; 32];
        s.copy_from_slice(&signature[32..]);
        s[31] &= 0x7f;
        let s = match Option::<Scalar>::from(Scalar::from_canonical_bytes(s)) {
            Some(s) => s,
            None => return false,
        };

        let mut hash = Sha512::new();
        hash.update(&signature[..32]);
        hash.update(a.compress().as_bytes());
        hash.update(message);
        let h = scalar_from_hash(hash);
        let r_check = EdwardsPoint::vartime_double_scalar_mul_basepoint(&h, &-a, &s);
        r_check.compress().as_bytes().ct_eq(&signature[..32]).into()
    }
}

#[derive(Clone)]
pub struct PrivateKey(Zeroizing<[u8; KEY_LEN]>);

impl std::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateKey(..)")
    }
}

impl PrivateKey {
    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        let raw: [u8; KEY_LEN] = bytes
            .try_into()
            .map_err(|_| Error::InvalidKey("bad private key length"))?;
        Ok(Self(Zeroizing::new(raw)))
    }

    pub fn serialize(&self) -> Vec<u8> {
        self.0.to_vec()
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey(MontgomeryPoint::mul_base_clamped(*self.0).0)
    }

    pub fn calculate_agreement(
        &self,
        their_public_key: &PublicKey,
    ) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        let shared = Zeroizing::new(MontgomeryPoint(their_public_key.0).mul_clamped(*self.0).0);
        if shared.ct_eq(&[0u8; KEY_LEN]).into() {
            return Err(Error::InvalidKey("non contributory agreement"));
        }
        Ok(shared)
    }

    /// XEdDSA over the Curve25519 key itself. The sign bit of the Edwards public
    /// key is not forced to zero but carried in the top bit of the last signature
    /// byte, which is what libsignal-protocol-java verifiers expect.
    pub fn calculate_signature<R: CryptoRng + Rng>(
        &self,
        message: &[u8],
        csprng: &mut R,
    ) -> [u8; SIGNATURE_LEN] {
        let mut nonce = [0u8; 64];
        csprng.fill_bytes(&mut nonce);

        let mut a = Scalar::from_bytes_mod_order(clamp_integer(*self.0));
        let big_a = (&a * ED25519_BASEPOINT_TABLE).compress();
        let sign_bit = big_a.as_bytes()[31] & 0x80;

        let mut hash1 = Sha512::new();
        hash1.update([0xFEu8]);
        hash1.update([0xFFu8; 31]);
        hash1.update(*self.0);
        hash1.update(message);
        hash1.update(nonce);
        let mut r = scalar_from_hash(hash1);
        let big_r = (&r * ED25519_BASEPOINT_TABLE).compress();

        let mut hash = Sha512::new();
        hash.update(big_r.as_bytes());
        hash.update(big_a.as_bytes());
        hash.update(message);
        let h = scalar_from_hash(hash);
        let s = h * a + r;

        let mut signature = [0u8; SIGNATURE_LEN];
        signature[..32].copy_from_slice(big_r.as_bytes());
        signature[32..].copy_from_slice(s.as_bytes());
        signature[SIGNATURE_LEN - 1] = (signature[SIGNATURE_LEN - 1] & 0x7f) | sign_bit;
        nonce.zeroize();
        a.zeroize();
        r.zeroize();
        signature
    }
}

#[derive(Clone, Debug)]
pub struct KeyPair {
    pub public_key: PublicKey,
    pub private_key: PrivateKey,
}

impl KeyPair {
    pub fn generate<R: CryptoRng + Rng>(csprng: &mut R) -> Self {
        let mut raw = Zeroizing::new([0u8; KEY_LEN]);
        csprng.fill_bytes(&mut *raw);
        let private_key = PrivateKey(Zeroizing::new(clamp_integer(*raw)));
        Self {
            public_key: private_key.public_key(),
            private_key,
        }
    }

    pub fn new(public_key: PublicKey, private_key: PrivateKey) -> Self {
        Self {
            public_key,
            private_key,
        }
    }
}

fn scalar_from_hash(hash: Sha512) -> Scalar {
    Scalar::from_bytes_mod_order_wide(&hash.finalize().into())
}

fn has_small_order(raw: &[u8; KEY_LEN]) -> bool {
    MontgomeryPoint(*raw)
        .to_edwards(0)
        .map_or(true, |point| point.is_small_order())
}
