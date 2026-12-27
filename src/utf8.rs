//! UTF-8 handling of byte-limited text.

/// Removes the start of a UTF-8 character that a cut left at the end of `bytes`; invalid
/// bytes elsewhere are kept for lossy decoding.
pub(crate) fn drop_cut_character(bytes: &mut Vec<u8>) {
    let tail = bytes
        .utf8_chunks()
        .last()
        .map_or(&[][..], |chunk| chunk.invalid());
    if std::str::from_utf8(tail).is_err_and(|error| error.error_len().is_none()) {
        let length = bytes.len() - tail.len();
        bytes.truncate(length);
    }
}
