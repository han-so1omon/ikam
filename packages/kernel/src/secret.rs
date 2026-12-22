//! E952: secrets sealed in the age format (age-encryption.org/v1, X25519
//! recipients), so a secret can be a config node whose text holds only
//! ciphertext, readable by whoever holds an identity.
//!
//! - [`seal`] encrypts to one or more [`Recipient`]s (public keys, safe to
//!   keep in a public repository); [`open`] decrypts with an [`Identity`].
//!   The bytes are an age file: `age -d -i KEY` opens them, and ikam opens
//!   what `age -r` wrote (checked in `experiments/secrets-age-interop`).
//! - [`bind`] puts the secret's name inside the plaintext and [`unbind`]
//!   checks it, so a ciphertext copied to another name is refused (Sealed
//!   Secrets' scope label, done without age's lack of associated data).
//! - [`Masker`] replaces secret values in a stream (a child's output) with
//!   `***` before it reaches a log, as CI runners mask theirs.
//!
//! Off by default (feature `secrets`).

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

const VERSION: &str = "age-encryption.org/v1";
const X25519_LABEL: &[u8] = b"age-encryption.org/v1/X25519";
const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const BIND: &str = "ikam-secret/v1 ";

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("not an age file: {0}")]
    Format(String),
    #[error("no identity given opens this secret")]
    NoMatch,
    #[error("the secret was changed or damaged")]
    Damaged,
    #[error("bad key: {0}")]
    Key(String),
    #[error("random bytes: {0}")]
    Random(String),
    #[error("{0}")]
    Bound(String),
}

fn random<const N: usize>() -> Result<[u8; N], SecretError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| SecretError::Random(e.to_string()))?;
    Ok(b)
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes)
}

fn unb64(s: &str) -> Result<Vec<u8>, SecretError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(s)
        .map_err(|e| SecretError::Format(format!("base64: {e}")))
}

fn hkdf(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, &mut out)
        .expect("32 bytes is a valid HKDF-SHA-256 length");
    out
}

/// A public key (`age1...`), to seal to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient(PublicKey);

/// A private key (`AGE-SECRET-KEY-1...`), to open with.
pub struct Identity(StaticSecret);

impl Identity {
    pub fn generate() -> Result<Identity, SecretError> {
        Ok(Identity(StaticSecret::from(random::<32>()?)))
    }

    pub fn recipient(&self) -> Recipient {
        Recipient(PublicKey::from(&self.0))
    }

    /// The identity as age writes it.
    pub fn encode(&self) -> String {
        encode("age-secret-key-", self.0.as_bytes()).to_uppercase()
    }

    /// From age's text: the first line that is not a `#` comment.
    pub fn parse(text: &str) -> Result<Identity, SecretError> {
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .ok_or_else(|| SecretError::Key("no identity line".into()))?;
        let bytes = decode(&line.to_lowercase(), "age-secret-key-")?;
        Ok(Identity(StaticSecret::from(bytes)))
    }
}

impl Recipient {
    pub fn encode(&self) -> String {
        encode("age", self.0.as_bytes())
    }

    /// Refuses a low-order point, whose shared secret is zero with any key,
    /// so a file sealed to it would open for anyone (age's spec: abort).
    pub fn parse(s: &str) -> Result<Recipient, SecretError> {
        let key = PublicKey::from(decode(s.trim(), "age")?);
        if !StaticSecret::from([1; 32]).diffie_hellman(&key).was_contributory() {
            return Err(SecretError::Key("a low-order X25519 key, which anyone could open".into()));
        }
        Ok(Recipient(key))
    }
}

fn encode(hrp: &str, data: &[u8]) -> String {
    let hrp = bech32::Hrp::parse(hrp).expect("a fixed valid human-readable part");
    bech32::encode::<bech32::Bech32>(hrp, data).expect("32 bytes fit a bech32 string")
}

