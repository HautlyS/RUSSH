//! Secure Channel implementation following OCKAM principles
//!
//! This module provides end-to-end encrypted secure channels with:
//! - Key agreement using X25519 Diffie-Hellman
//! - Message encryption using AES-256-GCM (counter and sender bound as AAD)
//! - BLAKE3 for key derivation and integrity
//! - Replay protection with sliding window
//!
//! # Authentication warning
//!
//! Identities here are *ephemeral*: an identity is just the hash of the
//! ephemeral X25519 public key used for this channel, and the handshake
//! verifies that the claimed identity matches that key (so a peer cannot
//! claim someone else's identifier while using its own key). There is no
//! long-term identity key, signature, or trust-on-first-use pinning, so this
//! does **not** provide mutual authentication against an active
//! man-in-the-middle, who can simply present its own ephemeral identity.
//! Callers that need peer authentication must compare
//! [`Identity::identifier_hex`] out of band (or pin it) before trusting a
//! channel, or run this inside an already-authenticated transport.

use crate::encryption::cipher::{
    decrypt_with_aad, encrypt_with_aad, EncryptedMessage, EncryptionKey, KEY_SIZE,
};
use crate::encryption::hash::{hash_data, ContentHash};
use crate::error::EncryptionError;
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::SystemRandom;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

/// Size of X25519 public key in bytes
pub const PUBLIC_KEY_SIZE: usize = 32;

/// Size of the replay protection window
const REPLAY_WINDOW_SIZE: u64 = 64;

/// A cryptographic identity for secure channel establishment
#[derive(Clone)]
pub struct Identity {
    /// The public key for this identity
    pub public_key: [u8; PUBLIC_KEY_SIZE],
    /// Unique identifier derived from public key
    pub identifier: ContentHash,
}

impl Identity {
    /// Create an identity from a public key
    pub fn from_public_key(public_key: [u8; PUBLIC_KEY_SIZE]) -> Self {
        let identifier = hash_data(&public_key);
        Self {
            public_key,
            identifier,
        }
    }

    /// Get the identifier as a hex string
    pub fn identifier_hex(&self) -> String {
        self.identifier.to_hex()
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("identifier", &self.identifier_hex())
            .finish()
    }
}

impl Serialize for Identity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Identity", 2)?;
        state.serialize_field("public_key", &hex::encode(self.public_key))?;
        state.serialize_field("identifier", &self.identifier)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for Identity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Helper {
            public_key: String,
            identifier: ContentHash,
        }

        let helper = Helper::deserialize(deserializer)?;
        let public_key_bytes = hex::decode(&helper.public_key).map_err(serde::de::Error::custom)?;

        if public_key_bytes.len() != PUBLIC_KEY_SIZE {
            return Err(serde::de::Error::custom("Invalid public key length"));
        }

        let mut public_key = [0u8; PUBLIC_KEY_SIZE];
        public_key.copy_from_slice(&public_key_bytes);

        // The identifier is defined as the hash of the public key; never
        // trust a serialized identifier that does not match, or a peer could
        // claim another identity's identifier for its own key.
        let identifier = hash_data(&public_key);
        if identifier != helper.identifier {
            return Err(serde::de::Error::custom(
                "Identity identifier does not match public key",
            ));
        }

        Ok(Self {
            public_key,
            identifier,
        })
    }
}

/// Key pair for secure channel establishment
pub struct KeyPair {
    /// The private key (ephemeral, used for key agreement)
    private_key: EphemeralPrivateKey,
    /// The public key bytes
    public_key_bytes: [u8; PUBLIC_KEY_SIZE],
}

