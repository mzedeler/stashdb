/// What a request path refers to. `/foo` is an object, `/foo/` is a collection, and the
/// two are independent of each other.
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

/// The collection that an object is an immediate child of.
pub fn collection_of(path: &str) -> &str {
    path.rfind('/').map_or("", |slash| &path[..=slash])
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
    fn urls_never_start_with_two_slashes() {
        assert_eq!(to_url("/a//b"), "/a//b");
        assert_eq!(to_url("//a"), "/.//a");
    }

    #[test]
    fn unusual_paths_are_left_alone() {
        for path in ["/100%", "/%", "/%zz", "/%+1", "/a//b", "/%C3%A6", "/%25"] {
            assert_eq!(Target::from_path(path), object(path));
        }
    }
}
