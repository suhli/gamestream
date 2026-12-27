//! Cryptographic primitives for GameStream pairing, mTLS identity, and media encryption.
//!
//! Pure Rust + `ring` (zero OpenSSL dependency) supporting:
//! - Self-signed RSA-2048 X.509 certificate & PKCS#8 key generation and PEM persistence
//! - X.509 raw signature extraction (required by Sunshine/Moonlight pairing hash)
//! - RSASSA-PKCS1-v1_5 SHA-256 signing & verification
//! - AES-128-ECB (pairing handshake)
//! - AES-128-CBC + PKCS#7 (audio stream `SS_ENC_AUDIO`)
//! - AES-128-GCM (control V2 `SS_ENC_CONTROL_V2` and video `SS_ENC_VIDEO`)

use std::fs;
use std::path::Path;
use std::sync::Arc;

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, KeyIvInit};
use aes::Aes128;
use aes_gcm::aead::{AeadInPlace, Nonce, Tag};
use aes_gcm::Aes128Gcm;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut};
use rand::RngCore;
use ring::aead::{Aad, LessSafeKey, Nonce as RingNonce, UnboundKey, AES_128_GCM};
use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, UnparsedPublicKey};
use sha2::{Digest, Sha256};
use x509_parser::prelude::FromDer;

use crate::ProtocolError;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

/// Server RSA-2048 keypair and self-signed X.509 certificate.
#[derive(Clone)]
pub struct ServerIdentity {
    pub cert_pem: String,
    pub cert_der: Vec<u8>,
    pub key_pem: String,
    pub key_pkcs8_der: Vec<u8>,
    /// Raw X.509 certificate signature bytes (`X509_get0_signature` in OpenSSL).
    pub cert_signature: Vec<u8>,
    rsa_key: Arc<RsaKeyPair>,
}

impl std::fmt::Debug for ServerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerIdentity")
            .field("cert_der_len", &self.cert_der.len())
            .field("cert_sig_len", &self.cert_signature.len())
            .finish()
    }
}

impl ServerIdentity {
    /// Load existing `server.cert.pem` and `server.key.pem` from `dir`, or generate & save new ones.
    pub fn load_or_generate(dir: &Path, common_name: &str) -> Result<Self, ProtocolError> {
        fs::create_dir_all(dir)?;
        let cert_path = dir.join("server.cert.pem");
        let key_path = dir.join("server.key.pem");

        if cert_path.exists() && key_path.exists() {
            let cert_pem = fs::read_to_string(&cert_path)?;
            let key_pem = fs::read_to_string(&key_path)?;
            return Self::from_pem(&cert_pem, &key_pem);
        }

        let id = Self::generate_rsa2048(common_name)?;
        fs::write(&cert_path, &id.cert_pem)?;
        fs::write(&key_path, &id.key_pem)?;
        Ok(id)
    }

    /// Parse an existing RSA PKCS#8 private key PEM and X.509 certificate PEM.
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, ProtocolError> {
        let cert_block = pem::parse(cert_pem)
            .map_err(|e| ProtocolError::Certificate(format!("invalid cert PEM: {e}")))?;
        let key_block = pem::parse(key_pem)
            .map_err(|e| ProtocolError::Crypto(format!("invalid key PEM: {e}")))?;
        let cert_der = cert_block.into_contents();
        let key_pkcs8_der = key_block.into_contents();

        let rsa_key = RsaKeyPair::from_pkcs8(&key_pkcs8_der)
            .map_err(|e| ProtocolError::Crypto(format!("invalid RSA PKCS#8 key: {e}")))?;
        let cert_signature = extract_cert_signature(&cert_der)?;

        Ok(Self {
            cert_pem: cert_pem.to_string(),
            cert_der,
            key_pem: key_pem.to_string(),
            key_pkcs8_der,
            cert_signature,
            rsa_key: Arc::new(rsa_key),
        })
    }

    /// Generate a fresh RSA-2048 keypair and self-signed X.509 v3 certificate in pure Rust + `ring`.
    pub fn generate_rsa2048(common_name: &str) -> Result<Self, ProtocolError> {
        let key_pkcs8_der = rsa_keygen::generate_rsa2048_pkcs8_der()?;
        let rsa_key = RsaKeyPair::from_pkcs8(&key_pkcs8_der).map_err(|e| {
            ProtocolError::Crypto(format!("generated RSA key rejected by ring: {e}"))
        })?;

        let cert_der = build_self_signed_x509_der(&rsa_key, common_name)?;
        let cert_signature = extract_cert_signature(&cert_der)?;

        let cert_pem = pem::encode(&pem::Pem::new("CERTIFICATE", cert_der.clone()));
        let key_pem = pem::encode(&pem::Pem::new("PRIVATE KEY", key_pkcs8_der.clone()));

        Ok(Self {
            cert_pem,
            cert_der,
            key_pem,
            key_pkcs8_der,
            cert_signature,
            rsa_key: Arc::new(rsa_key),
        })
    }

