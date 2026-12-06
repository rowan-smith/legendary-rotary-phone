//! `file://` URI conversion. Paths are percent-encoded byte-wise so that
//! spaces and non-ASCII names round-trip.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use lsp_types::Uri;

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':')
}

/// Remove the Windows verbatim prefix that `fs::canonicalize` adds
/// (`\\?\C:\x` → `C:\x`, `\\?\UNC\server\share` → `\\server\share`).
pub(crate) fn strip_verbatim_prefix(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}").into();
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => path.into(),
    }
}

/// Convert an absolute path to a `file://` URI. Returns `None` for relative
/// paths or paths that are not valid Unicode on Windows.
pub fn path_to_uri(path: &Path) -> Option<Uri> {
    if !path.is_absolute() {
        return None;
    }
    let mut raw = strip_verbatim_prefix(path.to_str()?).replace('\\', "/");
    upper_drive(&mut raw, 0);
    Uri::from_str(&encode_file_uri(&raw)).ok()
}

/// Uppercase a drive letter at `at` (`c:` → `C:`).
fn upper_drive(path: &mut String, at: usize) {
    let bytes = path.as_bytes();
    if bytes.len() > at + 1 && bytes[at].is_ascii_alphabetic() && bytes[at + 1] == b':' {
        path[at..=at].make_ascii_uppercase();
    }
}

/// One spelling for a URI a server sent, so it can be compared with the
/// URIs sent to it: servers may lowercase a Windows drive letter
/// (rust-analyzer does, as VS Code expects) or percent-encode its colon.
/// Other URIs are returned unchanged.
pub fn normalize_uri(uri: Uri) -> Uri {
    let text = uri.as_str();
    let Some(rest) = text.strip_prefix("file:///") else {
        return uri;
    };
    let bytes = rest.as_bytes();
    let letter = match bytes.first() {
        Some(b) if b.is_ascii_alphabetic() => b.to_ascii_uppercase() as char,
        _ => return uri,
    };
    let tail = if bytes.get(1) == Some(&b':') {
        &rest[2..]
    } else if rest.len() >= 4 && rest[1..4].eq_ignore_ascii_case("%3A") {
        &rest[4..]
    } else {
        return uri;
    };
    if !(tail.is_empty() || tail.starts_with('/')) {
        return uri;
    }
    Uri::from_str(&format!("file:///{letter}:{tail}")).unwrap_or(uri)
}

/// Build a `file:` URI from a `/`-separated absolute path string.
fn encode_file_uri(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len() + 8);
    if let Some(unc) = raw.strip_prefix("//") {
        // UNC path: file://server/share/...
        encoded.push_str("file://");
        encode_into(&mut encoded, unc);
        return encoded;
    }
    encoded.push_str("file://");
    if !raw.starts_with('/') {
        // Windows drive path: file:///C:/...
        encoded.push('/');
    }
    encode_into(&mut encoded, raw);
    encoded
}

fn encode_into(encoded: &mut String, raw: &str) {
    for byte in raw.bytes() {
        if is_unreserved(byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
}

/// Convert a `file://` URI back to a path. Returns `None` for other schemes
/// or malformed percent-encoding.
pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let rest = uri.as_str().strip_prefix("file://")?;
    let rest = rest.split(['?', '#']).next()?;
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let mut path = String::from_utf8(decoded).ok()?;
    // "/C:/x" -> "C:/x" on Windows-style URIs.
    if path.len() >= 3 && path.as_bytes()[0] == b'/' && path.as_bytes()[2] == b':' {
        path.remove(0);
        upper_drive(&mut path, 0);
    }
    Some(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn round_trips_unusual_paths() {
        let path = Path::new("/tmp/my project/é 😀/main#1.rs");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(
            uri.as_str(),
            "file:///tmp/my%20project/%C3%A9%20%F0%9F%98%80/main%231.rs"
        );
        assert_eq!(uri_to_path(&uri).unwrap(), path);
    }

    #[test]
    fn encodes_drive_and_unc_paths() {
        assert_eq!(
            encode_file_uri("C:/work/my file.rs"),
            "file:///C:/work/my%20file.rs"
        );
        assert_eq!(encode_file_uri("//srv/share/a.rs"), "file://srv/share/a.rs");
        assert_eq!(encode_file_uri("/home/a.rs"), "file:///home/a.rs");
        let uri = Uri::from_str(&encode_file_uri("C:/work/a.rs")).unwrap();
        assert_eq!(uri_to_path(&uri).unwrap(), PathBuf::from("C:/work/a.rs"));
    }

    #[test]
    fn drive_letters_have_one_spelling() {
        // rust-analyzer lowercases the drive; others encode the colon.
        for sent in [
            "file:///c:/work/a.rs",
            "file:///C:/work/a.rs",
            "file:///c%3A/work/a.rs",
            "file:///C%3a/work/a.rs",
        ] {
            let uri = normalize_uri(Uri::from_str(sent).unwrap());
            assert_eq!(uri.as_str(), "file:///C:/work/a.rs", "{sent}");
            assert_eq!(uri_to_path(&uri).unwrap(), PathBuf::from("C:/work/a.rs"));
        }
        let lower = Uri::from_str("file:///c:/work/a.rs").unwrap();
        assert_eq!(uri_to_path(&lower).unwrap(), PathBuf::from("C:/work/a.rs"));
        let mut drive = "c:/work/a.rs".to_owned();
        upper_drive(&mut drive, 0);
        assert_eq!(encode_file_uri(&drive), "file:///C:/work/a.rs");
        // Unix paths, UNC and other schemes are left alone.
        for other in [
            "file:///home/a.rs",
            "file:///ab/c.rs",
            "file://srv/share/a.rs",
            "https://example.com/c:/x",
        ] {
            let uri = Uri::from_str(other).unwrap();
            assert_eq!(normalize_uri(uri.clone()), uri, "{other}");
        }
    }

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\work\a.rs"), r"C:\work\a.rs");
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\srv\share\a.rs"),
            r"\\srv\share\a.rs"
        );
        assert_eq!(strip_verbatim_prefix("/home/a.rs"), "/home/a.rs");
        assert_eq!(
            strip_verbatim_prefix(r"\\?\Volume{x}\a"),
            r"\\?\Volume{x}\a"
        );
    }

    #[test]
    fn rejects_relative_paths_and_other_schemes() {
        assert!(path_to_uri(Path::new("relative/x.rs")).is_none());
        let uri = Uri::from_str("https://example.com/a").unwrap();
        assert!(uri_to_path(&uri).is_none());
    }
}
