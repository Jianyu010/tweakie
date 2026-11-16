//! Small URL helpers shared by the PDF and web readers (#229, #230).
//!
//! These do not parse or resolve URLs; they answer only the questions a locator needs: is this
//! an HTTP(S) URL, does its path end in a given extension, and what local path does a `file://`
//! URL name. A malformed escape, a non-`file` scheme or a non-local host is `None`, never a
//! guess.

use std::path::{Path, PathBuf};

/// Whether `url` uses `http://` or `https://`.
pub(crate) fn is_http_url(url: &str) -> bool {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Whether the URL's path (before any query or fragment) ends with `.extension`, ignoring case.
pub(crate) fn url_ends_with_extension(url: &str, extension: &str) -> bool {
    let url = url.trim();
    let extension = extension.trim_start_matches('.');
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.len() > extension.len() + 1
        && path.as_bytes()[path.len() - extension.len() - 1] == b'.'
        && path[path.len() - extension.len()..].eq_ignore_ascii_case(extension)
}

/// Convert a `file://` URL to a local path. A query or fragment is not part of the path, so it
/// is removed before percent-decoding (a literal `#` or `?` in a name is encoded). Only an empty
/// or `localhost` host is local; any other host is refused rather than resolved against the
/// daemon's working directory. On Windows a leading slash before a drive letter is removed.
pub(crate) fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.trim().strip_prefix("file://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let path = match rest.strip_prefix('/') {
        Some(path) => format!("/{path}"),
        None => {
            let (host, path) = rest.split_once('/')?;
            if !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            format!("/{path}")
        }
    };
    let path = percent_decode(&path)?;
    #[cfg(windows)]
    let path = if path.starts_with('/')
        && path.as_bytes().get(2) == Some(&b':')
        && path.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
    {
        path[1..].to_owned()
    } else {
        path
    };
    #[cfg(not(windows))]
    let path = match path.strip_prefix("//") {
        // POSIX leaves a leading `//` implementation-defined; treat it as the single-slash path
        // it almost always means, so a four-slash URL cannot smuggle a UNC path on another OS.
        Some(rest) => format!("/{rest}"),
        None => path,
    };
    let path = PathBuf::from(path);
    // `file:////server/...`, `file://localhost//server/...`, `\/`/`/\` and an encoded `%5C` are
    // all UNC or device-namespace paths once `Path` parses them; a string prefix check misses
    // them, so ask the Windows parser.
    if is_unc_path(&path) {
        return None;
    }
    (path.is_absolute() && !path.as_os_str().is_empty()).then_some(path)
}

/// Whether Windows parses the path as a UNC, device-namespace or catch-all verbatim location. A
/// string prefix check is not enough: `\/`, `/\` and an encoded `%5C` are all UNC introducers to
/// `Path`. `VerbatimDisk` (`\\?\C:`) is a legitimate local drive and stays allowed; `Verbatim`
/// (`\\?\GLOBALROOT\...`) points into the device namespace and is refused.
#[cfg(windows)]
fn is_unc_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                Prefix::UNC(..)
                    | Prefix::VerbatimUNC(..)
                    | Prefix::DeviceNS(..)
                    | Prefix::Verbatim(..)
            )
    )
}

#[cfg(not(windows))]
fn is_unc_path(_: &Path) -> bool {
    false
}

fn percent_decode(value: &str) -> Option<String> {
    if value.len() > 8 * 1024 {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            out.push(hex(high)? << 4 | hex(low)?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_urls_are_recognized() {
        assert!(is_http_url("https://example.test/a"));
        assert!(is_http_url("HTTP://example.test/a"));
        assert!(!is_http_url("file:///tmp/a"));
        assert!(!is_http_url("javascript:alert(1)"));
    }

    #[test]
    fn extensions_ignore_case_query_and_fragment() {
        assert!(url_ends_with_extension("https://example.test/A.PDF", "pdf"));
        assert!(url_ends_with_extension(
            "https://example.test/a.html#top",
            "html"
        ));
        assert!(url_ends_with_extension(
            "https://example.test/a.html?x=1",
            "html"
        ));
        assert!(!url_ends_with_extension(
            "https://example.test/a.html?x=.pdf",
            "pdf"
        ));
        assert!(!url_ends_with_extension("https://example.test/pdf", "pdf"));
    }

    #[test]
    fn file_urls_are_absolute_local_and_bounded() {
        // A `file://` path must be absolute for the host platform.
        let base = if cfg!(windows) {
            "file:///C:/tmp"
        } else {
            "file:///tmp"
        };
        assert!(file_url_path(&format!("{base}/a%20b.pdf")).is_some());
        assert!(file_url_path(&format!("{base}/a%ZZ.pdf")).is_none());
        assert!(file_url_path(&format!("{base}/a.pdf#page=2")).is_some());
        assert!(file_url_path(&format!("{base}/a.pdf?download=1")).is_some());
        assert!(file_url_path(&format!("file://localhost{}", &base[7..])).is_some());
        assert!(file_url_path("file://host/share/a.pdf").is_none());
        assert!(file_url_path("http://example.test/a.pdf").is_none());
    }

    #[test]
    fn a_double_slash_file_url_cannot_become_a_unc_path() {
        #[cfg(windows)]
        {
            assert!(file_url_path("file:////server/share/a.pdf").is_none());
            assert!(file_url_path("file://localhost//server/share/a.pdf").is_none());
            assert!(file_url_path("file:///%2Fserver/share/a.pdf").is_none());
            // A single literal backslash after the scheme, an encoded `\\`, and the device
            // namespace are UNC/device introducers to `Path` even though the string does not
            // start with `//`.
            assert!(file_url_path("file:///\\server/share/a.pdf").is_none());
            assert!(file_url_path("file:///\\/server/share/a.pdf").is_none());
            assert!(file_url_path("file:///%5C%5Cserver/share/a.pdf").is_none());
            assert!(file_url_path("file:///%5C%3F%5CGLOBALROOT%5CDevice%5Cx.pdf").is_none());
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                file_url_path("file:////server/share/a.pdf"),
                Some(PathBuf::from("/server/share/a.pdf"))
            );
            assert_eq!(
                file_url_path("file://localhost//server/share/a.pdf"),
                Some(PathBuf::from("/server/share/a.pdf"))
            );
        }
    }
}
