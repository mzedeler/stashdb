/// What a request path refers to. `/foo` is an object, and `/foo/` is a collection. There is never
/// both, see `src/store.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Object(String),
    Collection(String),
}

impl Target {
    pub fn from_path(path: &str) -> Self {
        let path = normalize(path);
        if path.ends_with('/') {
            Target::Collection(path)
        } else {
            Target::Object(path)
        }
    }
}

/// The collection that an object or another collection is an immediate child of.
pub fn collection_of(path: &str) -> &str {
    let path = path.strip_suffix('/').unwrap_or(path);
    path.rfind('/').map_or("", |slash| &path[..=slash])
}

/// All collections that a path is in, from the inside to the outside, except for the root.
pub fn collections_above(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(collection_of(path)), |path| Some(collection_of(path)))
        .take_while(|collection| !matches!(*collection, "" | "/"))
}

/// Writes a path as a URL that leads to it. A URL that starts with `//` would name a
/// different host instead (RFC 3986, 4.2).
pub fn to_url(path: &str) -> String {
    if path.starts_with("//") {
        format!("/.{path}")
    } else {
        path.to_owned()
    }
}

/// Writes a name so that it can be part of a query.
pub fn encode(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Reads a name in a query. The result is spelled like the names in the store.
pub fn decode(encoded: &str) -> String {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let [first, after @ ..] = rest {
        let escaped = match rest {
            [b'%', digits @ ..] => digits
                .get(..2)
                .filter(|digits| digits.iter().all(u8::is_ascii_hexdigit))
                .and_then(|digits| str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 16).ok()),
            _ => None,
        };
        decoded.push(escaped.unwrap_or(*first));
        rest = if escaped.is_some() { &rest[3..] } else { after };
    }
    normalize(&String::from_utf8_lossy(&decoded))
}

/// Gives equivalent spellings of a path the same name, because clients differ in what
/// they percent-encode: `/%7euser` and `/~user` are the same path (RFC 3986, 6.2.2).
/// Escapes that make a difference, such as `%2F`, are kept. The result is plain ASCII, so
/// it can be used in headers.
fn normalize(path: &str) -> String {
    let mut result = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(start) = rest.find('%') {
        result.push_str(&rest[..start]);
        rest = &rest[start..];
        let escaped = rest
            .get(1..3)
            .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match escaped {
            Some(byte) if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) => {
                result.push(char::from(byte));
                rest = &rest[3..];
            }
            Some(byte) => {
                result.push_str(&format!("%{byte:02X}"));
                rest = &rest[3..];
            }
            None => {
                result.push('%');
                rest = &rest[1..];
            }
        }
    }
    result.push_str(rest);
    if result.is_ascii() {
        return result;
    }
    let mut ascii = String::with_capacity(result.len());
    for byte in result.bytes() {
        if byte.is_ascii() {
            ascii.push(char::from(byte));
        } else {
            ascii.push_str(&format!("%{byte:02X}"));
        }
    }
    ascii
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(path: &str) -> Target {
        Target::Object(path.to_owned())
    }

    fn collection(path: &str) -> Target {
        Target::Collection(path.to_owned())
    }

    #[test]
    fn a_trailing_slash_means_collection() {
        assert_eq!(Target::from_path("/"), collection("/"));
        assert_eq!(Target::from_path("/foo/"), collection("/foo/"));
        assert_eq!(Target::from_path("/a/b/"), collection("/a/b/"));
    }

    #[test]
    fn anything_else_is_an_object() {
        assert_eq!(Target::from_path("/foo"), object("/foo"));
        assert_eq!(Target::from_path("/a/b"), object("/a/b"));
    }

    #[test]
    fn an_encoded_slash_is_part_of_the_name() {
        assert_eq!(Target::from_path("/foo%2F"), object("/foo%2F"));
        assert_eq!(Target::from_path("/foo%2f"), object("/foo%2F"));
    }

    #[test]
    fn needless_escapes_make_no_difference() {
        assert_eq!(Target::from_path("/%7Euser/%61"), object("/~user/a"));
    }

    #[test]
    fn letters_outside_ascii_are_escaped() {
        assert_eq!(Target::from_path("/æ"), object("/%C3%A6"));
    }

    #[test]
    fn objects_belong_to_the_nearest_collection() {
        assert_eq!(collection_of("/a"), "/");
        assert_eq!(collection_of("/a/b"), "/a/");
        assert_eq!(collection_of("/a//b"), "/a//");
    }

    #[test]
    fn collections_are_in_collections() {
        let above = |path| collections_above(path).collect::<Vec<_>>();
        assert_eq!(above("/a/b/c"), ["/a/b/", "/a/"]);
        assert_eq!(above("/a/b/"), ["/a/"]);
        assert_eq!(above("/a//b"), ["/a//", "/a/"]);
        assert_eq!(above("//b"), ["//"]);
        for path in ["/a", "/a/", "/", "a", ""] {
            assert!(above(path).is_empty(), "{path}");
        }
    }

    #[test]
    fn urls_never_start_with_two_slashes() {
        assert_eq!(to_url("/a//b"), "/a//b");
        assert_eq!(to_url("//a"), "/.//a");
    }

    #[test]
    fn names_survive_being_in_a_query() {
        for name in ["a", "a&b=c+d#e", "100%", "a%2Fb", "%C3%A6", "~-._", "%25"] {
            assert_eq!(decode(&encode(name)), name);
        }
        assert_eq!(decode("æ"), "%C3%A6");
        assert_eq!(decode("%zz%"), "%zz%");
    }

    #[test]
    fn unusual_paths_are_left_alone() {
        for path in ["/100%", "/%", "/%zz", "/%+1", "/a//b", "/%C3%A6", "/%25"] {
            assert_eq!(Target::from_path(path), object(path));
        }
    }
}