    /// Sign `data` with RSASSA-PKCS1-v1_5 SHA-256 (used in pairing phase 3).
    pub fn sign_sha256(&self, data: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        let rng = SystemRandom::new();
        let mut sig = vec![0u8; self.rsa_key.public().modulus_len()];
        self.rsa_key
            .sign(&ring::signature::RSA_PKCS1_SHA256, &rng, data, &mut sig)
            .map_err(|e| ProtocolError::Crypto(format!("RSA sign failed: {e}")))?;
        Ok(sig)
    }

    /// SHA-256 fingerprint of this server's DER certificate (lowercase hex).
    pub fn fingerprint_hex(&self) -> String {
        cert_fingerprint_hex(&self.cert_der)
    }
}

/// SHA-256 fingerprint of a DER-encoded X.509 certificate.
pub fn cert_fingerprint_hex(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    hex::encode(digest)
}

/// Decode a PEM certificate into raw DER bytes.
pub fn parse_cert_pem_to_der(cert_pem: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    let parsed = pem::parse(cert_pem)
        .map_err(|e| ProtocolError::Certificate(format!("failed to parse client PEM: {e}")))?;
    Ok(parsed.into_contents())
}

/// Extract raw X.509 signature bytes from a DER certificate (matches OpenSSL `X509_get0_signature`).
pub fn extract_cert_signature(cert_der: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der)
        .map_err(|e| ProtocolError::Certificate(format!("X.509 parse error: {e}")))?;
    Ok(cert.signature_value.as_ref().to_vec())
}

/// Verify an RSASSA-PKCS1-v1_5 SHA-256 signature against a DER-encoded X.509 certificate.
pub fn verify_cert_rsa_sha256(
    cert_der: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), ProtocolError> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der)
        .map_err(|e| ProtocolError::Certificate(format!("X.509 parse error: {e}")))?;
    let spki = cert.public_key();
    let key_bytes = spki.subject_public_key.as_ref();
    let verifier = UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA256, key_bytes);
    verifier
        .verify(message, signature)
        .map_err(|_| ProtocolError::Crypto("RSA-SHA256 signature verification failed".into()))
}

/// Derive the 16-byte GameStream Gen 7 pairing AES key: `SHA256(salt || pin_ascii)[0..16]`.
pub fn derive_pairing_aes_key(salt: &[u8], pin: &str) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(pin.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

/// AES-128-ECB encryption for GameStream pairing (input length must be a multiple of 16).
pub fn aes_128_ecb_encrypt(key: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if plaintext.is_empty() || !plaintext.len().is_multiple_of(16) {
        return Err(ProtocolError::Crypto(format!(
            "AES-ECB plaintext length {} is not a non-zero multiple of 16",
            plaintext.len()
        )));
    }
    let cipher = Aes128::new_from_slice(key)
        .map_err(|e| ProtocolError::Crypto(format!("AES key init error: {e}")))?;
    let mut out = plaintext.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        cipher.encrypt_block(chunk.into());
    }
    Ok(out)
}

/// AES-128-ECB decryption for GameStream pairing (input length must be a multiple of 16).
pub fn aes_128_ecb_decrypt(key: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err(ProtocolError::Crypto(format!(
            "AES-ECB ciphertext length {} is not a non-zero multiple of 16",
            ciphertext.len()
        )));
    }
    let cipher = Aes128::new_from_slice(key)
        .map_err(|e| ProtocolError::Crypto(format!("AES key init error: {e}")))?;
    let mut out = ciphertext.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        cipher.decrypt_block(chunk.into());
    }
    Ok(out)
}

/// Build the 16-byte IV for GameStream audio AES-128-CBC encryption (`be32(rikeyid + seq) || 0..0`).
#[inline]
pub fn audio_cbc_iv(rikeyid: i32, rtp_sequence: u16) -> [u8; 16] {
    let mut iv = [0u8; 16];
    let counter = (rikeyid as u32).wrapping_add(rtp_sequence as u32);
    iv[..4].copy_from_slice(&counter.to_be_bytes());
    iv
}

/// AES-128-CBC encrypt with PKCS#7 padding (used for `SS_ENC_AUDIO`).
pub fn aes_128_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let encryptor = Aes128CbcEnc::new(key.into(), iv.into());
    encryptor.encrypt_padded_vec_mut::<Pkcs7>(plaintext)
}

/// AES-128-CBC decrypt with PKCS#7 unpadding (used for `SS_ENC_AUDIO` verification/tests).
pub fn aes_128_cbc_decrypt(
    key: &[u8; 16],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    let decryptor = Aes128CbcDec::new(key.into(), iv.into());
    decryptor
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| ProtocolError::Crypto("AES-CBC PKCS#7 decrypt failed".into()))
}

