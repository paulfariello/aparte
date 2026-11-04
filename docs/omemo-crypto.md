# In-tree OMEMO crypto

## Problem

`libsignal-protocol` is a git dependency (`signalapp/libsignal`, tag `v0.20.0`).
It is not on crates.io, so `cargo publish` of aparte is blocked. It is also
licensed AGPL-3.0-only while aparte is MPL-2.0, which is a second reason to
stop depending on it (and a reason the replacement must be written from the
public specifications, never by copying libsignal source).

## Before: the libsignal surface being replaced

Aparte speaks legacy OMEMO (`eu.siacs.conversations.axolotl`, XEP-0384 0.3):
AES-128-GCM payload, 16 byte key + 16 byte GCM tag wrapped per device with a
Signal (axolotl v3) session message. All of the following was used from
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
- Zeroization is partial. Derived root, chain and message keys and DH outputs
  are held in `Zeroizing` buffers and wiped on drop, but the private and nonce
  scalars of an XEdDSA signature are not. Persisted
  session keys (root, chain and skipped message keys, ratchet private keys)
  live as plain `Vec<u8>` inside the prost `SessionStructure` and are copied
  when records are decoded, serialized and archived; serialization outputs and
  some curve25519-dalek temporaries are not wiped either.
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

Implemented in `src/omemo/` (about 1.8k lines of production code in 11 modules plus the `interop` test module, 1.3k of tests) and wired into
`storage` and `mods/omemo`. `libsignal-protocol` is now a dev-dependency only:
it is the oracle for `src/omemo/interop/` and the simulated remote contact in
`tests/common/omemo.rs`.

Verification:

- 32 interop tests (8 scenarios: handshake, prekey bursts, out-of-order prekey
  messages, 60 round shuffled conversations with delayed messages, late
  message across a ratchet step, replay, tamper, forged and bit-flipped bundle
  signature), each run for the four initiator/responder pairings of
  in-tree and libsignal.
- 10 wire-layout tests on the in-tree code (key and identity pair encodings,
  message version byte, MAC length, ratchet stepping, stored registration ids,
  consumed one time pre key) and 3 skipped-key limit tests.
- 12 migration scenarios: a conversation started with one implementation is
  snapshotted (identity, prekeys, session records) and continued by the other,
  for both roles and before the first message.
- 12 hostile-input tests in `src/omemo/interop/hostile.rs`: forged ratchet key
  and forged counter leave state untouched; a rejected 25000 forward jump
  derives one set of message keys and an accepted 4000 jump derives only the
  2000 retained ones (counted by a test-only work counter, not timing); a
  PreKeyMessage with a bad MAC leaves no identity, session or pre key trace;
  replay against an archived session; undecodable current and archived
  session records; untrusted identity in a PreKeyMessage, a bundle and on
  encrypt.
- Session, prekey, signed prekey and identity records written by libsignal
  v0.20 re-serialize byte for byte, and a frozen libsignal session decrypts.
  No database migration is needed.
- XEdDSA signatures verify in both directions over 50 random keys and
  messages; X25519 agreement and public key derivation match.
- A deliberate mutation of one HKDF info string is caught by the interop
  suite (24 failures), so the oracle tests are sensitive.
- Existing e2e suite `tests/omemo.rs` (22 tests, libsignal-simulated contact
  talking to the in-tree engine through the real XMPP flow) passes.

Differences from libsignal worth knowing:

- The store is one synchronous `CryptoStore` trait taking one `&mut` store
  instead of four async traits plus a `Direction` that nothing read, which
  removed the `now_or_never` and per-call clone workarounds in `mods/omemo`.
  Its provided `save_identity_if_trusted` and
  `get_identity_key_pair_and_registration_id` are overridden by the SQLite
  store so that each reads its row once per message or session start.
- Records and bundles are plain structs with public fields, and the bundle
  carries no registration id: Aparte always passed 0, which libsignal stored
  as the remote registration id of a session started from a bundle, and
  `interop/wire.rs` pins that.
- DH outputs that are all zero are rejected (libsignal accepts them).
- Sender keys, sealed sender and the unused `omemo_sender_key` storage code
  are dropped; the table stays so existing databases are untouched.
- A pre key id of 0 cannot be told apart from "no pre key" in a persisted
  pending session (same as libsignal).
- A forward jump is authenticated before its skipped message keys are
  derived, and only the 2000 that are kept get derived; libsignal derives and
  stores every skipped key first. Stored order (newest first) and eviction
  (oldest dropped) are unchanged. Like libsignal, every archived session (up
  to 40) is still tried for each message, so a forged message can cost up to
  41 x 25000 HMACs and two X25519 agreements per session: skipping archived
  sessions on large jumps would reject valid late messages.
- For a PreKeyMessage, the identity saved is the remote identity of the
  session that decrypted it (the one the MAC covers), and only once it
  decrypted; libsignal saves the identity field of the message before
  decrypting. For a new session both are the same key.
- An undecodable session record is replaced by a session from an incoming
  PreKeyMessage or a new bundle instead of failing them forever, and
  undecodable archived sessions are skipped; both are logged at warn.

Not done, and why this is not a "ship it blindly" result:

- No independent review or audit of the crypto code, no fuzzing, no
  constant-time verification beyond using `subtle` for MAC and key comparisons.
  Variable-time Edwards verification is on public data only.
- `previous_counter` is written but not used to pre-skip keys; late messages
  from an old chain rely on the five retained receiver chains, like libsignal.
- Crate versions are the old generation already pinned by libsignal
  (`rand 0.7`, `dalek 3`, `sha2 0.9`, `aes 0.7`). Upgrading is a follow-up.
- Interop was tested against libsignal only, not against Conversations, Dino or
  Monal on a live server. libsignal is wire compatible with them, so this is
  expected to hold, but a manual check against at least one of them is still
  required before release.
- `cargo publish` is still blocked by `sixel-image` (git dependency) and by the
  `terminus` path dependency lacking a version; those are unrelated to this
  work.

Recommendation: go, conditional on a manual cross-client check and a focused
review of `curve.rs`, `cipher.rs` and `ratchet.rs`. It removes the AGPL
dependency and the git-only dependency at modest size, and the oracle suite
keeps the risk bounded. If an external audit is not acceptable for a
hand-rolled implementation, fall back to a vendored published fork (same AGPL
caveat) rather than shipping via git only.
