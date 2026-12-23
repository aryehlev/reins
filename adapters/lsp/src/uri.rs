//! `file:` URIs and the paths they mean. Servers write the same file in different ways (`%20`,
//! `%2B` or `+`, `c%3A` or `C:`), so paths are compared, never URIs. The rules of Windows are
//! switched by a flag and tested on every platform.

/// The URI of the absolute path `path`: everything but unreserved characters and `/` is encoded.
pub(crate) fn from_path(path: &str, windows: bool) -> String {
    let path = if windows {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    };
    // `//server/share` has its host already; `C:/x` lacks the slash of an empty one.
    let mut uri = String::from(match (windows, path.strip_prefix("//")) {
        (true, Some(_)) => "file:",
        _ if path.starts_with('/') => "file://",
        _ => "file:///",
    });
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The absolute path of a `file:` URI, with `/` as the separator; `None` for any other URI.
pub(crate) fn to_path(uri: &str, windows: bool) -> Option<String> {
    let rest = uri.get(..5).filter(|s| s.eq_ignore_ascii_case("file:"));
    let rest = decode(&uri[rest?.len()..])?;
    let path = match rest.strip_prefix("//") {
        // An empty host or this one; the path keeps its slash.
        Some(local) if local.starts_with('/') => local,
        Some(host) if host.starts_with("localhost/") => &host["localhost".len()..],
        Some(_) if windows => &rest,
        Some(_) => return None,
        None => &rest,
    };
    let drive = path.strip_prefix('/').filter(|path| has_drive(path));
    Some(match drive {
        Some(path) if windows => path[..1].to_ascii_uppercase() + &path[1..],
        _ => path.to_owned(),
    })
}

fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// `text` with its `%XX` decoded, `None` when that is not UTF-8.
fn decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let digits = tail.get(..2).filter(|_| first == b'%');
        let byte = digits
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        bytes.push(byte.unwrap_or(first));
        rest = if byte.is_some() { &tail[2..] } else { tail };
    }
    String::from_utf8(bytes).ok()
}

/// The path of `path` in the directory `root` (both absolute), or `None` when it is outside of it
/// or not in a plain form. Windows ignores letter case.
pub(crate) fn relative(root: &str, path: &str, windows: bool) -> Option<String> {
    let root = root.replace(if windows { '\\' } else { '/' }, "/");
    let root = root.trim_end_matches('/');
    let start = path.get(..root.len())?;
    let same = start == root || (windows && start.to_lowercase() == root.to_lowercase());
    let rest = path[root.len()..].strip_prefix('/').filter(|_| same)?;
    let plain = rest
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..");
    plain.then(|| rest.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_and_its_uri() {
        for (path, windows, uri) in [
            (
                "/a b/é+(x)#%.rs",
                false,
                "file:///a%20b/%C3%A9%2B%28x%29%23%25.rs",
            ),
            ("/plain/-._~", false, "file:///plain/-._~"),
            (r"C:\a b\x.rs", true, "file:///C%3A/a%20b/x.rs"),
            (r"\\server\share\x", true, "file://server/share/x"),
        ] {
            assert_eq!(from_path(path, windows), uri);
            assert_eq!(to_path(uri, windows).unwrap(), path.replace('\\', "/"));
        }
    }

    #[test]
    fn every_spelling_of_a_uri_is_the_same_path() {
        for uri in [
            "file:///a/x%20(1)+%C3%A9.py",
            "file:///a/x%20%281%29%2b%c3%a9.py",
            "file:///a/x (1)+é.py",
            "FILE:///a/x (1)+é.py",
            "file://localhost/a/x%20(1)+é.py",
            "file:/a/x%20(1)+é.py",
        ] {
            assert_eq!(
                to_path(uri, false).as_deref(),
                Some("/a/x (1)+é.py"),
                "{uri}"
            );
        }
        for uri in [
            "file:///c%3A/x/y.rs",
            "file:///C:/x/y.rs",
            "file:///c:/x/y.rs",
        ] {
            assert_eq!(to_path(uri, true).as_deref(), Some("C:/x/y.rs"), "{uri}");
        }
        assert_eq!(to_path("file:///c:/x", false).as_deref(), Some("/c:/x"));
        for uri in [
            "untitled:x",
            "jdt://contents/x",
            "file://host/x",
            "é",
            "file:///%FF",
        ] {
            assert_eq!(to_path(uri, false), None, "{uri}");
        }
    }

    #[test]
    fn a_path_outside_of_the_root_is_external() {
        for (path, relative_path) in [
            ("/w/a/b.rs", Some("a/b.rs")),
            ("/w", None),
            ("/w/", None),
            ("/wx/a", None),
            ("/w/../x", None),
            ("/w/a//b", None),
            ("/W/a", None),
            ("/é", None),
        ] {
            assert_eq!(
                relative("/w", path, false).as_deref(),
                relative_path,
                "{path}"
            );
        }
        assert_eq!(relative("/", "/a/b", false).as_deref(), Some("a/b"));
        let root = r"C:\Work\Repo";
        assert_eq!(
            relative(root, "C:/work/repo/A.rs", true).as_deref(),
            Some("A.rs")
        );
        assert_eq!(relative(root, "D:/work/repo/a.rs", true), None);
        assert_eq!(relative(root, "C:/work/repo/../a.rs", true), None);
    }
}