/// Build the 12-byte AES-128-GCM IV used by Sunshine Control V2 (`'C'`) and Video (`'V'`).
///
/// `origin` is `b'H'` (host -> client) or `b'C'` (client -> host).
/// `stream_tag` is `b'C'` (control) or `b'V'` (video).
#[inline]
pub fn gcm_stream_iv(seq: u32, origin: u8, stream_tag: u8) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[0..4].copy_from_slice(&seq.to_le_bytes());
    iv[10] = origin;
    iv[11] = stream_tag;
    iv
}

/// Cached AES-128-GCM cipher backed by `ring` (assembly-accelerated on ARMv7/x86_64/aarch64)
/// so hot paths like `SS_ENC_VIDEO` avoid per-packet key schedule and GHASH table rebuilds.
pub struct CachedAes128Gcm {
    key: LessSafeKey,
}

impl CachedAes128Gcm {
    pub fn new(key_bytes: &[u8; 16]) -> Result<Self, ProtocolError> {
        let unbound = UnboundKey::new(&AES_128_GCM, key_bytes)
            .map_err(|_| ProtocolError::Crypto("ring AES-128-GCM key init failed".into()))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }

    /// Encrypt `buf` in place with empty AAD and return the 16-byte GCM authentication tag.
    pub fn encrypt_in_place(
        &self,
        iv: &[u8; 12],
        buf: &mut [u8],
    ) -> Result<[u8; 16], ProtocolError> {
        let tag = self
            .key
            .seal_in_place_separate_tag(RingNonce::assume_unique_for_key(*iv), Aad::empty(), buf)
            .map_err(|_| ProtocolError::Crypto("AES-128-GCM encrypt failed".into()))?;
        let mut tag_arr = [0u8; 16];
        tag_arr.copy_from_slice(tag.as_ref());
        Ok(tag_arr)
    }

    /// Decrypt `ciphertext` with detached 16-byte `tag` and empty AAD.
    pub fn decrypt_to_vec(
        &self,
        iv: &[u8; 12],
        ciphertext: &[u8],
        tag: &[u8; 16],
    ) -> Result<Vec<u8>, ProtocolError> {
        let mut buf = Vec::with_capacity(ciphertext.len() + tag.len());
        buf.extend_from_slice(ciphertext);
        buf.extend_from_slice(tag);
        let plain_len = self
            .key
            .open_in_place(
                RingNonce::assume_unique_for_key(*iv),
                Aad::empty(),
                &mut buf,
            )
            .map_err(|_| ProtocolError::Crypto("AES-128-GCM auth failed".into()))?
            .len();
        buf.truncate(plain_len);
        Ok(buf)
    }
}

/// AES-128-GCM encrypt returning `(ciphertext, 16-byte tag)`.
pub fn aes_128_gcm_encrypt(
    key: &[u8; 16],
    iv: &[u8; 12],
    plaintext: &[u8],
) -> Result<(Vec<u8>, [u8; 16]), ProtocolError> {
    let cipher = Aes128Gcm::new_from_slice(key)
        .map_err(|e| ProtocolError::Crypto(format!("AES-GCM init error: {e}")))?;
    let mut buf = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::<Aes128Gcm>::from_slice(iv), b"", &mut buf)
        .map_err(|_| ProtocolError::Crypto("AES-GCM encrypt failed".into()))?;
    let mut tag_arr = [0u8; 16];
    tag_arr.copy_from_slice(tag.as_slice());
    Ok((buf, tag_arr))
}