fn decode(s: &str, hrp: &str) -> Result<[u8; 32], SecretError> {
    let (h, data) = bech32::decode(s).map_err(|e| SecretError::Key(e.to_string()))?;
    if h.as_str() != hrp {
        return Err(SecretError::Key(format!("expected {hrp}1..., got {}1...", h.as_str())));
    }
    data.try_into()
        .map_err(|_| SecretError::Key("not a 32-byte key".into()))
}

/// `plain` sealed to every recipient, as an age file.
pub fn seal(plain: &[u8], to: &[Recipient]) -> Result<Vec<u8>, SecretError> {
    if to.is_empty() {
        return Err(SecretError::Key("no recipients".into()));
    }
    let file_key = random::<16>()?;
    let mut header = format!("{VERSION}\n");
    for r in to {
        let eph = StaticSecret::from(random::<32>()?);
        let share = PublicKey::from(&eph);
        let shared = eph.diffie_hellman(&r.0);
        if !shared.was_contributory() {
            return Err(SecretError::Key("a low-order X25519 recipient, which anyone could open".into()));
        }
        let salt = [share.as_bytes().as_slice(), r.0.as_bytes()].concat();
        let wrap = hkdf(shared.as_bytes(), &salt, X25519_LABEL);
        let body = ChaCha20Poly1305::new(Key::from_slice(&wrap))
            .encrypt(Nonce::from_slice(&[0; 12]), file_key.as_slice())
            .map_err(|_| SecretError::Damaged)?;
        header.push_str(&format!("-> X25519 {}\n{}\n", b64(share.as_bytes()), b64(&body)));
    }
    header.push_str("---");
    let mac = header_mac(&file_key, header.as_bytes());
    let mut out = format!("{header} {}\n", b64(&mac)).into_bytes();
    let nonce = random::<16>()?;
    out.extend_from_slice(&nonce);
    out.extend(stream(&file_key, &nonce, plain, true)?);
    Ok(out)
}

fn header_mac(file_key: &[u8], header: &[u8]) -> Vec<u8> {
    let key = hkdf(file_key, &[], b"header");
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&key).expect("HMAC takes any key length");
    m.update(header);
    m.finalize().into_bytes().to_vec()
}

/// age's STREAM: 64 KiB chunks, each with a counter nonce whose last byte
/// marks the final chunk. `seal` true encrypts, false decrypts.
fn stream(file_key: &[u8], nonce: &[u8], data: &[u8], seal: bool) -> Result<Vec<u8>, SecretError> {
    let aead = ChaCha20Poly1305::new(Key::from_slice(&hkdf(file_key, nonce, b"payload")));
    let size = if seal { CHUNK } else { CHUNK + TAG };
    let chunks: Vec<&[u8]> = if data.is_empty() { vec![&[]] } else { data.chunks(size).collect() };
    let mut out = Vec::with_capacity(data.len() + TAG);
    for (i, c) in chunks.iter().enumerate() {
        let mut n = [0u8; 12];
        n[3..11].copy_from_slice(&(i as u64).to_be_bytes());
        n[11] = u8::from(i + 1 == chunks.len());
        let n = Nonce::from_slice(&n);
        let part = if seal { aead.encrypt(n, *c) } else { aead.decrypt(n, *c) };
        let part = part.map_err(|_| SecretError::Damaged)?;
        if !seal && part.is_empty() && i > 0 {
            return Err(SecretError::Damaged);
        }
        out.extend(part);
    }
    Ok(out)
}

