//! GitHub's `X-Hub-Signature-256`: `sha256=` and the hex HMAC-SHA256 of the raw
//! request body, keyed with the webhook secret. HMAC (RFC 2104) is written out
//! over `sha2` so no further crate is needed.

use sha2::{Digest, Sha256};

const BLOCK: usize = 64;

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The header value GitHub sends for `body` under `secret`.
pub fn sign(secret: &str, body: &[u8]) -> String {
    format!("sha256={}", hex(&hmac_sha256(secret.as_bytes(), body)))
}

/// Whether `header` is the signature of `body` under `secret`. The comparison
/// takes the same time wherever the values differ.
pub fn verify(secret: &str, header: &str, body: &[u8]) -> bool {
    let expected = sign(secret, body);
    let given = header.trim();
    if given.len() != expected.len() {
        return false;
    }
    given
        .bytes()
        .zip(expected.bytes())
        .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_rfc_4231_vector() {
        // Test case 2 of RFC 4231: key "Jefe".
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn accepts_only_the_right_signature() {
        // The example from GitHub's documentation.
        let header = sign("It's a Secret to Everybody", b"Hello, World!");
        assert_eq!(
            header,
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17"
        );
        assert!(verify(
            "It's a Secret to Everybody",
            &header,
            b"Hello, World!"
        ));
        assert!(!verify("another secret", &header, b"Hello, World!"));
        assert!(!verify(
            "It's a Secret to Everybody",
            &header,
            b"Hello, World?"
        ));
        assert!(!verify("It's a Secret to Everybody", "", b"Hello, World!"));
        assert!(!verify(
            "It's a Secret to Everybody",
            "sha256=",
            b"Hello, World!"
        ));
        assert!(!verify(
            "It's a Secret to Everybody",
            "sha1=abc",
            b"Hello, World!"
        ));
    }
}
