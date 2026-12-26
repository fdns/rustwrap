use sha2::{Digest, Sha256};
use std::fmt::Write;

/// The lowercase SHA-256 hex digest of `data`, used to name persistent state
/// directories and detect accidental path hash collisions.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut output = String::with_capacity(64);
    for byte in digest {
        write!(&mut output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_known_sha256_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn matches_fixed_canonical_workspace_path_vector() {
        assert_eq!(
            sha256_hex(b"/home/alice/workspaces/rustwrap"),
            "cd027f0ab05df734a5e25d353e42915f45146b391da1cffeade2c62a30eb7b2e"
        );
    }

    #[test]
    fn output_is_lowercase_64_hex_characters() {
        let digest = sha256_hex(b"/home/alice/workspaces/rustwrap");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        );
    }
}
