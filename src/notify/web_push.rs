//! Minimal Web Push support: VAPID (RFC 8292) request signing and
//! `aes128gcm` (RFC 8291) payload encryption.
//!
//! These are the only parts of the `web-push` crate this project used. The
//! implementation is built directly on RustCrypto primitives (`p256`,
//! `aes-gcm`, `hkdf`, `sha2`) so the transport stays on `reqwest`/rustls.

use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use p256::{
    PublicKey, SecretKey,
    ecdh::diffie_hellman,
    ecdsa::{Signature, SigningKey, signature::Signer},
    elliptic_curve::sec1::ToEncodedPoint,
    pkcs8::DecodePrivateKey,
};
use rand_core::{OsRng, RngCore};
use reqwest::Url;
use sha2::Sha256;

/// Value of the `Content-Encoding` header for encrypted payloads.
pub const CONTENT_ENCODING: &str = "aes128gcm";

const SALT_LENGTH: usize = 16;
const PUBLIC_KEY_LENGTH: usize = 65;
const AUTH_SECRET_LENGTH: usize = 16;
const CONTENT_KEY_LENGTH: usize = 16;
const NONCE_LENGTH: usize = 12;
const RECORD_SIZE: u32 = 4096;
const PADDING_BLOCK_SIZE: usize = 128;
/// Largest plaintext that fits a single ECE record after padding.
const MAX_PLAINTEXT_LENGTH: usize = 3052;
const VAPID_TOKEN_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
/// Contact address for the `sub` claim. Some push services require it; this is
/// the default the previous `web-push`-based implementation sent.
const VAPID_SUBJECT: &str = "mailto:example@example.com";

/// A VAPID (RFC 8292) signing key: a P-256 private key loaded from PEM.
pub struct VapidKey {
    signing_key: SigningKey,
}

impl VapidKey {
    /// Loads a VAPID private key from either a SEC1 (`EC PRIVATE KEY`) or
    /// PKCS#8 (`PRIVATE KEY`) PEM document.
    pub fn from_pem(pem: &[u8]) -> Result<Self> {
        let pem = std::str::from_utf8(pem).context("VAPID key is not valid UTF-8")?;
        let block = private_key_pem(pem)?;
        let secret_key = SecretKey::from_sec1_pem(block)
            .or_else(|_| SecretKey::from_pkcs8_pem(block))
            .context("VAPID key is not a valid P-256 SEC1 or PKCS#8 private key")?;
        Ok(Self {
            signing_key: SigningKey::from(&secret_key),
        })
    }

    /// The uncompressed public key bytes sent in the `k=` VAPID parameter.
    pub fn public_key(&self) -> Vec<u8> {
        self.signing_key
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec()
    }

    /// Builds the `Authorization` header value for a push request to `endpoint`.
    pub fn authorization_header(&self, endpoint: &str) -> Result<String> {
        let audience = audience(endpoint)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?
            .as_secs();
        let header = serde_json::json!({ "alg": "ES256", "typ": "JWT" });
        let claims = serde_json::json!({
            "iat": now,
            "exp": now + VAPID_TOKEN_LIFETIME.as_secs(),
            "nbf": now,
            "sub": VAPID_SUBJECT,
            "aud": audience,
        });
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?),
        );
        let signature: Signature = self.signing_key.sign(signing_input.as_bytes());
        let token = format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        );
        Ok(format!(
            "vapid t={token}, k={}",
            URL_SAFE_NO_PAD.encode(self.public_key())
        ))
    }
}