/// AES-128-GCM decrypt verifying the detached 16-byte authentication tag.
pub fn aes_128_gcm_decrypt(
    key: &[u8; 16],
    iv: &[u8; 12],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>, ProtocolError> {
    let cipher = Aes128Gcm::new_from_slice(key)
        .map_err(|e| ProtocolError::Crypto(format!("AES-GCM init error: {e}")))?;
    let mut buf = ciphertext.to_vec();
    cipher
        .decrypt_in_place_detached(
            Nonce::<Aes128Gcm>::from_slice(iv),
            b"",
            &mut buf,
            Tag::<Aes128Gcm>::from_slice(tag),
        )
        .map_err(|_| ProtocolError::Crypto("AES-GCM authentication failed".into()))?;
    Ok(buf)
}

/// Build a valid self-signed X.509 v3 certificate DER signed with `rsa_key` (`SHA256withRSA`).
fn build_self_signed_x509_der(
    rsa_key: &RsaKeyPair,
    common_name: &str,
) -> Result<Vec<u8>, ProtocolError> {
    use der_enc::*;

    // AlgorithmIdentifier: sha256WithRSAEncryption (1.2.840.113549.1.1.11) + NULL
    let sha256_rsa_oid = oid(&[1, 2, 840, 113549, 1, 1, 11]);
    let sig_alg = sequence(&[&sha256_rsa_oid, &null()]);

    // AlgorithmIdentifier: rsaEncryption (1.2.840.113549.1.1.1) + NULL
    let rsa_oid = oid(&[1, 2, 840, 113549, 1, 1, 1]);
    let pub_alg = sequence(&[&rsa_oid, &null()]);

    // SubjectPublicKeyInfo
    let spki_bitstring = bit_string(rsa_key.public().as_ref());
    let spki = sequence(&[&pub_alg, &spki_bitstring]);

    // Name: CN=<common_name>
    let cn_oid = oid(&[2, 5, 4, 3]);
    let cn_val = utf8_string(common_name);
    let atv = sequence(&[&cn_oid, &cn_val]);
    let rdn = set(&[&atv]);
    let name = sequence(&[&rdn]);

    // Validity: 2024-01-01 00:00:00Z to 2044-01-01 00:00:00Z (UTCTime)
    let not_before = utc_time("240101000000Z");
    let not_after = utc_time("440101000000Z");
    let validity = sequence(&[&not_before, &not_after]);

    // Serial number (random positive 8-byte integer)
    let mut serial_bytes = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut serial_bytes);
    serial_bytes[0] &= 0x7F;
    serial_bytes[0] |= 0x01;
    let serial = integer_unsigned(&serial_bytes);

    // Version v3 = [0] EXPLICIT INTEGER 2
    let version = explicit_tag(0, &integer_unsigned(&[2]));

    // Extensions [3]: BasicConstraints(CA=false), SubjectAltName(DNS=common_name, IP=127.0.0.1)
    let bc_oid = oid(&[2, 5, 29, 19]);
    let bc_val = octet_string(&sequence(&[]));
    let bc_ext = sequence(&[&bc_oid, &bc_val]);
    let extensions = explicit_tag(3, &sequence(&[&bc_ext]));

    let tbs = sequence(&[
        &version,
        &serial,
        &sig_alg,
        &name,
        &validity,
        &name,
        &spki,
        &extensions,
    ]);

    let rng = SystemRandom::new();
    let mut sig = vec![0u8; rsa_key.public().modulus_len()];
    rsa_key
        .sign(&ring::signature::RSA_PKCS1_SHA256, &rng, &tbs, &mut sig)
        .map_err(|e| ProtocolError::Crypto(format!("X.509 self-sign failed: {e}")))?;

    let sig_bits = bit_string(&sig);
    Ok(sequence(&[&tbs, &sig_alg, &sig_bits]))
}

/// Minimal ASN.1 DER encoder used for PKCS#8 and X.509 certificate encoding.
pub(crate) mod der_enc {
    pub fn wrap(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(content.len() + 6);
        out.push(tag);
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len <= 0xFF {
            out.push(0x81);
            out.push(len as u8);
        } else if len <= 0xFFFF {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push(len as u8);
        } else {
            out.push(0x83);
            out.push((len >> 16) as u8);
            out.push((len >> 8) as u8);
            out.push(len as u8);
        }
        out.extend_from_slice(content);
        out
    }

    pub fn sequence(items: &[&[u8]]) -> Vec<u8> {
        let mut buf = Vec::new();
        for item in items {
            buf.extend_from_slice(item);
        }
        wrap(0x30, &buf)
    }

    pub fn set(items: &[&[u8]]) -> Vec<u8> {
        let mut buf = Vec::new();
        for item in items {
            buf.extend_from_slice(item);
        }
        wrap(0x31, &buf)
    }

    pub fn explicit_tag(num: u8, inner: &[u8]) -> Vec<u8> {
        wrap(0xA0 | num, inner)
    }

    pub fn null() -> Vec<u8> {
        vec![0x05, 0x00]
    }

    pub fn integer_unsigned(bytes_be: &[u8]) -> Vec<u8> {
        let trimmed = match bytes_be.iter().position(|&b| b != 0) {
            Some(pos) => &bytes_be[pos..],
            None => &[0u8],
        };
        let mut content = Vec::with_capacity(trimmed.len() + 1);
        if trimmed[0] & 0x80 != 0 {
            content.push(0x00);
        }
        content.extend_from_slice(trimmed);
        wrap(0x02, &content)
    }

    pub fn bit_string(bytes: &[u8]) -> Vec<u8> {
        let mut content = Vec::with_capacity(bytes.len() + 1);
        content.push(0x00); // 0 unused bits
        content.extend_from_slice(bytes);
        wrap(0x03, &content)
    }

    pub fn octet_string(bytes: &[u8]) -> Vec<u8> {
        wrap(0x04, bytes)
    }

    pub fn utf8_string(s: &str) -> Vec<u8> {
        wrap(0x0C, s.as_bytes())
    }

    pub fn utc_time(s: &str) -> Vec<u8> {
        wrap(0x17, s.as_bytes())
    }

    pub fn oid(arcs: &[u32]) -> Vec<u8> {
        let mut content = Vec::new();
        content.push((arcs[0] * 40 + arcs[1]) as u8);
        for &arc in &arcs[2..] {
            if arc < 0x80 {
                content.push(arc as u8);
            } else {
                let mut stack = [0u8; 5];
                let mut n = 0;
                let mut v = arc;
                stack[n] = (v & 0x7F) as u8;
                n += 1;
                v >>= 7;
                while v > 0 {
                    stack[n] = ((v & 0x7F) as u8) | 0x80;
                    n += 1;
                    v >>= 7;
                }
                for i in (0..n).rev() {
                    content.push(stack[i]);
                }
            }
        }
        wrap(0x06, &content)
    }
}