impl KeyPair {
    /// Generate a new X25519 key pair
    pub fn generate() -> Result<Self, EncryptionError> {
        let rng = SystemRandom::new();
        let private_key = EphemeralPrivateKey::generate(&X25519, &rng).map_err(|_| {
            EncryptionError::KeyGeneration("Failed to generate X25519 key pair".into())
        })?;

        let public_key = private_key
            .compute_public_key()
            .map_err(|_| EncryptionError::KeyGeneration("Failed to compute public key".into()))?;

        let mut public_key_bytes = [0u8; PUBLIC_KEY_SIZE];
        public_key_bytes.copy_from_slice(public_key.as_ref());

        Ok(Self {
            private_key,
            public_key_bytes,
        })
    }

    /// Get the public key bytes
    pub fn public_key(&self) -> &[u8; PUBLIC_KEY_SIZE] {
        &self.public_key_bytes
    }

    /// Create an Identity from this key pair
    pub fn identity(&self) -> Identity {
        Identity::from_public_key(self.public_key_bytes)
    }

    /// Perform key agreement with a peer's public key
    pub fn agree(
        self,
        peer_public_key: &[u8; PUBLIC_KEY_SIZE],
    ) -> Result<SharedSecret, EncryptionError> {
        let peer_public = UnparsedPublicKey::new(&X25519, peer_public_key);

        agreement::agree_ephemeral(self.private_key, &peer_public, |shared_secret| {
            let mut secret_bytes = [0u8; 32];
            secret_bytes.copy_from_slice(shared_secret);
            SharedSecret(secret_bytes)
        })
        .map_err(|_| EncryptionError::ChannelEstablishment("Key agreement failed".into()))
    }
}

/// Shared secret from key agreement
pub struct SharedSecret([u8; 32]);

impl SharedSecret {
    /// Derive encryption keys from the shared secret
    pub fn derive_keys(&self, context: &[u8]) -> DerivedKeys {
        // Use BLAKE3 key derivation
        let mut hasher = blake3::Hasher::new_derive_key("russh-ssh secure channel keys");
        hasher.update(&self.0);
        hasher.update(context);

        let mut output = [0u8; 64]; // 32 bytes for each direction
        hasher.finalize_xof().fill(&mut output);

        let mut initiator_key = [0u8; KEY_SIZE];
        let mut responder_key = [0u8; KEY_SIZE];
        initiator_key.copy_from_slice(&output[..32]);
        responder_key.copy_from_slice(&output[32..]);

        DerivedKeys {
            initiator_key: EncryptionKey::from_bytes(initiator_key),
            responder_key: EncryptionKey::from_bytes(responder_key),
        }
    }
}

/// Keys derived from shared secret for bidirectional communication
pub struct DerivedKeys {
    /// Key for messages from initiator to responder
    pub initiator_key: EncryptionKey,
    /// Key for messages from responder to initiator
    pub responder_key: EncryptionKey,
}

/// Role in the secure channel
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelRole {
    /// The party that initiated the channel
    Initiator,
    /// The party that responded to the channel request
    Responder,
}

/// Replay protection window using a bitmap
///
/// Implements a sliding window algorithm to detect replay attacks while
/// allowing for out-of-order message delivery within the window.
struct ReplayWindow {
    /// The highest counter value seen
    highest_seen: u64,
    /// Bitmap of seen messages within the window
    /// Bit i is set if message (highest_seen - i) has been seen
    bitmap: u64,
}

impl ReplayWindow {
    fn new() -> Self {
        Self {
            highest_seen: 0,
            bitmap: 0,
        }
    }

    /// Check whether a counter would be accepted, without marking it.
    ///
    /// Used before AEAD decryption so that forged messages cannot burn
    /// counters or advance the window (which would DoS the legitimate peer).
    fn is_valid(&self, counter: u64) -> bool {
        if counter > self.highest_seen {
            true
        } else if self.highest_seen - counter >= REPLAY_WINDOW_SIZE {
            false
        } else {
            let bit_mask = 1u64 << (self.highest_seen - counter);
            self.bitmap & bit_mask == 0
        }
    }