/// An age file opened with `id`.
pub fn open(file: &[u8], id: &Identity) -> Result<Vec<u8>, SecretError> {
    let bad = |w: &str| SecretError::Format(w.into());
    let end = file
        .windows(5)
        .position(|w| w == b"\n--- ")
        .ok_or_else(|| bad("no header end"))?;
    let header = std::str::from_utf8(&file[..end + 4]).map_err(|_| bad("header is not text"))?;
    let rest = &file[end + 5..];
    let nl = rest.iter().position(|&b| b == b'\n').ok_or_else(|| bad("no MAC line"))?;
    let mac = unb64(std::str::from_utf8(&rest[..nl]).map_err(|_| bad("MAC"))?)?;
    let payload = &rest[nl + 1..];
    let mut lines = header.lines();
    if lines.next() != Some(VERSION) {
        return Err(bad("not age-encryption.org/v1"));
    }
    let ours = PublicKey::from(&id.0);
    let mut key = None;
    let mut line = lines.next();
    while let Some(l) = line.filter(|l| l.starts_with("-> ")) {
        let args: Vec<&str> = l[3..].split(' ').collect();
        let mut body = String::new();
        line = lines.next();
        while let Some(b) = line.filter(|b| !b.starts_with("-> ") && *b != "---") {
            body.push_str(b);
            line = lines.next();
            if b.len() < 64 {
                break;
            }
        }
        if key.is_none() && args.first() == Some(&"X25519") && args.len() == 2 {
            key = unwrap_x25519(id, &ours, args[1], &body);
        }
    }
    let file_key = key.ok_or(SecretError::NoMatch)?;
    let check = header_mac(&file_key, header.as_bytes());
    use subtle::ConstantTimeEq;
    if !bool::from(check.ct_eq(&mac)) {
        return Err(SecretError::Damaged);
    }
    if payload.len() < 16 + TAG {
        return Err(SecretError::Damaged);
    }
    stream(&file_key, &payload[..16], &payload[16..], false)
}

fn unwrap_x25519(id: &Identity, ours: &PublicKey, share: &str, body: &str) -> Option<[u8; 16]> {
    let share: [u8; 32] = unb64(share).ok()?.try_into().ok()?;
    let shared = id.0.diffie_hellman(&PublicKey::from(share));
    if shared.as_bytes() == &[0; 32] {
        return None;
    }
    let salt = [share.as_slice(), ours.as_bytes()].concat();
    let wrap = hkdf(shared.as_bytes(), &salt, X25519_LABEL);
    let key = ChaCha20Poly1305::new(Key::from_slice(&wrap))
        .decrypt(Nonce::from_slice(&[0; 12]), unb64(body).ok()?.as_slice())
        .ok()?;
    key.try_into().ok()
}

/// `value` with the name it is kept under in front, to seal.
pub fn bind(name: &str, value: &[u8]) -> Vec<u8> {
    [format!("{BIND}{name}\n").as_bytes(), value].concat()
}

/// The value of a plaintext [`bind`] made, refused unless it was bound to
/// `name`.
pub fn unbind(name: &str, plain: &[u8]) -> Result<Vec<u8>, SecretError> {
    let nl = plain.iter().position(|&b| b == b'\n');
    let head = nl.and_then(|i| std::str::from_utf8(&plain[..i]).ok());
    match head.and_then(|h| h.strip_prefix(BIND)) {
        Some(n) if n == name => Ok(plain[nl.unwrap_or(0) + 1..].to_vec()),
        Some(n) => Err(SecretError::Bound(format!("sealed as {n}, kept as {name}: refused"))),
        None => Err(SecretError::Bound(format!("{name}: not sealed by ikam secret (no name inside)"))),
    }
}

/// Replaces each secret value in a byte stream with `***`. Holds back the
/// last `longest - 1` bytes of each push, so a value split across two
/// writes is still caught; [`Masker::finish`] returns what was held.
pub struct Masker {
    values: Vec<Vec<u8>>,
    held: Vec<u8>,
}

