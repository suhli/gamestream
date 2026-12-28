//! GameStream Gen 7 5-phase PIN pairing state machine and persistent paired client store.
//!
//! Matches Sunshine `nvhttp.cpp` and Moonlight `PairingManager`:
//! - Phase 1 (`getservercert`): store client cert & salt, derive AES-128 key via `SHA256(salt || pin)[0..16]`,
//!   return `plaincert = HEX(server_cert_pem)`.
//! - Phase 2 (`clientchallenge`): decrypt 16B client challenge (AES-128-ECB), generate 16B `server_secret`
//!   and 16B `server_challenge`, compute `SHA256(client_challenge || server_cert_sig || server_secret)`,
//!   return `challengeresponse = HEX(AES_ECB(hash || server_challenge))`.
//! - Phase 3 (`serverchallengeresp`): decrypt 32B `client_hash` (AES-128-ECB), sign `server_secret`
//!   with server RSA-SHA256 key, return `pairingsecret = HEX(server_secret || server_sig)`.
//! - Phase 4 (`clientpairingsecret`): verify client RSA-SHA256 signature over `client_secret` and
//!   verify `SHA256(server_challenge || client_cert_sig || client_secret) == client_hash`; persist client.
//! - Phase 5 (HTTPS mTLS `pairchallenge`): verify client TLS cert matches paired store.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::crypto::{
    aes_128_ecb_decrypt, aes_128_ecb_encrypt, cert_fingerprint_hex, derive_pairing_aes_key,
    extract_cert_signature, parse_cert_pem_to_der, verify_cert_rsa_sha256, ServerIdentity,
};
use crate::ProtocolError;

/// A paired Moonlight client persisted to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    pub unique_id: String,
    pub name: String,
    pub cert_fingerprint: String,
    pub cert_pem: String,
    /// Unix timestamp (seconds) when the client completed pairing (if recorded).
    #[serde(default)]
    pub paired_at_unix: Option<u64>,
    /// Unix timestamp (seconds) when the client last launched or resumed a session.
    #[serde(default)]
    pub last_connected_at_unix: Option<u64>,
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Persistent store of authorized Moonlight clients (backed by JSON file).
#[derive(Debug, Default)]
pub struct PairedClientStore {
    path: Option<PathBuf>,
    clients_by_fingerprint: HashMap<String, PairedClient>,
}