    /// Check if a message counter is valid (not a replay) and mark it as seen
    /// Returns true if the message is valid, false if it's a replay
    fn check_and_mark(&mut self, counter: u64) -> bool {
        if counter > self.highest_seen {
            // New highest counter - shift the window
            let shift = counter - self.highest_seen;
            if shift >= REPLAY_WINDOW_SIZE {
                // Counter is way ahead, reset the bitmap
                self.bitmap = 1; // Mark the new highest as seen
            } else {
                // Shift the bitmap and mark the new highest
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seen = counter;
            true
        } else if self.highest_seen - counter >= REPLAY_WINDOW_SIZE {
            // Counter is too old (outside the window)
            false
        } else {
            // Counter is within the window - check if already seen
            let bit_index = self.highest_seen - counter;
            let bit_mask = 1u64 << bit_index;
            if self.bitmap & bit_mask != 0 {
                // Already seen - replay attack
                false
            } else {
                // Not seen - mark as seen
                self.bitmap |= bit_mask;
                true
            }
        }
    }
}

/// An established secure channel for encrypted communication
pub struct SecureChannel {
    /// Our role in the channel
    role: ChannelRole,
    /// Key for encrypting outgoing messages
    encrypt_key: EncryptionKey,
    /// Key for decrypting incoming messages
    decrypt_key: EncryptionKey,
    /// Our identity
    local_identity: Identity,
    /// Peer's identity
    peer_identity: Identity,
    /// Message counter for replay protection
    send_counter: AtomicU64,
    /// Replay protection window
    replay_window: RwLock<ReplayWindow>,
}

impl SecureChannel {
    /// Create a new secure channel from derived keys
    pub fn new(
        role: ChannelRole,
        keys: DerivedKeys,
        local_identity: Identity,
        peer_identity: Identity,
    ) -> Self {
        let (encrypt_key, decrypt_key) = match role {
            ChannelRole::Initiator => (keys.initiator_key, keys.responder_key),
            ChannelRole::Responder => (keys.responder_key, keys.initiator_key),
        };

        Self {
            role,
            encrypt_key,
            decrypt_key,
            local_identity,
            peer_identity,
            send_counter: AtomicU64::new(0),
            replay_window: RwLock::new(ReplayWindow::new()),
        }
    }

    /// Get our role in the channel
    pub fn role(&self) -> ChannelRole {
        self.role
    }

    /// Get our identity
    pub fn local_identity(&self) -> &Identity {
        &self.local_identity
    }

    /// Get the peer's identity
    pub fn peer_identity(&self) -> &Identity {
        &self.peer_identity
    }

    /// Encrypt a message for sending through the channel
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<SecureMessage, EncryptionError> {
        let counter = self.send_counter.fetch_add(1, Ordering::SeqCst);
        // Bind the (unencrypted) counter and sender identifier into the AEAD
        // tag so they cannot be tampered with in transit.
        let aad = message_aad(counter, &self.local_identity.identifier);
        let encrypted = encrypt_with_aad(&self.encrypt_key, plaintext, &aad)?;

        Ok(SecureMessage {
            encrypted,
            counter,
            sender: self.local_identity.identifier,
        })
    }