impl Masker {
    /// Values shorter than 4 bytes are not masked (they would mask common
    /// text, and are not worth guessing anyway).
    pub fn new(values: &[Vec<u8>]) -> Masker {
        let mut values: Vec<Vec<u8>> = values.iter().filter(|v| v.len() >= 4).cloned().collect();
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        Masker { values, held: Vec::new() }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(bytes);
        let keep = self.values.first().map_or(0, |v| v.len() - 1);
        let masked = self.mask();
        let cut = masked.len().saturating_sub(keep);
        self.held = masked[cut..].to_vec();
        masked[..cut].to_vec()
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let out = self.mask();
        self.held.clear();
        out
    }

    fn mask(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.held.len());
        let mut i = 0;
        'next: while i < self.held.len() {
            for v in &self.values {
                if self.held[i..].starts_with(v) {
                    out.extend_from_slice(b"***");
                    i += v.len();
                    continue 'next;
                }
            }
            out.push(self.held[i]);
            i += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_order_recipients_are_refused() {
        // The X25519 points of small order (0, 1 and the order-8 points), each
        // of which makes the shared secret zero whatever the other key.
        let zero = [0u8; 32];
        let mut one = [0u8; 32];
        one[0] = 1;
        let order8: [u8; 32] = [
            0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f, 0xc4, 0x6a,
            0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16, 0x5f, 0x49, 0xb8, 0x00,
        ];
        for k in [zero, one, order8] {
            assert!(Recipient::parse(&encode("age", &k)).is_err());
            assert!(seal(b"x", &[Recipient(PublicKey::from(k))]).is_err());
        }
        let good = Identity::generate().expect("key").recipient().encode();
        assert!(Recipient::parse(&good).is_ok());
    }

    #[test]
    fn sealed_bytes_open_with_each_recipient_and_no_other() {
        let (a, b, c) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        for len in [0, 1, 100, CHUNK, CHUNK + 1, 3 * CHUNK + 7] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 31) as u8).collect();
            let file = seal(&plain, &[a.recipient(), b.recipient()]).unwrap();
            assert_eq!(open(&file, &a).unwrap(), plain);
            assert_eq!(open(&file, &b).unwrap(), plain);
            assert!(matches!(open(&file, &c), Err(SecretError::NoMatch)));
        }
    }

    #[test]
    fn a_changed_byte_is_refused() {
        let id = Identity::generate().unwrap();
        let file = seal(b"canary-value", &[id.recipient()]).unwrap();
        for i in 0..file.len() {
            let mut f = file.clone();
            f[i] ^= 1;
            assert!(open(&f, &id).is_err(), "byte {i} changed and still opened");
        }
    }

    #[test]
    fn keys_round_trip_as_age_writes_them() {
        let id = Identity::generate().unwrap();
        let text = format!("# created: now\n# public key: {}\n{}\n", id.recipient().encode(), id.encode());
        assert!(id.encode().starts_with("AGE-SECRET-KEY-1"));
        assert!(id.recipient().encode().starts_with("age1"));
        assert_eq!(Identity::parse(&text).unwrap().recipient(), id.recipient());
        assert_eq!(Recipient::parse(&id.recipient().encode()).unwrap(), id.recipient());
        assert!(Recipient::parse(&id.encode().to_lowercase()).is_err());
    }

    #[test]
    fn a_secret_moved_to_another_name_is_refused() {
        let plain = bind("db", b"pw");
        assert_eq!(unbind("db", &plain).unwrap(), b"pw");
        assert!(unbind("other", &plain).is_err());
        assert!(unbind("db", b"pw").is_err());
    }

    #[test]
    fn values_are_masked_across_pushes() {
        let mut m = Masker::new(&[b"s3cret-value".to_vec(), b"abc".to_vec()]);
        let mut out = m.push(b"user=ab");
        out.extend(m.push(b"c pass=s3cr"));
        out.extend(m.push(b"et-value done s3cret-v"));
        out.extend(m.finish());
        assert_eq!(out, b"user=abc pass=*** done s3cret-v");
        let mut m = Masker::new(&[]);
        assert_eq!(m.push(b"plain"), b"plain");
    }
}