/// Encrypts a push payload for a subscription using `aes128gcm` (RFC 8291).
///
/// `p256dh` and `auth` are the base64url-encoded subscription keys the browser
/// provided when subscribing. Returns the request body, which must be sent with
/// [`CONTENT_ENCODING`] as the `Content-Encoding` header.
pub fn encrypt_payload(p256dh: &str, auth: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
    if plaintext.is_empty() {
        bail!("push payload is empty");
    }
    if plaintext.len() > MAX_PLAINTEXT_LENGTH {
        bail!(
            "push payload is {} bytes; the maximum is {MAX_PLAINTEXT_LENGTH}",
            plaintext.len()
        );
    }

    let receiver_public_bytes = URL_SAFE_NO_PAD
        .decode(p256dh)
        .context("invalid p256dh key encoding")?;
    let auth_secret = URL_SAFE_NO_PAD
        .decode(auth)
        .context("invalid auth secret encoding")?;
    if auth_secret.len() != AUTH_SECRET_LENGTH {
        bail!(
            "auth secret is {} bytes; expected {AUTH_SECRET_LENGTH}",
            auth_secret.len()
        );
    }
    let receiver_public = PublicKey::from_sec1_bytes(&receiver_public_bytes)
        .map_err(|_| anyhow!("invalid p256dh public key"))?;

    let sender_secret = SecretKey::random(&mut OsRng);
    let mut salt = [0u8; SALT_LENGTH];
    OsRng.fill_bytes(&mut salt);

    let padding = PADDING_BLOCK_SIZE - (plaintext.len() % PADDING_BLOCK_SIZE);
    encrypt_aes128gcm(
        &receiver_public,
        &auth_secret,
        plaintext,
        &salt,
        &sender_secret,
        padding,
    )
}

/// Returns the first SEC1 or PKCS#8 private-key block, ignoring any other PEM
/// sections in the file (for example an appended public key).
fn private_key_pem(pem: &str) -> Result<&str> {
    for label in ["EC PRIVATE KEY", "PRIVATE KEY"] {
        let begin = format!("-----BEGIN {label}-----");
        let end = format!("-----END {label}-----");
        if let Some(start) = pem.find(&begin) {
            let rest = &pem[start..];
            if let Some(end_offset) = rest.find(&end) {
                return Ok(&pem[start..start + end_offset + end.len()]);
            }
        }
    }
    bail!("no PEM-encoded P-256 private key found")
}

/// Validates a push subscription endpoint before it is stored or used.
///
/// Browsers only produce `https` endpoints on public DNS hosts. Rejecting
/// everything else keeps an unauthenticated client from pointing the
/// notification sender at internal services (SSRF).
pub fn validate_endpoint(endpoint: &str) -> Result<Url> {
    let url = Url::parse(endpoint).context("invalid push endpoint")?;
    if url.scheme() != "https" {
        bail!("push endpoint must use https, not {}", url.scheme());
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("push endpoint has no host"))?;
    // `host_str` keeps the brackets around IPv6 literals and may keep a
    // trailing dot on a name; normalize both before classifying the host.
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.');
    if host.parse::<IpAddr>().is_ok() {
        bail!("push endpoint must use a DNS name, not an IP address");
    }
    if is_local_host(host) {
        bail!("push endpoint must not be a local host");
    }
    Ok(url)
}

/// Whether `host` names a local or otherwise non-public destination.
fn is_local_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
        || host.ends_with(".lan")
}

/// The `aud` claim: the origin (scheme and host) of the push endpoint.
fn audience(endpoint: &str) -> Result<String> {
    let url = validate_endpoint(endpoint)?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("push endpoint has no host"))?;
    Ok(format!("{}://{}", url.scheme(), host))
}