    /// Decrypt a message received through the channel
    pub fn decrypt(&self, message: &SecureMessage) -> Result<Vec<u8>, EncryptionError> {
        // Verify sender
        if message.sender != self.peer_identity.identifier {
            return Err(EncryptionError::AuthenticationFailed);
        }

        // Peek at the replay window without marking: only messages that pass
        // AEAD authentication may advance it. Otherwise an attacker could
        // send forged messages with large counters and permanently push the
        // legitimate peer's messages out of the window.
        {
            let window = self
                .replay_window
                .read()
                .map_err(|_| EncryptionError::ChannelEstablishment("Lock poisoned".into()))?;
            if !window.is_valid(message.counter) {
                return Err(EncryptionError::AuthenticationFailed);
            }
        }

        let aad = message_aad(message.counter, &message.sender);
        let plaintext = decrypt_with_aad(&self.decrypt_key, &message.encrypted, &aad)?;

        // AEAD succeeded: now consume the counter. Re-checking under the
        // write lock also closes the race between two concurrent deliveries
        // of the same message.
        {
            let mut window = self
                .replay_window
                .write()
                .map_err(|_| EncryptionError::ChannelEstablishment("Lock poisoned".into()))?;
            if !window.check_and_mark(message.counter) {
                return Err(EncryptionError::AuthenticationFailed);
            }
        }

        Ok(plaintext)
    }
}

/// A message sent through a secure channel
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecureMessage {
    /// The encrypted payload
    pub encrypted: EncryptedMessage,
    /// Message counter for ordering and replay protection
    pub counter: u64,
    /// Sender's identifier
    pub sender: ContentHash,
}

/// Additional authenticated data binding a message's header to its ciphertext.
fn message_aad(counter: u64, sender: &ContentHash) -> Vec<u8> {
    let mut aad = Vec::with_capacity(24 + 8 + 32);
    aad.extend_from_slice(b"russh-secure-channel-v1");
    aad.extend_from_slice(&counter.to_be_bytes());
    aad.extend_from_slice(sender.as_bytes());
    aad
}

/// Verify that a peer's claimed identity is actually bound to the ephemeral
/// key it presented for key agreement.
///
/// Without this, a peer could copy a victim's `Identity` (public key +
/// identifier) into its handshake while agreeing keys with its own ephemeral
/// key, and the channel would report the victim as the peer.
fn validate_peer_identity(
    peer_public_key: &[u8; PUBLIC_KEY_SIZE],
    peer_identity: &Identity,
) -> Result<(), EncryptionError> {
    if peer_identity.public_key != *peer_public_key
        || peer_identity.identifier != hash_data(&peer_identity.public_key)
    {
        return Err(EncryptionError::ChannelEstablishment(
            "Peer identity does not match its handshake public key".into(),
        ));
    }
    Ok(())
}

/// Handshake message for establishing a secure channel
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HandshakeMessage {
    /// Initial message from initiator containing their public key
    Init {
        /// Initiator's ephemeral public key
        public_key: [u8; PUBLIC_KEY_SIZE],
        /// Initiator's identity
        identity: Identity,
    },
    /// Response from responder containing their public key
    Response {
        /// Responder's ephemeral public key
        public_key: [u8; PUBLIC_KEY_SIZE],
        /// Responder's identity
        identity: Identity,
    },
}

/// Builder for establishing secure channels
pub struct SecureChannelBuilder {
    local_keypair: KeyPair,
    local_identity: Identity,
}

impl SecureChannelBuilder {
    /// Create a new secure channel builder
    pub fn new() -> Result<Self, EncryptionError> {
        let local_keypair = KeyPair::generate()?;
        let local_identity = local_keypair.identity();

        Ok(Self {
            local_keypair,
            local_identity,
        })
    }

    /// Get the local identity
    pub fn local_identity(&self) -> &Identity {
        &self.local_identity
    }

    /// Create the initial handshake message (for initiator)
    pub fn create_init_message(&self) -> HandshakeMessage {
        HandshakeMessage::Init {
            public_key: *self.local_keypair.public_key(),
            identity: self.local_identity.clone(),
        }
    }

    /// Process an init message and create a response (for responder)
    pub fn process_init(
        self,
        init: HandshakeMessage,
    ) -> Result<(SecureChannel, HandshakeMessage), EncryptionError> {
        let (peer_public_key, peer_identity) = match init {
            HandshakeMessage::Init {
                public_key,
                identity,
            } => (public_key, identity),
            _ => {
                return Err(EncryptionError::ChannelEstablishment(
                    "Expected Init message".into(),
                ))
            }
        };

        validate_peer_identity(&peer_public_key, &peer_identity)?;

        // Create response message
        let response = HandshakeMessage::Response {
            public_key: *self.local_keypair.public_key(),
            identity: self.local_identity.clone(),
        };

        // Perform key agreement
        let shared_secret = self.local_keypair.agree(&peer_public_key)?;

        // Derive keys with context including both identities
        let mut context = Vec::new();
        context.extend_from_slice(&peer_identity.public_key);
        context.extend_from_slice(&self.local_identity.public_key);
        let keys = shared_secret.derive_keys(&context);

        // Create secure channel as responder
        let channel = SecureChannel::new(
            ChannelRole::Responder,
            keys,
            self.local_identity,
            peer_identity,
        );

        Ok((channel, response))
    }

