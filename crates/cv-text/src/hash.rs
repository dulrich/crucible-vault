//! FNV-1a, the one definition of the stable (across runs, builds and platforms) hash the crates
//! persist: stage fingerprints, fold group ids, boilerplate line keys, shingles, image-description
//! hashes. Only the primitive is shared; each caller decides which bytes it feeds, in what order
//! and with what separators, and that preparation is part of its stored value.

const OFFSET_64: u64 = 0xcbf2_9ce4_8422_2325;
const PRIME_64: u64 = 0x0100_0000_01b3;

/// FNV-1a 64 of `bytes`, continuing from `state` ([`fnv1a64`] starts it).
#[must_use]
pub fn fnv1a64_extend(state: u64, bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(state, |h, &b| (h ^ u64::from(b)).wrapping_mul(PRIME_64))
}

/// FNV-1a 64 of `bytes`.
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_extend(OFFSET_64, bytes)
}

/// FNV-1a 32 over the UTF-16 code units of `s` (Crucible's `fnv1a` over JavaScript strings).
#[must_use]
pub fn fnv1a32_utf16(s: &str) -> u32 {
    s.encode_utf16().fold(0x811c_9dc5_u32, |h, u| {
        (h ^ u32::from(u)).wrapping_mul(0x0100_0193)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Published test vectors, so the primitive can never silently change.
    #[test]
    fn matches_the_published_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64_extend(fnv1a64(b"foo"), b"bar"), fnv1a64(b"foobar"));
        assert_eq!(fnv1a32_utf16("a"), 0xe40c_292c);
    }
}
