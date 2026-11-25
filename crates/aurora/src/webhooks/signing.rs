//! Signing a delivery and checking the signature on the receiving side.
//!
//! The signature is `sha256=` and the hex HMAC-SHA256, keyed with the
//! webhook's secret, of the text `<timestamp>.<body>`: the value of
//! `X-Aurora-Timestamp`, a dot, then the raw request body. [`verify`] is the
//! check a receiver should make, written out so that `docs/webhooks.md` can
//! point at code that is tested.
//!
//! HMAC is written out here (RFC 2104) over `sha2`, which the server already
//! uses, so signing needs no further crate and has no failing path.

use aurora_store::webhooks::hex;
use sha2::{Digest, Sha256};

const BLOCK: usize = 64;

/// HMAC-SHA256 of `parts` joined, under `key`.
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn signature_bytes(secret: &str, timestamp: i64, body: &[u8]) -> [u8; 32] {
    hmac_sha256(
        secret.as_bytes(),
        &[timestamp.to_string().as_bytes(), b".", body],
    )
}

/// The value of the `X-Aurora-Signature` header.
pub fn sign(secret: &str, timestamp: i64, body: &[u8]) -> String {
    format!("sha256={}", hex(&signature_bytes(secret, timestamp, body)))
}

/// Why a delivery was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// The timestamp is not a number, or is further from `now` than allowed.
    Timestamp,
    /// The signature header is not `sha256=<hex>`.
    Malformed,
    /// The signature does not match the body and the secret.
    Signature,
}

/// What a receiver does with the headers of a delivery: checks that the
/// timestamp is within `tolerance_secs` of `now` (to refuse old requests that
/// someone recorded) and that the signature matches, comparing in constant
/// time. A receiver should also remember `X-Aurora-Delivery` ids it has
/// handled, because a delivery can arrive twice.
pub fn verify(
    secret: &str,
    timestamp_header: &str,
    signature_header: &str,
    body: &[u8],
    now: i64,
    tolerance_secs: i64,
) -> Result<(), Rejected> {
    let timestamp: i64 = timestamp_header
        .trim()
        .parse()
        .map_err(|_| Rejected::Timestamp)?;
    if (now - timestamp).abs() > tolerance_secs {
        return Err(Rejected::Timestamp);
    }
    let hex_part = signature_header
        .trim()
        .strip_prefix("sha256=")
        .ok_or(Rejected::Malformed)?;
    let given = decode_hex(hex_part).ok_or(Rejected::Malformed)?;
    let expected = signature_bytes(secret, timestamp, body);
    if given.len() == expected.len() && constant_time_eq(&given, &expected) {
        Ok(())
    } else {
        Err(Rejected::Signature)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = char::from(pair[0]).to_digit(16)?;
            let low = char::from(pair[1]).to_digit(16)?;
            u8::try_from(high * 16 + low).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_the_published_test_vectors() {
        // RFC 4231, test cases 1, 2 and 6 (a key longer than the block).
        let case = |key: &[u8], data: &[u8]| hex(&hmac_sha256(key, &[data]));
        assert_eq!(
            case(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            case(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            case(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // Parts are joined, not hashed one by one.
        assert_eq!(
            hex(&hmac_sha256(
                b"Jefe",
                &[b"what do ya ", b"want for nothing?"]
            )),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_signature_verifies_and_every_change_breaks_it() {
        let secret = "whsec_test";
        let body = br#"{"id":1}"#;
        let signature = sign(secret, 1_000, body);
        assert!(signature.starts_with("sha256="));
        assert_eq!(signature.len(), 7 + 64);
        assert_eq!(verify(secret, "1000", &signature, body, 1_000, 300), Ok(()));
        assert_eq!(verify(secret, "1000", &signature, body, 1_299, 300), Ok(()));
        assert_eq!(
            verify(secret, "1000", &signature, b"{\"id\":2}", 1_000, 300),
            Err(Rejected::Signature)
        );
        assert_eq!(
            verify("other", "1000", &signature, body, 1_000, 300),
            Err(Rejected::Signature)
        );
        assert_eq!(
            verify(secret, "1001", &signature, body, 1_001, 300),
            Err(Rejected::Signature),
            "the timestamp is part of what is signed"
        );
    }

    #[test]
    fn a_stale_or_odd_timestamp_and_a_malformed_signature_are_refused() {
        let secret = "s";
        let signature = sign(secret, 1_000, b"x");
        assert_eq!(
            verify(secret, "1000", &signature, b"x", 1_301, 300),
            Err(Rejected::Timestamp)
        );
        assert_eq!(
            verify(secret, "soon", &signature, b"x", 1_000, 300),
            Err(Rejected::Timestamp)
        );
        for bad in ["", "sha256=", "sha1=ab", "sha256=zz", "sha256=abc", "abcd"] {
            assert_eq!(
                verify(secret, "1000", bad, b"x", 1_000, 300),
                Err(Rejected::Malformed),
                "{bad:?}"
            );
        }
        assert_eq!(
            verify(secret, "1000", "sha256=abcd", b"x", 1_000, 300),
            Err(Rejected::Signature),
            "a short signature is a mismatch"
        );
    }
}
