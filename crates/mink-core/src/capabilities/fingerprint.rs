use sha2::{Digest, Sha256};

pub(crate) fn sha256_hex(input: &str) -> String {
    hex_lower(Sha256::digest(input.as_bytes()))
}

pub(crate) fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(bytes)
}
