use std::fmt;
use std::str::FromStr;

use crate::Error;

/// The tag of a blob encoding: content's id is `Id::of` the tag and its bytes.
pub(crate) const CONTENT_TAG: u8 = b'B';

thread_local! {
    /// The buffer `with_written` writes into, kept between calls.
    static WRITTEN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Write content into this thread's kept buffer after the blob tag, and
/// call `f` with its id and its bytes (E674): one pass to encode, none to
/// copy it for hashing, and no allocation once the buffer has grown.
pub(crate) fn with_written<T>(write: impl FnOnce(&mut Vec<u8>), f: impl FnOnce(Id, &[u8]) -> T) -> T {
    // Taken out while in use, so a nested call gets a buffer of its own.
    let mut buf = WRITTEN.with(|b| std::mem::take(&mut *b.borrow_mut()));
    buf.clear();
    buf.push(CONTENT_TAG);
    write(&mut buf);
    let out = f(Id::of(&buf), &buf[1..]);
    // A buffer grown past 16 MiB is let go rather than kept.
    if buf.capacity() <= 16 << 20 {
        WRITTEN.with(|b| *b.borrow_mut() = buf);
    }
    out
}

/// Content identity: BLAKE3 of an object's canonical encoding. No fallbacks.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id([u8; 32]);

impl Id {
    pub fn of(encoded: &[u8]) -> Id {
        Id(*blake3::hash(encoded).as_bytes())
    }

    /// Identity of file content: the id of its blob encoding (`"B" ++ bytes`).
    /// Every verified read computes it. Up to `CONTIGUOUS` bytes it hashes one
    /// copied buffer: fed in two parts, BLAKE3 takes its first 1 KiB chunk
    /// byte-wise and hashes small contents about 2x slower (E071, measured
    /// at 5–16 KiB); beyond that the copy costs more than it saves.
    pub fn of_content(bytes: &[u8]) -> Id {
        const CONTIGUOUS: usize = 256 << 10;
        if bytes.len() <= CONTIGUOUS {
            let mut buf = Vec::with_capacity(bytes.len() + 1);
            buf.push(CONTENT_TAG);
            buf.extend_from_slice(bytes);
            return Id(*blake3::hash(&buf).as_bytes());
        }
        let mut h = blake3::Hasher::new();
        h.update(&[CONTENT_TAG]);
        h.update(bytes);
        Id(*h.finalize().as_bytes())
    }

    /// `of_content` of the bytes `write` appends (E674), hashed where they
    /// are written: for a caller that would encode a value only to hash it.
    pub fn of_content_written(write: impl FnOnce(&mut Vec<u8>)) -> Id {
        with_written(write, |id, _| id)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Id {
        Id(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The id as 64 lowercase hex characters: written straight into one
    /// string (E672), where a formatted string per byte cost about 1.5 us
    /// on every step ref name and file path.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 15) as usize] as char);
        }
        s
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Id({})", &self.to_hex()[..12])
    }
}

impl FromStr for Id {
    type Err = Error;

    fn from_str(s: &str) -> Result<Id, Error> {
        let bad = || Error::Decode("id must be 64 lowercase hex chars");
        if s.len() != 64
            || !s
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(bad());
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
        }
        Ok(Id(out))
    }
}

#[cfg(test)]
mod tests {
    use super::Id;

    /// Hex is two lowercase digits a byte, and reads back as the same id.
    #[test]
    fn hex_reads_back() {
        let id = Id::of(b"hex");
        let want: String = id.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(id.to_hex(), want);
        assert_eq!(id.to_string().parse::<Id>().unwrap(), id);
        assert_eq!(Id::from_bytes([0xff; 32]).to_hex(), "f".repeat(64));
    }

    /// Both hashing paths give the id of the blob encoding.
    #[test]
    fn content_id_is_the_blob_id_at_every_size() {
        for n in [0, 1, 1023, 1024, 5000, 256 << 10, (256 << 10) + 1, 300_000] {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 31 % 251) as u8).collect();
            assert_eq!(
                Id::of_content(&bytes),
                Id::of(&[&b"B"[..], &bytes].concat()),
                "{n}"
            );
        }
    }
}
