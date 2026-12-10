//! Web Push to the owner's phone: VAPID auth (RFC 8292) and aes128gcm payload encryption (RFC 8291), written out on
//! RustCrypto because the web-push crate pulls in openssl. The server's key (`.git/brain-vapid`) and the phone
//! subscriptions (`.git/push.json`) live in .git/, never committed.
//!
//! PUSH_CONTACT: the `sub` claim push services may use to reach the sender (default mailto:brain@example.com).

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

use aes_gcm::aead::Aead;
use aes_gcm::{Aes128Gcm, KeyInit};
use base64ct::{Base64UrlUnpadded, Encoding};
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::Result;
use crate::aiproxy::nonempty;

/// Record size in the aes128gcm header; one record holds any notification.
const RECORD_SIZE: u32 = 4096;
/// How long a push service keeps a message for a phone that's offline.
const TTL_SECS: &str = "86400";

/// push.json is read and rewritten by requests and the reminder thread: one at a time.
static SUBS: Mutex<()> = Mutex::new(());

fn b64(bytes: &[u8]) -> String {
    Base64UrlUnpadded::encode_string(bytes)
}

fn unb64(s: &str) -> Result<Vec<u8>> {
    Ok(Base64UrlUnpadded::decode_vec(s.trim_end_matches('=')).map_err(|e| format!("bad base64: {e}"))?)
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

fn uncompressed(key: &PublicKey) -> Vec<u8> {
    key.to_encoded_point(false).as_bytes().to_vec()
}

/// The server's VAPID key, made on first use.
fn key(vault: &Path) -> Result<SecretKey> {
    let path = vault.join(".git/brain-vapid");
    if let Ok(t) = fs::read_to_string(&path) {
        return Ok(SecretKey::from_slice(&unb64(t.trim())?)?);
    }
    let key = loop {
        if let Ok(k) = SecretKey::from_slice(&random::<32>()?) {
            break k;
        }
    };
    fs::write(&path, b64(&key.to_bytes()))?;
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(key)
}

/// For the page's pushManager.subscribe (applicationServerKey).
pub fn public_key(vault: &Path) -> Result<String> {
    Ok(b64(&uncompressed(&key(vault)?.public_key())))
}

fn subs_path(vault: &Path) -> std::path::PathBuf {
    vault.join(".git/push.json")
}

fn load(vault: &Path) -> Vec<Value> {
    fs::read_to_string(subs_path(vault)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Store a PushSubscription (its JSON: {endpoint, keys: {p256dh, auth}}). Returns false if it was already stored.
pub fn subscribe(vault: &Path, sub: &Value) -> Result<bool> {
    let endpoint = sub["endpoint"].as_str().unwrap_or("");
    if !endpoint.starts_with("https://") || unb64(sub["keys"]["p256dh"].as_str().unwrap_or("")).is_err() || unb64(sub["keys"]["auth"].as_str().unwrap_or("")).is_err() {
        return Err("not a push subscription".into());
    }
    let _guard = SUBS.lock().unwrap_or_else(|e| e.into_inner());
    let mut subs = load(vault);
    if subs.iter().any(|s| s["endpoint"] == endpoint) {
        return Ok(false);
    }
    subs.push(json!({ "endpoint": endpoint, "keys": sub["keys"] }));
    fs::write(subs_path(vault), Value::from(subs).to_string())?;
    Ok(true)
}

/// Send `payload` (shown by web/sw.js: {title, body}) to every subscribed device. Returns how many got it.
/// A device that unsubscribed (404/410) is forgotten.
pub fn send_all(vault: &Path, payload: &Value) -> Result<usize> {
    let key = key(vault)?;
    let _guard = SUBS.lock().unwrap_or_else(|e| e.into_inner());
    let subs = load(vault);
    let (mut delivered, mut keep) = (0, vec![]);
    for s in &subs {
        let endpoint = s["endpoint"].as_str().unwrap_or("");
        match send(&key, s, payload.to_string().as_bytes()) {
            Ok(200..=299) => delivered += 1,
            Ok(404 | 410) => {
                eprintln!("push: device gone, forgetting it ({})", host(endpoint));
                continue;
            }
            Ok(code) => eprintln!("push: {} refused: {code}", host(endpoint)),
            Err(e) => eprintln!("push: {} failed: {e}", host(endpoint)),
        }
        keep.push(s.clone());
    }
    if keep.len() != subs.len() {
        fs::write(subs_path(vault), Value::from(keep).to_string())?;
    }
    Ok(delivered)
}

/// `https://host[:port]` of an endpoint: the JWT audience, and what logs show instead of the secret path.
fn host(endpoint: &str) -> &str {
    let rest = endpoint.find("://").map_or(0, |i| i + 3);
    endpoint[rest..].find('/').map_or(endpoint, |i| &endpoint[..rest + i])
}

fn send(key: &SecretKey, sub: &Value, payload: &[u8]) -> Result<u16> {
    let endpoint = sub["endpoint"].as_str().unwrap_or("");
    let ua_public = unb64(sub["keys"]["p256dh"].as_str().unwrap_or(""))?;
    let auth = unb64(sub["keys"]["auth"].as_str().unwrap_or(""))?;
    let ephemeral = loop {
        if let Ok(k) = SecretKey::from_slice(&random::<32>()?) {
            break k;
        }
    };
    let body = encrypt(&ua_public, &auth, payload, &ephemeral, random::<16>()?)?;
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let resp = agent
        .post(endpoint)
        .header("TTL", TTL_SECS)
        .header("Urgency", "high")
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("Authorization", vapid(key, host(endpoint), chrono::Utc::now().timestamp())?)
        .send(&body[..])?;
    Ok(resp.status().as_u16())
}

/// `vapid t=<ES256 JWT>, k=<public key>`, valid 12 hours.
fn vapid(key: &SecretKey, audience: &str, now: i64) -> Result<String> {
    let contact = nonempty("PUSH_CONTACT").unwrap_or_else(|| "mailto:brain@example.com".into());
    let claims = json!({ "aud": audience, "exp": now + 12 * 3600, "sub": contact });
    let unsigned = format!("{}.{}", b64(br#"{"typ":"JWT","alg":"ES256"}"#), b64(claims.to_string().as_bytes()));
    let sig: Signature = SigningKey::from(key).sign(unsigned.as_bytes());
    Ok(format!("vapid t={unsigned}.{}, k={}", b64(&sig.to_bytes()), b64(&uncompressed(&key.public_key()))))
}

/// RFC 8291: the message body for one device, from our one-off key pair and salt.
fn encrypt(ua_public: &[u8], auth: &[u8], payload: &[u8], ephemeral: &SecretKey, salt: [u8; 16]) -> Result<Vec<u8>> {
    let ua = PublicKey::from_sec1_bytes(ua_public)?;
    let as_public = uncompressed(&ephemeral.public_key());
    let shared = p256::ecdh::diffie_hellman(ephemeral.to_nonzero_scalar(), ua.as_affine());
    let expand = |salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]| Hkdf::<Sha256>::new(Some(salt), ikm).expand(info, out).map_err(|e| e.to_string());
    let mut ikm = [0u8; 32];
    expand(auth, shared.raw_secret_bytes(), &[b"WebPush: info\0", ua_public, &as_public].concat(), &mut ikm)?;
    let (mut cek, mut nonce) = ([0u8; 16], [0u8; 12]);
    expand(&salt, &ikm, b"Content-Encoding: aes128gcm\0", &mut cek)?;
    expand(&salt, &ikm, b"Content-Encoding: nonce\0", &mut nonce)?;
    // One record, so it's the last: delimiter 2, no padding.
    let plain = [payload, &[2]].concat();
    let sealed = Aes128Gcm::new_from_slice(&cek)?.encrypt(&nonce.into(), &plain[..]).map_err(|e| e.to_string())?;
    Ok([&salt[..], &RECORD_SIZE.to_be_bytes(), &[as_public.len() as u8], &as_public, &sealed].concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::VerifyingKey;
    use p256::ecdsa::signature::Verifier;

    #[test]
    fn encrypts_like_rfc8291_example() {
        // RFC 8291 section 5.
        let ephemeral = SecretKey::from_slice(&unb64("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap()).unwrap();
        let ua_public = unb64("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4").unwrap();
        let auth = unb64("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let salt: [u8; 16] = unb64("DGv6ra1nlYgDCS1FRnbzlw").unwrap().try_into().unwrap();
        let body = encrypt(&ua_public, &auth, b"When I grow up, I want to be a watermelon", &ephemeral, salt).unwrap();
        assert_eq!(
            b64(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_header_verifies() {
        let key = SecretKey::from_slice(&[7u8; 32]).unwrap();
        let h = vapid(&key, "https://web.push.apple.com", 1000).unwrap();
        let (t, k) = h.strip_prefix("vapid t=").unwrap().split_once(", k=").unwrap();
        let (unsigned, sig) = t.rsplit_once('.').unwrap();
        let claims: Value = serde_json::from_slice(&unb64(unsigned.split('.').nth(1).unwrap()).unwrap()).unwrap();
        assert_eq!((claims["aud"].as_str(), claims["exp"].as_i64()), (Some("https://web.push.apple.com"), Some(1000 + 43200)));
        let vk = VerifyingKey::from_sec1_bytes(&unb64(k).unwrap()).unwrap();
        vk.verify(unsigned.as_bytes(), &Signature::from_slice(&unb64(sig).unwrap()).unwrap()).unwrap();
    }

    #[test]
    fn hosts() {
        assert_eq!(host("https://fcm.googleapis.com/fcm/send/abc"), "https://fcm.googleapis.com");
        assert_eq!(host("https://h:8443/x"), "https://h:8443");
    }
}
