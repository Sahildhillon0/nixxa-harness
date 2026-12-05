//! `file://` URIs, as language servers name documents.

use std::path::{Path, PathBuf};

/// The URI of an absolute path: `/` separators, a `/` before a Windows drive, everything but
/// letters, digits and `-._~/:` percent-encoded as UTF-8.
pub(crate) fn from_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The path a `file://` URI names, or `None` for any other kind of URI or a bad escape.
pub(crate) fn to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let mut input = rest.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = (input.next()? as char).to_digit(16)?;
            let low = (input.next()? as char).to_digit(16)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    let text = String::from_utf8(bytes).ok()?;
    // `/C:/dir` is a Windows path.
    let drive = text.as_bytes();
    if drive.len() >= 3 && drive[0] == b'/' && drive[1].is_ascii_alphabetic() && drive[2] == b':' {
        return Some(PathBuf::from(&text[1..]));
    }
    Some(PathBuf::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_round_trips_with_spaces_and_non_ascii() {
        let path = Path::new("/work/my project/é🦀.rs");
        let uri = from_path(path);
        assert_eq!(uri, "file:///work/my%20project/%C3%A9%F0%9F%A6%80.rs");
        assert_eq!(to_path(&uri).as_deref(), Some(path));
    }

    #[test]
    fn other_schemes_and_bad_escapes_are_not_paths() {
        assert_eq!(to_path("https://example.com/a"), None);
        assert_eq!(to_path("file:///a%zz"), None);
        assert_eq!(to_path("file:///a%4"), None);
    }

    #[test]
    fn a_windows_drive_path_is_read_back() {
        assert_eq!(to_path("file:///C:/work/a.rs"), Some(PathBuf::from("C:/work/a.rs")));
    }
}