impl PairedClientStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load_or_create(path: PathBuf) -> Result<Self, ProtocolError> {
        let mut store = Self {
            path: Some(path.clone()),
            clients_by_fingerprint: HashMap::new(),
        };
        if path.exists() {
            let text = fs::read_to_string(&path)?;
            let list: Vec<PairedClient> = serde_json::from_str(&text)
                .map_err(|e| ProtocolError::Pairing(format!("corrupt paired store JSON: {e}")))?;
            for client in list {
                store
                    .clients_by_fingerprint
                    .insert(client.cert_fingerprint.clone(), client);
            }
        }
        Ok(store)
    }

    pub fn is_cert_paired(&self, cert_der: &[u8]) -> bool {
        let fp = cert_fingerprint_hex(cert_der);
        self.clients_by_fingerprint.contains_key(&fp)
    }

    pub fn get_by_cert(&self, cert_der: &[u8]) -> Option<&PairedClient> {
        let fp = cert_fingerprint_hex(cert_der);
        self.clients_by_fingerprint.get(&fp)
    }

    pub fn list(&self) -> Vec<PairedClient> {
        self.clients_by_fingerprint.values().cloned().collect()
    }

    pub fn add_client(&mut self, mut client: PairedClient) -> Result<(), ProtocolError> {
        if client.paired_at_unix.is_none() {
            client.paired_at_unix = Some(now_unix_secs());
        }
        self.clients_by_fingerprint
            .insert(client.cert_fingerprint.clone(), client);
        self.save()
    }

    pub fn touch_last_connected(&mut self, fingerprint: &str) -> Result<(), ProtocolError> {
        if let Some(client) = self.clients_by_fingerprint.get_mut(fingerprint) {
            client.last_connected_at_unix = Some(now_unix_secs());
            self.save()?;
        }
        Ok(())
    }

    pub fn remove_by_unique_id(&mut self, unique_id: &str) -> Result<bool, ProtocolError> {
        let before = self.clients_by_fingerprint.len();
        self.clients_by_fingerprint
            .retain(|_, c| c.unique_id != unique_id);
        let removed = self.clients_by_fingerprint.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn remove_by_fingerprint(&mut self, fingerprint: &str) -> Result<bool, ProtocolError> {
        let removed = self.clients_by_fingerprint.remove(fingerprint).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn clear(&mut self) -> Result<(), ProtocolError> {
        self.clients_by_fingerprint.clear();
        self.save()
    }

    fn save(&self) -> Result<(), ProtocolError> {
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let list: Vec<&PairedClient> = self.clients_by_fingerprint.values().collect();
            let data = serde_json::to_string_pretty(&list)
                .map_err(|e| ProtocolError::Pairing(format!("serialize paired store: {e}")))?;
            let tmp = path.with_extension("json.tmp");
            fs::write(&tmp, data)?;
            fs::rename(&tmp, path)?;
        }
        Ok(())
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

/// Active in-progress pairing session for one client.
#[derive(Debug, Clone)]
pub struct PendingPairing {
    pub unique_id: String,
    pub device_name: String,
    pub salt: [u8; 16],
    pub client_cert_pem: String,
    pub client_cert_der: Vec<u8>,
    pub client_cert_signature: Vec<u8>,
    pub aes_key: [u8; 16],
    pub server_secret: Option<[u8; 16]>,
    pub server_challenge: Option<[u8; 16]>,
    pub client_hash: Option<[u8; 32]>,
    pub created_at: Instant,
}

/// Result of a pairing HTTP step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairStepResult {
    /// Phase 1 success: send `plaincert` (hex-encoded server PEM).
    ServerCert { plaincert_hex: String },
    /// Phase 2 success: send `challengeresponse` (hex-encoded 48B ciphertext).
    ChallengeResponse { challengeresponse_hex: String },
    /// Phase 3 success: send `pairingsecret` (hex-encoded 16B secret + RSA sig).
    PairingSecret { pairingsecret_hex: String },
    /// Phase 4 success: client verified and ready for persistence.
    Completed(PairedClient),
}

/// Non-sensitive summary of an in-progress cryptographic pairing handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingPairingSummary {
    pub unique_id: String,
    pub device_name: String,
    pub phase: u8,
    pub elapsed_secs: u64,
    pub remaining_secs: u64,
}

/// Manages active pairing sessions with automatic expiry.
pub struct PairingEngine {
    identity: ServerIdentity,
    pending: HashMap<String, PendingPairing>,
    timeout: Duration,
}

impl PairingEngine {
    pub fn new(identity: ServerIdentity, timeout: Duration) -> Self {
        Self {
            identity,
            pending: HashMap::new(),
            timeout,
        }
    }

    pub fn cleanup_expired(&mut self) {
        let now = Instant::now();
        self.pending
            .retain(|_, p| now.duration_since(p.created_at) < self.timeout);
    }

    pub fn list_pending(&mut self) -> Vec<PendingPairingSummary> {
        self.cleanup_expired();
        let now = Instant::now();
        self.pending
            .values()
            .map(|p| {
                let elapsed = now.duration_since(p.created_at);
                let remaining = self.timeout.saturating_sub(elapsed);
                let phase = if p.client_hash.is_some() {
                    3
                } else if p.server_challenge.is_some() {
                    2
                } else {
                    1
                };
                PendingPairingSummary {
                    unique_id: p.unique_id.clone(),
                    device_name: p.device_name.clone(),
                    phase,
                    elapsed_secs: elapsed.as_secs(),
                    remaining_secs: remaining.as_secs(),
                }
            })
            .collect()
    }

