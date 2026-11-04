# In-tree OMEMO crypto

## Problem

`libsignal-protocol` is a git dependency (`signalapp/libsignal`, tag `v0.20.0`).
It is not on crates.io, so `cargo publish` of aparte is blocked. It is also
licensed AGPL-3.0-only while aparte is MPL-2.0, which is a second reason to
stop depending on it (and a reason the replacement must be written from the
public specifications, never by copying libsignal source).

## Current surface

Aparte speaks legacy OMEMO (`eu.siacs.conversations.axolotl`, XEP-0384 0.3):
AES-128-GCM payload, 16 byte key + 16 byte GCM tag wrapped per device with a
Signal (axolotl v3) session message. All of the following is used from
`libsignal_protocol`:

| Flow | Types and functions | Where |
| --- | --- | --- |
| Device provisioning | `IdentityKeyPair::generate/serialize/try_from`, `KeyPair::generate`, `PrivateKey::calculate_signature` (XEdDSA), `PreKeyRecord`, `SignedPreKeyRecord`, `PreKeyId`, `SignedPreKeyId` | `mods/omemo.rs` |
| Bundle publication | `SignedPreKeyRecord::public_key/signature`, `PublicKey::serialize`, `IdentityKeyPair::public_key` | `mods/omemo.rs` |
| Bundle consumption (outgoing session) | `PublicKey::deserialize`, `IdentityKey::decode`, `PreKeyBundle::new`, `process_prekey_bundle` (X3DH initiator, verifies the signed prekey signature) | `OmemoEngine::update_bundle` |
| Encrypt | `message_encrypt`, `CiphertextMessage::{SignalMessage, PreKeySignalMessage}`, `ProtocolAddress` | `mods/omemo.rs` |
| Decrypt | `SignalMessage::try_from`, `PreKeySignalMessage::try_from`, `message_decrypt` (X3DH responder, prekey consumption, double ratchet) | `mods/omemo.rs` |
| Fingerprints | `PublicKey::serialize` | `fingerprint()` |
| Persistence | `IdentityKeyStore`, `SessionStore`, `PreKeyStore`, `SignedPreKeyStore`, `SenderKeyStore` (unused, stubbed), `SessionRecord::serialize/deserialize`, `PreKeyRecord::serialize/deserialize`, `SignedPreKeyRecord::serialize/deserialize`, `IdentityKey::decode/serialize`, `Direction`, `Context`, `SignalProtocolError` | `storage/mod.rs` (`SignalStorage`, `Storage::*omemo*`) |
| Test oracle | `InMemSignalProtocolStore` simulating a remote contact | `tests/common/omemo.rs` |

Not used: sender keys / group cipher, sealed sender, fingerprints module,
Kyber/PQ, `SessionRecord` inspection helpers. These are out of scope.

## Wire and storage formats to preserve

Interop with Conversations, Dino, Monal, Gajim (python-axolotl) requires:

- Keys: 32 byte Curve25519; serialized as 33 bytes with a leading `0x05`.
  Identity public key in the bundle is the 33 byte form (Curve25519 Montgomery
  point, not Ed25519).
- Signature over the 33 byte serialized signed prekey: XEdDSA (Curve25519 key
  used with Ed25519-style signature), 64 bytes. The signer stores the sign
  bit of its Edwards public key in the top bit of the last signature byte;
  verification converts the Montgomery point to the Edwards point with that
  sign bit and clears the bit before reading `s`.
- Message version byte `0x33` (current 3, minimum 3) as first byte of
  Signal's `SignalMessage` and `PreKeySignalMessage` (`RatchetMessage` and
  `PreKeyMessage` in-tree).
- `SignalMessage` = `0x33 || protobuf{ratchet_key=1, counter=2,
  previous_counter=3, ciphertext=4} || mac[0..8]`, where
  `mac = HMAC-SHA256(mac_key, sender_identity(33) || receiver_identity(33) ||
  version||protobuf)`.
- `PreKeySignalMessage` = `0x33 || protobuf{pre_key_id=1, base_key=2,
  identity_key=3, message=4, registration_id=5, signed_pre_key_id=6}`.
- Ciphertext: AES-256-CBC with PKCS#7. Key, mac key and IV (32+32+16) come from
  `HKDF-SHA256(salt=none, ikm=HMAC-SHA256(chain_key, 0x01), info="WhisperMessageKeys")`.
  Chain advance: `HMAC-SHA256(chain_key, 0x02)`.
- Root ratchet: `HKDF-SHA256(salt=root_key, ikm=DH, info="WhisperRatchet")` ->
  64 bytes, new root key then chain key.
- X3DH (initiator): `0xFF*32 || DH(IKa,SPKb) || DH(EKa,IKb) || DH(EKa,SPKb) ||
  DH(EKa,OPKb)`, `HKDF-SHA256(salt=none, info="WhisperText")` -> root key,
  chain key. Initiator then performs a first sending ratchet step against the
  responder's signed prekey.
- Limits: 2000 skipped message keys per chain, 5 receiver chains, 40 archived
  sessions, 25000 maximum forward jump.