/// Encrypts a single-record `aes128gcm` payload with explicit sender key
/// material and padding, so tests can reproduce the RFC 8291 vector.
fn encrypt_aes128gcm(
    receiver_public: &PublicKey,
    auth_secret: &[u8],
    plaintext: &[u8],
    salt: &[u8; SALT_LENGTH],
    sender_secret: &SecretKey,
    padding: usize,
) -> Result<Vec<u8>> {
    let receiver_public_bytes = receiver_public.to_encoded_point(false);
    let sender_public = sender_secret.public_key();
    let sender_public_bytes = sender_public.to_encoded_point(false);
    debug_assert_eq!(sender_public_bytes.len(), PUBLIC_KEY_LENGTH);

    let shared_secret = diffie_hellman(
        sender_secret.to_nonzero_scalar(),
        receiver_public.as_affine(),
    );

    // IKM = HKDF-SHA256(auth_secret, ECDH secret, "WebPush: info\0" || receiver || sender)
    let mut ikm_info = Vec::with_capacity(14 + PUBLIC_KEY_LENGTH * 2);
    ikm_info.extend_from_slice(b"WebPush: info\0");
    ikm_info.extend_from_slice(receiver_public_bytes.as_bytes());
    ikm_info.extend_from_slice(sender_public_bytes.as_bytes());
    let ikm = hkdf_sha256(auth_secret, shared_secret.raw_secret_bytes(), &ikm_info, 32)?;

    let key = hkdf_sha256(
        salt,
        &ikm,
        b"Content-Encoding: aes128gcm\0",
        CONTENT_KEY_LENGTH,
    )?;
    let nonce = hkdf_sha256(salt, &ikm, b"Content-Encoding: nonce\0", NONCE_LENGTH)?;

    // The record must end with at least the delimiter byte.
    let padding = padding.max(1);
    if plaintext.len() + padding > RECORD_SIZE as usize - 16 {
        bail!("push payload is too large for a single record");
    }

    let mut padded = Vec::with_capacity(plaintext.len() + padding);
    padded.extend_from_slice(plaintext);
    padded.push(0x02); // delimiter marking the final record
    padded.resize(plaintext.len() + padding, 0);

    let cipher = Aes128Gcm::new_from_slice(&key).context("invalid content encryption key")?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), padded.as_slice())
        .map_err(|_| anyhow!("push payload encryption failed"))?;

    // aes128gcm header: salt (16) || record size (4) || id length (1) || key id
    let mut body = Vec::with_capacity(21 + sender_public_bytes.len() + ciphertext.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(sender_public_bytes.len() as u8);
    body.extend_from_slice(sender_public_bytes.as_bytes());
    body.extend_from_slice(&ciphertext);
    Ok(body)
}