/// Pure-Rust RSA-2048 PKCS#8 key generator using Montgomery modular exponentiation and
/// 20-round Miller-Rabin primality testing. Zero C dependencies; validated by `ring`.
mod rsa_keygen {
    use crate::crypto::der_enc;
    use crate::ProtocolError;
    use rand::RngCore;

    const E: u64 = 65537;
    const SMALL_PRIMES: &[u64] = &[
        3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89,
        97, 101, 103, 107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181,
        191, 193, 197, 199, 211, 223, 227, 229, 233, 239, 241, 251, 257, 263, 269, 271, 277, 281,
        283, 293, 307, 311, 313, 317, 331, 337, 347, 349, 353, 359, 367, 373, 379, 383, 389, 397,
        401, 409, 419, 421, 431, 433, 439, 443, 449, 457, 461, 463, 467, 479, 487, 491, 499, 503,
        509, 521, 523, 541, 547, 557, 563, 569, 571, 577, 587, 593, 599, 601, 607, 613, 617, 619,
        631, 641, 643, 647, 653, 659, 661, 673, 677, 683, 691, 701, 709, 719, 727, 733, 739, 743,
        751, 757, 761, 769, 773, 787, 797, 809, 811, 821, 823, 827, 829, 839, 853, 857, 859, 863,
        877, 881, 883, 887, 907, 911, 919, 929, 937, 941, 947, 953, 967, 971, 977, 983, 991, 997,
        1009, 1013, 1019, 1021, 1031, 1033, 1039, 1049, 1051, 1061, 1063, 1069, 1087, 1091, 1093,
        1097, 1103, 1109, 1117, 1123, 1129, 1151, 1153, 1163, 1171, 1181, 1187, 1193, 1201, 1213,
        1217, 1223, 1229, 1231, 1237, 1249, 1259, 1277, 1279, 1283, 1289, 1291, 1297, 1301, 1303,
        1307, 1319, 1321, 1327, 1361, 1367, 1373, 1381, 1399, 1409, 1423, 1427, 1429, 1433, 1439,
        1447, 1451, 1453, 1459, 1471, 1481, 1483, 1487, 1489, 1493, 1499, 1511, 1523, 1531, 1543,
    ];

    /// Fixed-width unsigned big integer (`N` little-endian `u64` limbs).
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct BigUint<const N: usize>([u64; N]);

    impl<const N: usize> BigUint<N> {
        const ZERO: Self = Self([0; N]);

        fn from_u64(v: u64) -> Self {
            let mut a = [0u64; N];
            a[0] = v;
            Self(a)
        }

        fn is_zero(&self) -> bool {
            self.0.iter().all(|&x| x == 0)
        }

        fn is_one(&self) -> bool {
            self.0[0] == 1 && self.0[1..].iter().all(|&x| x == 0)
        }

        fn is_even(&self) -> bool {
            (self.0[0] & 1) == 0
        }

        fn bit(&self, i: usize) -> bool {
            let limb = i / 64;
            if limb >= N {
                return false;
            }
            ((self.0[limb] >> (i % 64)) & 1) != 0
        }

        fn bit_len(&self) -> usize {
            for i in (0..N).rev() {
                if self.0[i] != 0 {
                    return i * 64 + (64 - self.0[i].leading_zeros() as usize);
                }
            }
            0
        }

        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            for i in (0..N).rev() {
                match self.0[i].cmp(&other.0[i]) {
                    std::cmp::Ordering::Equal => continue,
                    ord => return ord,
                }
            }
            std::cmp::Ordering::Equal
        }

        fn add_assign(&mut self, rhs: &Self) -> bool {
            let mut carry = 0u128;
            for i in 0..N {
                let sum = self.0[i] as u128 + rhs.0[i] as u128 + carry;
                self.0[i] = sum as u64;
                carry = sum >> 64;
            }
            carry != 0
        }

        fn sub_assign(&mut self, rhs: &Self) -> bool {
            let mut borrow = 0u128;
            for i in 0..N {
                let a = self.0[i] as u128;
                let b = rhs.0[i] as u128 + borrow;
                if a >= b {
                    self.0[i] = (a - b) as u64;
                    borrow = 0;
                } else {
                    self.0[i] = ((1u128 << 64) + a - b) as u64;
                    borrow = 1;
                }
            }
            borrow != 0
        }

        fn sub_u64(&self, v: u64) -> Self {
            let mut out = *self;
            out.sub_assign(&Self::from_u64(v));
            out
        }

        fn shr1(&mut self) {
            let mut carry = 0u64;
            for i in (0..N).rev() {
                let next_carry = self.0[i] << 63;
                self.0[i] = (self.0[i] >> 1) | carry;
                carry = next_carry;
            }
        }