    /// Phase 1: `phrase=getservercert&salt=<hex>&clientcert=<hex>` once the user supplies `pin`.
    pub fn phase1_get_server_cert(
        &mut self,
        unique_id: &str,
        device_name: &str,
        salt_hex: &str,
        client_cert_hex: &str,
        pin: &str,
    ) -> Result<PairStepResult, ProtocolError> {
        self.cleanup_expired();

        let salt_vec = hex::decode(salt_hex)
            .map_err(|e| ProtocolError::Pairing(format!("invalid salt hex: {e}")))?;
        if salt_vec.len() != 16 {
            return Err(ProtocolError::Pairing(format!(
                "expected 16-byte salt, got {}",
                salt_vec.len()
            )));
        }
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&salt_vec);

        let cert_pem_bytes = hex::decode(client_cert_hex)
            .map_err(|e| ProtocolError::Pairing(format!("invalid clientcert hex: {e}")))?;
        let client_cert_pem = String::from_utf8(cert_pem_bytes.clone())
            .map_err(|e| ProtocolError::Certificate(format!("clientcert not UTF-8 PEM: {e}")))?;
        let client_cert_der = parse_cert_pem_to_der(&cert_pem_bytes)?;
        let client_cert_signature = extract_cert_signature(&client_cert_der)?;

        let aes_key = derive_pairing_aes_key(&salt, pin);

        self.pending.insert(
            unique_id.to_string(),
            PendingPairing {
                unique_id: unique_id.to_string(),
                device_name: device_name.to_string(),
                salt,
                client_cert_pem,
                client_cert_der,
                client_cert_signature,
                aes_key,
                server_secret: None,
                server_challenge: None,
                client_hash: None,
                created_at: Instant::now(),
            },
        );