fn hkdf_sha256(salt: &[u8], secret: &[u8], info: &[u8], length: usize) -> Result<Vec<u8>> {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), secret);
    let mut output = vec![0u8; length];
    hkdf.expand(info, &mut output)
        .map_err(|_| anyhow!("invalid HKDF output length {length}"))?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use p256::{
        ecdsa::signature::Verifier,
        pkcs8::{EncodePrivateKey, EncodePublicKey},
    };

    use super::*;

    /// The example VAPID private key from the `web-push` crate's tests.
    const VAPID_PRIVATE_KEY: &str = "IQ9Ur0ykXoHS9gzfYX0aBjy9lvdrjx_PFUXmie9YRcY";
    const VAPID_PUBLIC_KEY: &str =
        "BMjQIp55pdbU8pfCBKyXcZjlmER_mXt5LqNrN1hrXbdBS5EnhIbMu3Au-RV53iIpztzNXkGI56BFB1udQ8Bq_H4";

    fn vapid_key() -> (VapidKey, SecretKey) {
        let secret =
            SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(VAPID_PRIVATE_KEY).unwrap()).unwrap();
        let pem = secret.to_sec1_pem(Default::default()).unwrap();
        (VapidKey::from_pem(pem.as_bytes()).unwrap(), secret)
    }

    #[test]
    fn derives_vapid_public_key_from_sec1_pem() {
        let (key, _) = vapid_key();
        assert_eq!(URL_SAFE_NO_PAD.encode(key.public_key()), VAPID_PUBLIC_KEY);
    }

    #[test]
    fn derives_vapid_public_key_from_pkcs8_pem() {
        let secret =
            SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(VAPID_PRIVATE_KEY).unwrap()).unwrap();
        let pem = secret.to_pkcs8_pem(Default::default()).unwrap();
        let key = VapidKey::from_pem(pem.as_bytes()).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(key.public_key()), VAPID_PUBLIC_KEY);
    }

    #[test]
    fn ignores_other_pem_sections() {
        let secret =
            SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(VAPID_PRIVATE_KEY).unwrap()).unwrap();
        let private_pem = secret.to_sec1_pem(Default::default()).unwrap();
        let public_pem = secret
            .public_key()
            .to_public_key_pem(Default::default())
            .unwrap();

        let combined = format!("{}{public_pem}", private_pem.as_str());
        let key = VapidKey::from_pem(combined.as_bytes()).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(key.public_key()), VAPID_PUBLIC_KEY);
    }

    #[test]
    fn rejects_invalid_pem() {
        assert!(VapidKey::from_pem(b"not a pem file").is_err());
    }

    #[test]
    fn vapid_authorization_header_is_a_verifiable_es256_jwt() {
        let (key, _) = vapid_key();
        let authorization = key
            .authorization_header("https://fcm.googleapis.com/fcm/send/abc")
            .unwrap();

        let token = authorization
            .strip_prefix("vapid t=")
            .unwrap()
            .split(", k=")
            .next()
            .unwrap();
        let mut parts = token.split('.');
        let (header, claims, signature) = (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        );
        assert!(parts.next().is_none());

        let signature = Signature::from_slice(&URL_SAFE_NO_PAD.decode(signature).unwrap()).unwrap();
        key.signing_key
            .verifying_key()
            .verify(format!("{header}.{claims}").as_bytes(), &signature)
            .unwrap();

        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");

        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["sub"], VAPID_SUBJECT);
        assert!(claims["exp"].as_u64().unwrap() > claims["iat"].as_u64().unwrap());
    }

    #[test]
    fn encrypts_rfc_8291_test_vector() {
        let plaintext = b"When I grow up, I want to be a watermelon";
        let receiver_public = PublicKey::from_sec1_bytes(
            &URL_SAFE_NO_PAD
                .decode("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4")
                .unwrap(),
        )
        .unwrap();
        let auth_secret = URL_SAFE_NO_PAD.decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let sender_secret = SecretKey::from_slice(
            &URL_SAFE_NO_PAD
                .decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")
                .unwrap(),
        )
        .unwrap();
        let salt: [u8; SALT_LENGTH] = URL_SAFE_NO_PAD
            .decode("DGv6ra1nlYgDCS1FRnbzlw")
            .unwrap()
            .try_into()
            .unwrap();
        let expected = URL_SAFE_NO_PAD
            .decode(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
            )
            .unwrap();

        let ciphertext = encrypt_aes128gcm(
            &receiver_public,
            &auth_secret,
            plaintext,
            &salt,
            &sender_secret,
            0,
        )
        .unwrap();
        assert_eq!(ciphertext, expected);
    }

    #[test]
    fn rejects_payloads_that_are_too_large() {
        let p256dh = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        let auth = "BTBZMqHH6r4Tts7J_aSIgg";
        assert!(encrypt_payload(p256dh, auth, &[0u8; MAX_PLAINTEXT_LENGTH + 1]).is_err());
    }

    #[test]
    fn rejects_malformed_subscription_keys() {
        assert!(encrypt_payload("not base64!", "BTBZMqHH6r4Tts7J_aSIgg", b"hi").is_err());
        assert!(
            encrypt_payload(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
                "too-short",
                b"hi",
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_valid_base64_that_is_not_a_p256_point() {
        // A well-formed uncompressed SEC1 encoding whose coordinates (0, 0)
        // are not on the P-256 curve. Decoding must fail rather than proceed
        // with an invalid point.
        let mut bytes = [0u8; PUBLIC_KEY_LENGTH];
        bytes[0] = 0x04;
        let p256dh = URL_SAFE_NO_PAD.encode(bytes);
        assert!(encrypt_payload(&p256dh, "BTBZMqHH6r4Tts7J_aSIgg", b"hi").is_err());
    }

    #[test]
    fn accepts_public_https_push_endpoints() {
        for endpoint in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://updates.push.services.mozilla.com/wpush/v2/abc",
            "https://web.push.apple.com/abc",
        ] {
            assert!(validate_endpoint(endpoint).is_ok(), "{endpoint}");
        }
    }

    #[test]
    fn rejects_non_https_push_endpoints() {
        for endpoint in [
            "http://fcm.googleapis.com/fcm/send/abc",
            "ftp://fcm.googleapis.com/",
        ] {
            assert!(validate_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn rejects_ip_and_local_push_endpoints() {
        for endpoint in [
            "https://169.254.169.254/latest/meta-data/",
            "https://127.0.0.1/",
            "https://127.0.0.1./",
            "https://[::1]/",
            "https://localhost/",
            "https://localhost./",
            "https://push.localhost/",
            "https://metadata.google.internal/",
            "https://printer.local/",
            "https://router.lan/",
        ] {
            assert!(validate_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn rejects_malformed_push_endpoints() {
        assert!(validate_endpoint("not a url").is_err());
        assert!(validate_endpoint("https://").is_err());
    }
}