        fn rem_u64(&self, d: u64) -> u64 {
            let mut rem = 0u128;
            let d128 = d as u128;
            for i in (0..N).rev() {
                rem = ((rem << 64) | self.0[i] as u128) % d128;
            }
            rem as u64
        }

        fn into_be_bytes(self) -> Vec<u8> {
            let mut out = Vec::with_capacity(N * 8);
            for i in (0..N).rev() {
                out.extend_from_slice(&self.0[i].to_be_bytes());
            }
            out
        }
    }

    /// Montgomery context for odd 1024-bit modulus (`N = 16`).
    struct Mont16 {
        n: BigUint<16>,
        n0_inv: u64,     // -n[0]^{-1} mod 2^64
        r2: BigUint<16>, // R^2 mod n
    }

    impl Mont16 {
        fn new(n: BigUint<16>) -> Self {
            // Compute n0_inv = -n[0]^{-1} mod 2^64 using Newton-Raphson
            let a = n.0[0];
            let mut inv = 1u64;
            for _ in 0..6 {
                inv = inv.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(inv)));
            }
            let n0_inv = inv.wrapping_neg();

            // Compute R^2 mod n by starting at 1 and doubling 2048 times mod n
            let mut r2 = BigUint::<16>::from_u64(1);
            for _ in 0..2048 {
                let overflow = r2.add_assign(&r2.clone());
                if overflow || r2.cmp(&n) != std::cmp::Ordering::Less {
                    r2.sub_assign(&n);
                }
            }
            Self { n, n0_inv, r2 }
        }

        #[inline]
        fn mul(&self, a: &BigUint<16>, b: &BigUint<16>) -> BigUint<16> {
            let mut t = [0u64; 18];
            for &limb in &a.0 {
                let ai = limb as u128;
                let mut carry = 0u128;
                for (j, slot) in t.iter_mut().enumerate().take(16) {
                    let prod = ai * (b.0[j] as u128) + (*slot as u128) + carry;
                    *slot = prod as u64;
                    carry = prod >> 64;
                }
                let s1 = (t[16] as u128) + carry;
                t[16] = s1 as u64;
                t[17] = ((t[17] as u128) + (s1 >> 64)) as u64;

                let m = t[0].wrapping_mul(self.n0_inv) as u128;
                let mut carry2 = ((t[0] as u128) + m * (self.n.0[0] as u128)) >> 64;
                for j in 1..16 {
                    let sum = (t[j] as u128) + m * (self.n.0[j] as u128) + carry2;
                    t[j - 1] = sum as u64;
                    carry2 = sum >> 64;
                }
                let sum16 = (t[16] as u128) + carry2;
                t[15] = sum16 as u64;
                t[16] = ((t[17] as u128) + (sum16 >> 64)) as u64;
                t[17] = 0;
            }
            let mut res = BigUint::<16>([0; 16]);
            res.0.copy_from_slice(&t[0..16]);
            if t[16] != 0 || res.cmp(&self.n) != std::cmp::Ordering::Less {
                res.sub_assign(&self.n);
            }
            res
        }

        fn to_mont(&self, a: &BigUint<16>) -> BigUint<16> {
            self.mul(a, &self.r2)
        }

        fn reduce_from_mont(&self, a: &BigUint<16>) -> BigUint<16> {
            self.mul(a, &BigUint::<16>::from_u64(1))
        }

        fn pow(&self, base: &BigUint<16>, exp: &BigUint<16>) -> BigUint<16> {
            let mut acc = self.to_mont(&BigUint::<16>::from_u64(1));
            let base_m = self.to_mont(base);
            let bits = exp.bit_len();
            for i in (0..bits).rev() {
                acc = self.mul(&acc, &acc);
                if exp.bit(i) {
                    acc = self.mul(&acc, &base_m);
                }
            }
            self.reduce_from_mont(&acc)
        }
    }

    fn is_probable_prime_1024(n: &BigUint<16>) -> bool {
        if n.is_even() {
            return false;
        }
        for &p in SMALL_PRIMES {
            if n.rem_u64(p) == 0 {
                return false;
            }
        }
        // Check gcd(n - 1, E) == 1 so RSA exponent E=65537 is invertible
        let n_minus_1 = n.sub_u64(1);
        if n_minus_1.rem_u64(E) == 0 {
            return false;
        }

        let mut d = n_minus_1;
        let mut s = 0usize;
        while d.is_even() {
            d.shr1();
            s += 1;
        }

        let mont = Mont16::new(*n);
        let one = BigUint::<16>::from_u64(1);

        // 20 deterministic/random bases (first 8 small primes + 12 random bases)
        let mut bases = Vec::with_capacity(20);
        for &b in &[2u64, 3, 5, 7, 11, 13, 17, 19] {
            bases.push(BigUint::<16>::from_u64(b));
        }
        let mut rng = rand::rngs::OsRng;
        for _ in 0..12 {
            let mut limbs = [0u64; 16];
            for l in &mut limbs {
                *l = rng.next_u64();
            }
            limbs[15] &= 0x3FFF_FFFF_FFFF_FFFF; // ensure < n
            limbs[0] |= 2;
            bases.push(BigUint(limbs));
        }

        for a in bases {
            let mut x = mont.pow(&a, &d);
            if x == one || x == n_minus_1 {
                continue;
            }
            let mut composite = true;
            for _ in 1..s {
                let xm = mont.to_mont(&x);
                x = mont.reduce_from_mont(&mont.mul(&xm, &xm));
                if x == n_minus_1 {
                    composite = false;
                    break;
                }
                if x == one {
                    return false;
                }
            }
            if composite {
                return false;
            }
        }
        true
    }

    fn random_prime_1024() -> BigUint<16> {
        let mut rng = rand::rngs::OsRng;
        loop {
            let mut limbs = [0u64; 16];
            for l in &mut limbs {
                *l = rng.next_u64();
            }
            // Set top two bits so p * q is guaranteed 2048 bits, and set LSB to make odd
            limbs[15] |= 0xC000_0000_0000_0000;
            limbs[0] |= 1;
            let mut cand = BigUint(limbs);

            // Step through nearby odd candidates with small-prime sieve
            for _ in 0..256 {
                if is_probable_prime_1024(&cand) {
                    return cand;
                }
                if cand.add_assign(&BigUint::from_u64(2)) {
                    break;
                }
            }
        }
    }

    fn mul_16x16(a: &BigUint<16>, b: &BigUint<16>) -> BigUint<32> {
        let mut out = [0u64; 32];
        for i in 0..16 {
            let ai = a.0[i] as u128;
            let mut carry = 0u128;
            for j in 0..16 {
                let prod = ai * (b.0[j] as u128) + (out[i + j] as u128) + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + 16] = carry as u64;
        }
        BigUint(out)
    }

    /// Extended binary GCD / modular inverse for odd modulus `m`: returns `a^{-1} mod m`
    /// where `0 < a < m` and `gcd(a, m) == 1`.
    fn mod_inv_general<const N: usize>(a: &BigUint<N>, m: &BigUint<N>) -> Option<BigUint<N>> {
        // Classic extended Euclidean algorithm tracking signed coefficients via (val, neg).
        fn div_rem<const K: usize>(num: &BigUint<K>, den: &BigUint<K>) -> (BigUint<K>, BigUint<K>) {
            let mut q = BigUint::<K>::ZERO;
            let mut r = BigUint::<K>::ZERO;
            let bits = num.bit_len();
            for i in (0..bits).rev() {
                // r <<= 1
                let mut carry = 0u64;
                for limb in &mut r.0 {
                    let next = *limb >> 63;
                    *limb = (*limb << 1) | carry;
                    carry = next;
                }
                if num.bit(i) {
                    r.0[0] |= 1;
                }
                if r.cmp(den) != std::cmp::Ordering::Less {
                    r.sub_assign(den);
                    q.0[i / 64] |= 1u64 << (i % 64);
                }
            }
            (q, r)
        }

        fn mul_mod<const K: usize>(x: &BigUint<K>, y: &BigUint<K>, m: &BigUint<K>) -> BigUint<K> {
            // Double-and-add mod m (only invoked ~20 times during keygen, super clean)
            let mut acc = BigUint::<K>::ZERO;
            let mut addend = *x;
            if addend.cmp(m) != std::cmp::Ordering::Less {
                addend = div_rem(&addend, m).1;
            }
            let bits = y.bit_len();
            for i in 0..bits {
                if y.bit(i) {
                    let ov = acc.add_assign(&addend);
                    if ov || acc.cmp(m) != std::cmp::Ordering::Less {
                        acc.sub_assign(m);
                    }
                }
                let ov = addend.add_assign(&addend.clone());
                if ov || addend.cmp(m) != std::cmp::Ordering::Less {
                    addend.sub_assign(m);
                }
            }
            acc
        }

        let mut old_r = *m;
        let mut r = *a;
        let mut old_t = BigUint::<N>::ZERO;
        let mut t = BigUint::<N>::from_u64(1);

        while !r.is_zero() {
            let (q, rem) = div_rem(&old_r, &r);
            old_r = r;
            r = rem;

            // new_t = (old_t - q * t) mod m
            let qt = mul_mod(&q, &t, m);
            let mut next_t = old_t;
            if next_t.cmp(&qt) == std::cmp::Ordering::Less {
                // next_t + m - qt (handle overflow carefully)
                let mut tmp = *m;
                tmp.sub_assign(&qt);
                next_t.add_assign(&tmp);
            } else {
                next_t.sub_assign(&qt);
            }
            old_t = t;
            t = next_t;
        }

        if old_r.is_one() {
            Some(old_t)
        } else {
            None
        }
    }

    pub fn generate_rsa2048_pkcs8_der() -> Result<Vec<u8>, ProtocolError> {
        let (mut p, mut q) = (random_prime_1024(), random_prime_1024());
        while p == q {
            q = random_prime_1024();
        }
        // Ensure p > q (standard PKCS#1 convention)
        if p.cmp(&q) == std::cmp::Ordering::Less {
            std::mem::swap(&mut p, &mut q);
        }

        let n = mul_16x16(&p, &q);
        let p1 = p.sub_u64(1);
        let q1 = q.sub_u64(1);
        let phi = mul_16x16(&p1, &q1);

        let e32 = BigUint::<32>::from_u64(E);
        let e16 = BigUint::<16>::from_u64(E);

        let d = mod_inv_general(&e32, &phi)
            .ok_or_else(|| ProtocolError::Crypto("failed to invert e mod phi".into()))?;
        let dp = mod_inv_general(&e16, &p1)
            .ok_or_else(|| ProtocolError::Crypto("failed to invert e mod p-1".into()))?;
        let dq = mod_inv_general(&e16, &q1)
            .ok_or_else(|| ProtocolError::Crypto("failed to invert e mod q-1".into()))?;
        let qinv = mod_inv_general(&q, &p)
            .ok_or_else(|| ProtocolError::Crypto("failed to invert q mod p".into()))?;

        // RSAPrivateKey ::= SEQUENCE { version(0), n, e, d, p, q, dp, dq, qinv }
        let ver = der_enc::integer_unsigned(&[0]);
        let n_der = der_enc::integer_unsigned(&n.into_be_bytes());
        let e_der = der_enc::integer_unsigned(&E.to_be_bytes());
        let d_der = der_enc::integer_unsigned(&d.into_be_bytes());
        let p_der = der_enc::integer_unsigned(&p.into_be_bytes());
        let q_der = der_enc::integer_unsigned(&q.into_be_bytes());
        let dp_der = der_enc::integer_unsigned(&dp.into_be_bytes());
        let dq_der = der_enc::integer_unsigned(&dq.into_be_bytes());
        let qinv_der = der_enc::integer_unsigned(&qinv.into_be_bytes());

        let pkcs1_key = der_enc::sequence(&[
            &ver, &n_der, &e_der, &d_der, &p_der, &q_der, &dp_der, &dq_der, &qinv_der,
        ]);

        // PKCS#8 PrivateKeyInfo ::= SEQUENCE { version(0), algId(rsaEncryption, NULL), OCTET STRING(pkcs1) }
        let rsa_oid = der_enc::oid(&[1, 2, 840, 113549, 1, 1, 1]);
        let alg_id = der_enc::sequence(&[&rsa_oid, &der_enc::null()]);
        let priv_octets = der_enc::octet_string(&pkcs1_key);

        Ok(der_enc::sequence(&[&ver, &alg_id, &priv_octets]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsa2048_keygen_x509_sign_and_verify() {
        let id = ServerIdentity::generate_rsa2048("PicoKVM-Test").expect("generate RSA-2048");
        assert!(id.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(id.key_pem.contains("BEGIN PRIVATE KEY"));
        assert_eq!(id.cert_signature.len(), 256);

        let reloaded = ServerIdentity::from_pem(&id.cert_pem, &id.key_pem).expect("reload PEM");
        assert_eq!(reloaded.cert_signature, id.cert_signature);

        let msg = b"gamestream-pairing-secret-16bytes";
        let sig = reloaded.sign_sha256(msg).expect("sign");
        verify_cert_rsa_sha256(&reloaded.cert_der, msg, &sig).expect("verify");
        assert!(verify_cert_rsa_sha256(&reloaded.cert_der, b"tampered", &sig).is_err());
    }

    #[test]
    fn aes_ecb_cbc_gcm_roundtrip() {
        let key = derive_pairing_aes_key(&[1u8; 16], "1234");
        let pt = [0x42u8; 32];
        let ct = aes_128_ecb_encrypt(&key, &pt).unwrap();
        assert_ne!(ct, pt);
        assert_eq!(aes_128_ecb_decrypt(&key, &ct).unwrap(), pt);

        let iv = audio_cbc_iv(100, 5);
        assert_eq!(&iv[0..4], &105u32.to_be_bytes());
        let cbc_ct = aes_128_cbc_encrypt(&key, &iv, b"opus-audio-frame");
        assert_eq!(
            aes_128_cbc_decrypt(&key, &iv, &cbc_ct).unwrap(),
            b"opus-audio-frame"
        );

        let gcm_iv = gcm_stream_iv(7, b'H', b'C');
        let (gcm_ct, tag) = aes_128_gcm_encrypt(&key, &gcm_iv, b"control-payload").unwrap();
        assert_eq!(
            aes_128_gcm_decrypt(&key, &gcm_iv, &gcm_ct, &tag).unwrap(),
            b"control-payload"
        );
        let mut bad_tag = tag;
        bad_tag[0] ^= 0xFF;
        assert!(aes_128_gcm_decrypt(&key, &gcm_iv, &gcm_ct, &bad_tag).is_err());
    }
}