    /// Process a response message and complete channel establishment (for initiator)
    pub fn process_response(
        self,
        response: HandshakeMessage,
    ) -> Result<SecureChannel, EncryptionError> {
        let (peer_public_key, peer_identity) = match response {
            HandshakeMessage::Response {
                public_key,
                identity,
            } => (public_key, identity),
            _ => {
                return Err(EncryptionError::ChannelEstablishment(
                    "Expected Response message".into(),
                ))
            }
        };

        validate_peer_identity(&peer_public_key, &peer_identity)?;

        // Perform key agreement
        let shared_secret = self.local_keypair.agree(&peer_public_key)?;

        // Derive keys with context including both identities
        let mut context = Vec::new();
        context.extend_from_slice(&self.local_identity.public_key);
        context.extend_from_slice(&peer_identity.public_key);
        let keys = shared_secret.derive_keys(&context);

        // Create secure channel as initiator
        let channel = SecureChannel::new(
            ChannelRole::Initiator,
            keys,
            self.local_identity,
            peer_identity,
        );

        Ok(channel)
    }
}

impl Default for SecureChannelBuilder {
    fn default() -> Self {
        Self::new().unwrap_or_else(|e| {
            tracing::error!("Failed to create SecureChannelBuilder: {}", e);
            panic!("Critical: Cannot create SecureChannelBuilder");
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypair_generation() {
        let keypair = KeyPair::generate().unwrap();
        assert_eq!(keypair.public_key().len(), PUBLIC_KEY_SIZE);
    }

    #[test]
    fn identity_from_public_key() {
        let keypair = KeyPair::generate().unwrap();
        let identity = keypair.identity();
        assert_eq!(identity.public_key, *keypair.public_key());
    }

    #[test]
    fn secure_channel_establishment() {
        // Initiator creates builder and init message
        let initiator_builder = SecureChannelBuilder::new().unwrap();
        let init_msg = initiator_builder.create_init_message();

        // Responder processes init and creates response
        let responder_builder = SecureChannelBuilder::new().unwrap();
        let (responder_channel, response_msg) = responder_builder.process_init(init_msg).unwrap();

        // Initiator processes response
        let initiator_channel = initiator_builder.process_response(response_msg).unwrap();

        // Verify roles
        assert_eq!(initiator_channel.role(), ChannelRole::Initiator);
        assert_eq!(responder_channel.role(), ChannelRole::Responder);

        // Verify identities match
        assert_eq!(
            initiator_channel.peer_identity().identifier,
            responder_channel.local_identity().identifier
        );
        assert_eq!(
            responder_channel.peer_identity().identifier,
            initiator_channel.local_identity().identifier
        );
    }

    #[test]
    fn secure_channel_encryption_roundtrip() {
        // Establish channel
        let initiator_builder = SecureChannelBuilder::new().unwrap();
        let init_msg = initiator_builder.create_init_message();

        let responder_builder = SecureChannelBuilder::new().unwrap();
        let (responder_channel, response_msg) = responder_builder.process_init(init_msg).unwrap();

        let initiator_channel = initiator_builder.process_response(response_msg).unwrap();

        // Test initiator -> responder
        let plaintext = b"Hello from initiator!";
        let encrypted = initiator_channel.encrypt(plaintext).unwrap();
        let decrypted = responder_channel.decrypt(&encrypted).unwrap();
        assert_eq!(plaintext.as_slice(), decrypted.as_slice());

        // Test responder -> initiator
        let plaintext2 = b"Hello from responder!";
        let encrypted2 = responder_channel.encrypt(plaintext2).unwrap();
        let decrypted2 = initiator_channel.decrypt(&encrypted2).unwrap();
        assert_eq!(plaintext2.as_slice(), decrypted2.as_slice());
    }

    #[test]
    fn wrong_channel_cannot_decrypt() {
        // Establish two separate channels
        let builder1 = SecureChannelBuilder::new().unwrap();
        let init1 = builder1.create_init_message();
        let builder2 = SecureChannelBuilder::new().unwrap();
        let (channel1_responder, response1) = builder2.process_init(init1).unwrap();
        let channel1_initiator = builder1.process_response(response1).unwrap();

        let builder3 = SecureChannelBuilder::new().unwrap();
        let init3 = builder3.create_init_message();
        let builder4 = SecureChannelBuilder::new().unwrap();
        let (channel2_responder, response3) = builder4.process_init(init3).unwrap();
        let _channel2_initiator = builder3.process_response(response3).unwrap();

        // Encrypt with channel 1
        let plaintext = b"Secret message";
        let encrypted = channel1_initiator.encrypt(plaintext).unwrap();

        // Verify correct channel can decrypt
        let decrypted = channel1_responder.decrypt(&encrypted).unwrap();
        assert_eq!(plaintext.as_slice(), decrypted.as_slice());

        // Encrypt another message for cross-channel test
        let encrypted2 = channel1_initiator.encrypt(plaintext).unwrap();

        // Try to decrypt with channel 2 - should fail
        let result = channel2_responder.decrypt(&encrypted2);
        assert!(result.is_err());
    }

    #[test]
    fn identity_serialization() {
        let keypair = KeyPair::generate().unwrap();
        let identity = keypair.identity();

        let json = serde_json::to_string(&identity).unwrap();
        let deserialized: Identity = serde_json::from_str(&json).unwrap();

        assert_eq!(identity.public_key, deserialized.public_key);
        assert_eq!(identity.identifier, deserialized.identifier);
    }

    #[test]
    fn handshake_message_serialization() {
        let builder = SecureChannelBuilder::new().unwrap();
        let init_msg = builder.create_init_message();

        let json = serde_json::to_string(&init_msg).unwrap();
        let deserialized: HandshakeMessage = serde_json::from_str(&json).unwrap();

        match (init_msg, deserialized) {
            (
                HandshakeMessage::Init {
                    public_key: pk1,
                    identity: id1,
                },
                HandshakeMessage::Init {
                    public_key: pk2,
                    identity: id2,
                },
            ) => {
                assert_eq!(pk1, pk2);
                assert_eq!(id1.identifier, id2.identifier);
            }
            _ => panic!("Deserialization produced wrong variant"),
        }
    }

    #[test]
    fn replay_attack_prevention() {
        // Establish channel
        let initiator_builder = SecureChannelBuilder::new().unwrap();
        let init_msg = initiator_builder.create_init_message();

        let responder_builder = SecureChannelBuilder::new().unwrap();
        let (responder_channel, response_msg) = responder_builder.process_init(init_msg).unwrap();

        let initiator_channel = initiator_builder.process_response(response_msg).unwrap();

        // Send a message
        let plaintext = b"Original message";
        let encrypted = initiator_channel.encrypt(plaintext).unwrap();

        // First decryption should succeed
        let decrypted = responder_channel.decrypt(&encrypted).unwrap();
        assert_eq!(plaintext.as_slice(), decrypted.as_slice());

        // Replay attack - same message again should fail
        let result = responder_channel.decrypt(&encrypted);
        assert!(result.is_err(), "Replay attack should be detected");
    }

    #[test]
    fn out_of_order_messages_within_window() {
        // Establish channel
        let initiator_builder = SecureChannelBuilder::new().unwrap();
        let init_msg = initiator_builder.create_init_message();

        let responder_builder = SecureChannelBuilder::new().unwrap();
        let (responder_channel, response_msg) = responder_builder.process_init(init_msg).unwrap();

        let initiator_channel = initiator_builder.process_response(response_msg).unwrap();

        // Send multiple messages
        let msg1 = initiator_channel.encrypt(b"Message 1").unwrap();
        let msg2 = initiator_channel.encrypt(b"Message 2").unwrap();
        let msg3 = initiator_channel.encrypt(b"Message 3").unwrap();

        // Receive out of order (3, 1, 2) - all should succeed
        assert!(responder_channel.decrypt(&msg3).is_ok());
        assert!(responder_channel.decrypt(&msg1).is_ok());
        assert!(responder_channel.decrypt(&msg2).is_ok());

        // Replay any of them should fail
        assert!(responder_channel.decrypt(&msg1).is_err());
        assert!(responder_channel.decrypt(&msg2).is_err());
        assert!(responder_channel.decrypt(&msg3).is_err());
    }

    fn established_pair() -> (SecureChannel, SecureChannel) {
        let initiator_builder = SecureChannelBuilder::new().unwrap();
        let init_msg = initiator_builder.create_init_message();
        let responder_builder = SecureChannelBuilder::new().unwrap();
        let (responder_channel, response_msg) = responder_builder.process_init(init_msg).unwrap();
        let initiator_channel = initiator_builder.process_response(response_msg).unwrap();
        (initiator_channel, responder_channel)
    }

    #[test]
    fn forged_message_cannot_burn_replay_window() {
        let (initiator_channel, responder_channel) = established_pair();
        let genuine = initiator_channel.encrypt(b"genuine").unwrap();

        // Attacker replays the ciphertext header with a huge counter and a
        // corrupted payload. This must fail AEAD *and* must not advance the
        // replay window past the genuine message's counter.
        let mut forged = genuine.clone();
        forged.counter = u64::MAX - 1;
        if let Some(byte) = forged.encrypted.ciphertext.first_mut() {
            *byte ^= 0xFF;
        }
        assert!(responder_channel.decrypt(&forged).is_err());

        // The genuine message is still accepted afterwards.
        assert_eq!(
            responder_channel.decrypt(&genuine).unwrap(),
            b"genuine".to_vec()
        );
    }

    #[test]
    fn tampered_counter_fails_aad_and_does_not_consume_counter() {
        let (initiator_channel, responder_channel) = established_pair();
        let genuine = initiator_channel.encrypt(b"hello").unwrap();

        // Same ciphertext, counter bumped: the counter is bound as AAD.
        let mut tampered = genuine.clone();
        tampered.counter += 1;
        assert!(responder_channel.decrypt(&tampered).is_err());

        // Genuine message still decrypts (its counter was not consumed).
        assert_eq!(
            responder_channel.decrypt(&genuine).unwrap(),
            b"hello".to_vec()
        );
    }

    #[test]
    fn handshake_identity_must_match_handshake_key() {
        // Attacker presents its own ephemeral key but a victim's identity.
        let victim_builder = SecureChannelBuilder::new().unwrap();
        let victim_identity = victim_builder.local_identity().clone();

        let attacker_builder = SecureChannelBuilder::new().unwrap();
        let forged_init = HandshakeMessage::Init {
            public_key: *attacker_builder.local_keypair.public_key(),
            identity: victim_identity,
        };

        let responder_builder = SecureChannelBuilder::new().unwrap();
        assert!(responder_builder.process_init(forged_init).is_err());
    }

    #[test]
    fn identity_deserialization_rejects_mismatched_identifier() {
        let keypair = KeyPair::generate().unwrap();
        let identity = keypair.identity();
        let json = serde_json::to_string(&identity).unwrap();
        let forged = json.replace(
            &identity.identifier_hex(),
            &"00".repeat(32),
        );
        assert_ne!(json, forged);
        assert!(serde_json::from_str::<Identity>(&forged).is_err());
    }
}