- Persisted blobs in SQLite (`omemo_*` tables) are libsignal protobufs from
  `storage.proto`: `RecordStructure` (sessions), `PreKeyRecordStructure`,
  `SignedPreKeyRecordStructure`, `IdentityKeyPairStructure`; identity keys are
  the raw 33 byte encoding. Existing databases must keep working without a
  migration, so the replacement serializes to exactly those protobufs. A
  frozen fixture (`src/omemo/fixtures/libsignal_v0_20.txt`) pins this.

## Design

Naming: the module is `omemo`, not `signal`. XEP-0384 only borrows the Signal
protocol (X3DH, Double Ratchet, XEdDSA) and does not mandate Signal's crypto
stack, so the implementation is named after the protocol it serves and stays
wire compatible with Signal's. libsignal appears only as a dev-dependency
interop oracle.

Module `src/omemo/` (not a separate crate: the CLI is a binary crate and the
types never leave the process; moving to a crate later is mechanical).
It keeps the libsignal names for the subset above so the swap in `storage` and
`mods/omemo` stays close to a type substitution, but drops libsignal's shapes
where nothing needs them: one synchronous store trait (Aparte only ever
resolved the futures with `now_or_never`) and plain record structs.

```
src/omemo/
  curve.rs      PublicKey, PrivateKey, KeyPair, DH, XEdDSA sign/verify
  identity.rs   IdentityKey, IdentityKeyPair
  address.rs    ProtocolAddress, DeviceId
  proto.rs      prost structs (hand written, no protoc) for storage + wire
  message.rs    RatchetMessage, PreKeyMessage (serialize, parse, mac)
  ratchet.rs    HKDF/HMAC chain and root key derivation, X3DH
  state.rs      SessionRecord, SessionState, key records
  session.rs    process_prekey_bundle
  cipher.rs     message_encrypt, message_decrypt
  store.rs      CryptoStore (identity, session, pre key and signed pre key persistence)
```

Crates (all already in `Cargo.lock` transitively, so no new supply chain):
`curve25519-dalek 3` + `x25519-dalek 1` (Montgomery arithmetic needed for
XEdDSA), `sha2 0.9`, `hmac 0.11`, `hkdf 0.11`, `aes 0.7` + `block-modes 0.8`
(CBC), `prost 0.9`, `subtle`, `zeroize`, `rand 0.7`. Moving all of them to the
current RustCrypto generation (and dropping the `rand 0.7` pin) is a separate,
later chore.

## Test strategy

1. Characterization suite (committed first, passes against libsignal):
   storage round-trips in `src/storage/mod.rs`, e2e `tests/omemo.rs`. The
   libsignal-only wire-layout assertions were replaced by the oracle pairings
   below and now live in `src/omemo/interop/wire.rs`.
2. Interop with libsignal as dev-dependency oracle, both directions: initiator
   and responder roles, prekey and plain messages, multi-round ratchet,
   out-of-order inside a chain, late message after a ratchet step, replay,
   tamper, bundle signature forgery, record serialization crossing
   implementations (a session written by one is continued by the other).
3. Golden fixture: libsignal-written session record continues in the new code.
4. Property-style randomized conversations (random direction and delivery
   order) against the oracle.
5. Known-answer vectors for HKDF/HMAC/XEdDSA taken from the published specs.

## Security risks of hand-rolled crypto

- Constant-time: MAC comparison via `subtle`; scalar and DH from dalek only.
- Zeroization: key material wrapped in `Zeroize`/`ZeroizeOnDrop` types, no
  `Clone` on private keys unless explicit.
- Skipped message keys: bounded (2000/chain, 25000 jump) to avoid DoS; a key
  is removed on use (replay rejected); failed MAC must not advance or mutate
  persisted state. Before the MAC verifies, a forward jump costs one HMAC per
  skipped counter and derives only the target counter's message keys; the
  skipped keys (at most the last 2000) are derived only after it verifies.
- Session state mutation atomicity: verify read only, commit only after MAC
  and padding verify; the remote identity is saved only after that too.
- XEdDSA: the nonce must be derived from the private key and a 64 byte random
  per XEdDSA spec; verification must reject small-order and non-canonical
  points. This is the most delicate piece.
- No unsafe, no custom primitives; only composition of audited crates.
- No independent audit is available. libsignal and its Java/C ancestors have
  had formal review; ours would not.

## Effort

Roughly 1.5k lines of Rust plus about the same in tests. A working,
interoperable core is a few days; the long tail (edge cases around duplicate
prekey messages, archived-session promotion, error-path state integrity,
audit) is what makes it open-ended.

## Alternatives

| Option | Publishable | Effort | Risk |
| --- | --- | --- | --- |
| Keep libsignal git dep, ship via git/Nix/AUR only | no (crates.io) | none | AGPL conflict remains |
| Vendored fork published as e.g. `libsignal-protocol-syft` | yes | low | third-party maintenance, same AGPL conflict, stale (rand 0.7, old dalek) |
| In-tree implementation (this document) | yes | high | unaudited crypto, but oracle-tested |

## Outcome

See the section appended after the attempt.
