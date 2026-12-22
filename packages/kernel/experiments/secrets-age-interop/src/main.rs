//! E952: each way, for payloads of 0 B to 200 KiB (four STREAM chunks):
//! ikam seals to an age recipient and the age crate opens it, then the age
//! crate encrypts to ikam's recipient and ikam opens it. Prints one line per
//! case and exits non-zero on any mismatch.
//!   cargo run --release
use std::io::{Read, Write};
use std::str::FromStr;

use ikam_kernel::secret::{self, Identity};

fn main() {
    let mut bad = 0;
    for len in [0usize, 1, 37, 65_535, 65_536, 65_537, 200_000] {
        let plain: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
        // ikam -> age
        let age_id = age::x25519::Identity::generate();
        let to = secret::Recipient::parse(&age_id.to_public().to_string()).expect("age1 recipient");
        let sealed = secret::seal(&plain, &[to]).expect("seal");
        let d = age::Decryptor::new(&sealed[..]).expect("age reads ikam's header");
        let mut got = Vec::new();
        d.decrypt(std::iter::once(&age_id as &dyn age::Identity))
            .expect("age opens ikam's file")
            .read_to_end(&mut got)
            .expect("payload");
        let a = got == plain;
        // age -> ikam
        let ours = Identity::generate().expect("identity");
        let r = age::x25519::Recipient::from_str(&ours.recipient().encode()).expect("ikam's recipient");
        let e = age::Encryptor::with_recipients(std::iter::once(&r as &dyn age::Recipient)).expect("recipients");
        let mut file = Vec::new();
        let mut w = e.wrap_output(&mut file).expect("writer");
        w.write_all(&plain).expect("write");
        w.finish().expect("finish");
        let b = secret::open(&file, &ours).map(|p| p == plain).unwrap_or(false);
        // keys as text both ways
        let k = age::x25519::Identity::from_str(&ours.encode()).is_ok();
        println!("{{\"bytes\": {len}, \"ikam_to_age\": {a}, \"age_to_ikam\": {b}, \"identity_text\": {k}}}");
        bad += usize::from(!(a && b && k));
    }
    std::process::exit(i32::from(bad > 0));
}
