use sha2::{Digest, Sha256};

pub fn content_revision(content: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(content.as_ref()))
}

/// Shorten display text without corrupting multibyte UTF-8 characters.
pub fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[Output shortened]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sha256_matches_existing_wire_format() {
        assert_eq!(
            content_revision("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    #[test]
    fn clipping_preserves_unicode() {
        assert_eq!(clip_utf8("a😀b", 4), "a\n[Output shortened]");
        assert_eq!(clip_utf8("😀", 0), "\n[Output shortened]");
        assert_eq!(clip_utf8("😀", 4), "😀");
    }
}