        let plaincert_hex = hex::encode(self.identity.cert_pem.as_bytes());
        Ok(PairStepResult::ServerCert { plaincert_hex })
    }

    /// Phase 2: `clientchallenge=<hex>`.
    pub fn phase2_client_challenge(
        &mut self,
        unique_id: &str,
        client_challenge_hex: &str,
    ) -> Result<PairStepResult, ProtocolError> {
        self.cleanup_expired();
        let state = self
            .pending
            .get_mut(unique_id)
            .ok_or_else(|| ProtocolError::Pairing("no active pairing session for client".into()))?;

        let enc = hex::decode(client_challenge_hex)
            .map_err(|e| ProtocolError::Pairing(format!("invalid clientchallenge hex: {e}")))?;
        let client_challenge = aes_128_ecb_decrypt(&state.aes_key, &enc)?;
        if client_challenge.len() != 16 {
            return Err(ProtocolError::Pairing(format!(
                "expected 16B clientchallenge, got {}",
                client_challenge.len()
            )));
        }

        let mut server_secret = [0u8; 16];
        let mut server_challenge = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut server_secret);
        rand::rngs::OsRng.fill_bytes(&mut server_challenge);

        let mut hasher = Sha256::new();
        hasher.update(&client_challenge);
        hasher.update(&self.identity.cert_signature);
        hasher.update(server_secret);
        let server_response = hasher.finalize(); // 32 bytes

        let mut response_plain = Vec::with_capacity(48);
        response_plain.extend_from_slice(&server_response);
        response_plain.extend_from_slice(&server_challenge);

        let response_enc = aes_128_ecb_encrypt(&state.aes_key, &response_plain)?;
        state.server_secret = Some(server_secret);
        state.server_challenge = Some(server_challenge);

        Ok(PairStepResult::ChallengeResponse {
            challengeresponse_hex: hex::encode(response_enc),
        })
    }

    /// Phase 3: `serverchallengeresp=<hex>`.
    pub fn phase3_server_challenge_resp(
        &mut self,
        unique_id: &str,
        server_challenge_resp_hex: &str,
    ) -> Result<PairStepResult, ProtocolError> {
        self.cleanup_expired();
        let state = self
            .pending
            .get_mut(unique_id)
            .ok_or_else(|| ProtocolError::Pairing("no active pairing session for client".into()))?;
        let server_secret = state
            .server_secret
            .ok_or_else(|| ProtocolError::Pairing("phase 2 not completed".into()))?;

        let enc = hex::decode(server_challenge_resp_hex)
            .map_err(|e| ProtocolError::Pairing(format!("invalid serverchallengeresp hex: {e}")))?;
        let dec = aes_128_ecb_decrypt(&state.aes_key, &enc)?;
        if dec.len() != 32 {
            return Err(ProtocolError::Pairing(format!(
                "expected 32B client hash, got {}",
                dec.len()
            )));
        }
        let mut client_hash = [0u8; 32];
        client_hash.copy_from_slice(&dec);
        state.client_hash = Some(client_hash);

        let sig = self.identity.sign_sha256(&server_secret)?;
        let mut pairing_secret = Vec::with_capacity(16 + sig.len());
        pairing_secret.extend_from_slice(&server_secret);
        pairing_secret.extend_from_slice(&sig);

        Ok(PairStepResult::PairingSecret {
            pairingsecret_hex: hex::encode(pairing_secret),
        })
    }

    /// Phase 4: `clientpairingsecret=<hex>`.
    pub fn phase4_client_pairing_secret(
        &mut self,
        unique_id: &str,
        client_pairing_secret_hex: &str,
    ) -> Result<PairStepResult, ProtocolError> {
        self.cleanup_expired();
        let state = self
            .pending
            .remove(unique_id)
            .ok_or_else(|| ProtocolError::Pairing("no active pairing session for client".into()))?;
        let server_challenge = state
            .server_challenge
            .ok_or_else(|| ProtocolError::Pairing("phase 2 not completed".into()))?;
        let expected_hash = state
            .client_hash
            .ok_or_else(|| ProtocolError::Pairing("phase 3 not completed".into()))?;

        let secret_and_sig = hex::decode(client_pairing_secret_hex)
            .map_err(|e| ProtocolError::Pairing(format!("invalid clientpairingsecret hex: {e}")))?;
        if secret_and_sig.len() <= 16 {
            return Err(ProtocolError::Pairing(
                "clientpairingsecret too short".into(),
            ));
        }

        let client_secret = &secret_and_sig[..16];
        let client_sig = &secret_and_sig[16..];

        // 1. Verify client's RSA-SHA256 signature over client_secret
        verify_cert_rsa_sha256(&state.client_cert_der, client_secret, client_sig)?;

        // 2. Verify SHA256(server_challenge || client_cert_signature || client_secret) == client_hash
        let mut hasher = Sha256::new();
        hasher.update(server_challenge);
        hasher.update(&state.client_cert_signature);
        hasher.update(client_secret);
        let computed_hash = hasher.finalize();

        if computed_hash.as_slice() != expected_hash {
            return Err(ProtocolError::Pairing(
                "client challenge hash mismatch (wrong PIN or MITM)".into(),
            ));
        }

        let client = PairedClient {
            unique_id: state.unique_id,
            name: state.device_name,
            cert_fingerprint: cert_fingerprint_hex(&state.client_cert_der),
            cert_pem: state.client_cert_pem,
            paired_at_unix: Some(now_unix_secs()),
            last_connected_at_unix: None,
        };
        Ok(PairStepResult::Completed(client))
    }

    pub fn cancel_pending(&mut self, unique_id: &str) {
        self.pending.remove(unique_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end cryptographic test simulating a real Moonlight client executing all 4 HTTP
    /// pairing phases against [`PairingEngine`].
    #[test]
    fn full_gen7_pairing_handshake_succeeds_and_rejects_wrong_pin() {
        let server_id = ServerIdentity::generate_rsa2048("GameStream-Server").unwrap();
        let client_id = ServerIdentity::generate_rsa2048("Moonlight-Client").unwrap();

        let mut engine = PairingEngine::new(server_id.clone(), Duration::from_secs(60));
        let salt = [0xABu8; 16];
        let pin = "4829";
        let client_aes = derive_pairing_aes_key(&salt, pin);

        // Phase 1
        let p1 = engine
            .phase1_get_server_cert(
                "client-uid-1",
                "roth",
                &hex::encode(salt),
                &hex::encode(client_id.cert_pem.as_bytes()),
                pin,
            )
            .unwrap();
        let plaincert_hex = match p1 {
            PairStepResult::ServerCert { plaincert_hex } => plaincert_hex,
            _ => panic!("expected ServerCert"),
        };
        let recv_server_der = parse_cert_pem_to_der(&hex::decode(plaincert_hex).unwrap()).unwrap();
        let recv_server_sig = extract_cert_signature(&recv_server_der).unwrap();

        // Phase 2 (Client generates challenge, encrypts with AES-128-ECB)
        let client_challenge = [0x11u8; 16];
        let client_challenge_enc = aes_128_ecb_encrypt(&client_aes, &client_challenge).unwrap();
        let p2 = engine
            .phase2_client_challenge("client-uid-1", &hex::encode(client_challenge_enc))
            .unwrap();
        let challenge_resp_hex = match p2 {
            PairStepResult::ChallengeResponse {
                challengeresponse_hex,
            } => challengeresponse_hex,
            _ => panic!("expected ChallengeResponse"),
        };
        let dec_p2 =
            aes_128_ecb_decrypt(&client_aes, &hex::decode(challenge_resp_hex).unwrap()).unwrap();
        assert_eq!(dec_p2.len(), 48);
        let server_resp_hash = &dec_p2[..32];
        let server_challenge = &dec_p2[32..48];

        // Phase 3 (Client computes client_hash and sends encrypted)
        let client_secret = [0x22u8; 16];
        let mut hasher = Sha256::new();
        hasher.update(server_challenge);
        hasher.update(&client_id.cert_signature);
        hasher.update(client_secret);
        let client_hash = hasher.finalize();
        let enc_client_hash = aes_128_ecb_encrypt(&client_aes, &client_hash).unwrap();

        let p3 = engine
            .phase3_server_challenge_resp("client-uid-1", &hex::encode(&enc_client_hash))
            .unwrap();
        let pairing_secret_hex = match p3 {
            PairStepResult::PairingSecret { pairingsecret_hex } => pairingsecret_hex,
            _ => panic!("expected PairingSecret"),
        };
        let pairing_secret_raw = hex::decode(pairing_secret_hex).unwrap();
        let server_secret = &pairing_secret_raw[..16];
        let server_sig = &pairing_secret_raw[16..];

        // Client verifies server signature and server_resp_hash
        verify_cert_rsa_sha256(&recv_server_der, server_secret, server_sig).unwrap();
        let mut verify_h = Sha256::new();
        verify_h.update(client_challenge);
        verify_h.update(&recv_server_sig);
        verify_h.update(server_secret);
        assert_eq!(verify_h.finalize().as_slice(), server_resp_hash);

        // Phase 4 (Client signs client_secret and sends clientpairingsecret)
        let client_sig = client_id.sign_sha256(&client_secret).unwrap();
        let mut cps = Vec::with_capacity(16 + client_sig.len());
        cps.extend_from_slice(&client_secret);
        cps.extend_from_slice(&client_sig);

        let p4 = engine
            .phase4_client_pairing_secret("client-uid-1", &hex::encode(cps))
            .unwrap();
        match p4 {
            PairStepResult::Completed(client) => {
                assert_eq!(client.unique_id, "client-uid-1");
                assert_eq!(client.cert_fingerprint, client_id.fingerprint_hex());
            }
            _ => panic!("expected Completed"),
        }

        // Negative test: wrong PIN must fail at Phase 4 hash check
        let _ = engine
            .phase1_get_server_cert(
                "client-bad",
                "roth",
                &hex::encode(salt),
                &hex::encode(client_id.cert_pem.as_bytes()),
                "9999",
            )
            .unwrap();
        let bad_enc = aes_128_ecb_encrypt(&client_aes, &client_challenge).unwrap();
        let _ = engine
            .phase2_client_challenge("client-bad", &hex::encode(bad_enc))
            .unwrap();
        let _ = engine
            .phase3_server_challenge_resp("client-bad", &hex::encode(enc_client_hash))
            .unwrap();
        let mut cps2 = Vec::with_capacity(16 + client_sig.len());
        cps2.extend_from_slice(&client_secret);
        cps2.extend_from_slice(&client_sig);
        assert!(engine
            .phase4_client_pairing_secret("client-bad", &hex::encode(cps2))
            .is_err());
    }
}
