//! What a request becomes on its way out, as REST Client and Visual Studio do it without
//! being asked: URLs percent-encoded and completed from `Host`, form and GraphQL bodies
//! written out, files included in bodies, Basic credentials encoded and Digest answered.

use std::path::Path;

use anyhow::{Context as _, Result};
use http_client::Url;

/// `url` with what can't go in a URL percent-encoded (spaces, non-ASCII, `"`, `<`, `{`…),
/// leaving what can and escapes already there (`%20`) alone, as `encodeurl` does.
pub fn encode_url(url: &str) -> String {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=".contains(&byte);
    encode(url, allowed)
}

/// `value` percent-encoded for a form body or query: only unreserved characters stay,
/// and escapes already there (`%20`) are left as they are.
pub fn encode_component(value: &str) -> String {
    encode(value, |byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
}

fn encode(text: &str, allowed: impl Fn(u8) -> bool) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    for (index, &byte) in bytes.iter().enumerate() {
        let escape = byte == b'%' && bytes.get(index + 1..index + 3).is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit));
        if allowed(byte) || escape {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A URL with no scheme made whole: `/path` with the `Host` header's host (`https` on
/// port 443, else `http`), `example.com/path` with `http://`.
pub fn complete_url(url: &str, headers: &[(String, String)]) -> String {
    if url.contains("://") {
        return url.to_string();
    }
    if url.starts_with('/') {
        let Some((_, host)) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("host")) else { return url.to_string() };
        let host = host.trim().trim_end_matches('/');
        let scheme = if host.ends_with(":443") { "https" } else { "http" };
        return format!("{scheme}://{host}{url}");
    }
    format!("http://{url}")
}

/// An `application/x-www-form-urlencoded` body from its lines (`a=1` then `&b=2`…):
/// joined without line breaks, each name and value substituted and then encoded, so a
/// value with `&`, spaces or accents arrives whole.
pub fn form_body(template: &str, substitute: &mut dyn FnMut(&str) -> String) -> String {
    let joined: String = template.lines().map(str::trim).collect();
    joined
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) => format!("{}={}", encode_component(&substitute(name)), encode_component(&substitute(value))),
            // `{{form}}` alone: a whole body from a variable, as it is.
            None => substitute(pair),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// A GraphQL body as REST Client writes it: the query, then (after a blank line) its
/// variables as JSON, sent as `{"query", "operationName", "variables"}`.
pub fn graphql_body(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let (query, variables) = match text.split_once("\n\n") {
        Some((query, rest)) => match serde_json::from_str::<serde_json::Value>(rest.trim()) {
            Ok(variables) if rest.trim_start().starts_with('{') => (query.trim().to_string(), Some(variables)),
            _ => (text.trim().to_string(), None),
        },
        None => (text.trim().to_string(), None),
    };
    let mut body = serde_json::Map::new();
    body.insert("query".into(), query.clone().into());
    if let Some(name) = operation_name(&query) {
        body.insert("operationName".into(), name.into());
    }
    if let Some(variables) = variables {
        body.insert("variables".into(), variables);
    }
    serde_json::Value::Object(body).to_string()
}

/// `GetUser` in `query GetUser($id: ID!) { … }`.
fn operation_name(query: &str) -> Option<String> {
    let mut words = query.split(|c: char| c.is_whitespace() || c == '(' || c == '{').filter(|w| !w.is_empty());
    let keyword = words.next()?;
    if !matches!(keyword, "query" | "mutation" | "subscription") {
        return None;
    }
    words.next().filter(|name| name.chars().all(|c| c.is_alphanumeric() || c == '_')).map(String::from)
}

/// A body with its file lines included: `< path` puts the file's bytes there, `<@ path`
/// (or `<@latin1 path`) its text with variables substituted; paths are relative to `dir`.
/// Multipart bodies get CRLF line breaks, as the format asks.
/// Returns the bytes to send and how to show them (a binary file as `< path (N bytes)`).
pub fn body_with_files(template: &str, dir: &Path, multipart: bool, substitute: &mut dyn FnMut(&str) -> String) -> Result<(Vec<u8>, String)> {
    let newline = if multipart { "\r\n" } else { "\n" };
    let (mut bytes, mut shown) = (Vec::new(), String::new());
    for (index, line) in template.lines().enumerate() {
        if index > 0 {
            bytes.extend_from_slice(newline.as_bytes());
            shown.push_str(newline);
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("<@") {
            // `<@latin1 path`: the encoding is the word right after `<@`.
            let (encoding, path) = match rest.chars().next() {
                Some(c) if !c.is_whitespace() => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
                _ => ("", rest),
            };
            let path = dir.join(path.trim());
            let raw = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let text = if encoding.eq_ignore_ascii_case("latin1") { raw.iter().map(|&b| b as char).collect() } else { String::from_utf8_lossy(&raw).into_owned() };
            let text = substitute(&text);
            bytes.extend_from_slice(text.as_bytes());
            shown.push_str(&text);
        } else if let Some(path) = trimmed.strip_prefix("< ") {
            let path_text = path.trim();
            let path = dir.join(path_text);
            let raw = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            match std::str::from_utf8(&raw) {
                Ok(text) if !raw.contains(&0) => shown.push_str(text),
                _ => shown.push_str(&format!("< {path_text} ({} bytes)", raw.len())),
            }
            bytes.extend_from_slice(&raw);
        } else {
            let text = substitute(line);
            let text = if multipart { text.trim_end_matches('\r').to_string() } else { text };
            bytes.extend_from_slice(text.as_bytes());
            shown.push_str(&text);
        }
    }
    Ok((bytes, shown))
}

/// `Basic user:password` (or REST Client's `Basic user password`) with the credentials
/// base64-encoded, as RFC 7617 asks. None when they already are: base64 has neither `:`
/// nor spaces, so an encoded value is never encoded twice.
pub fn encode_basic_auth(value: &str) -> Option<String> {
    use base64::Engine as _;
    let (scheme, credentials) = value.trim().split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let credentials = credentials.trim();
    let (user, password) = match credentials.split_once(':') {
        Some(pair) => pair,
        None => credentials.split_once(' ').map(|(user, password)| (user, password.trim_start()))?,
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    Some(format!("{scheme} {encoded}"))
}

/// The user and password of `Digest user password` (or `Digest user:password`): the
/// credentials to answer the server's challenge with. None for a header that already is
/// an answer (`Digest username="…", …`).
pub fn digest_credentials(value: &str) -> Option<(String, String)> {
    let (scheme, credentials) = value.trim().split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("digest") || credentials.contains("username=") {
        return None;
    }
    let credentials = credentials.trim();
    let (user, password) = credentials.split_once(' ').or_else(|| credentials.split_once(':'))?;
    Some((user.to_string(), password.trim_start().to_string()))
}

/// The `Authorization` answering a `WWW-Authenticate: Digest …` challenge (RFC 7616):
/// MD5, SHA-256 and their `-sess` forms, with `qop=auth` or none.
pub fn digest_answer(challenge: &str, method: &str, url: &Url, user: &str, password: &str, cnonce: &str) -> Option<String> {
    use md5::Digest as _;
    let (scheme, params) = challenge.trim().split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("digest") {
        return None;
    }
    let params = auth_params(params);
    let get = |key: &str| params.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
    let (realm, nonce) = (get("realm").unwrap_or_default(), get("nonce")?);
    let algorithm = get("algorithm").unwrap_or("MD5");
    let hash = |text: String| -> Option<String> {
        Some(match algorithm.to_ascii_uppercase().trim_end_matches("-SESS") {
            "MD5" => format!("{:x}", md5::Md5::digest(text.as_bytes())),
            "SHA-256" => format!("{:x}", sha2::Sha256::digest(text.as_bytes())),
            _ => return None,
        })
    };
    let mut ha1 = hash(format!("{user}:{realm}:{password}"))?;
    if algorithm.to_ascii_uppercase().ends_with("-SESS") {
        ha1 = hash(format!("{ha1}:{nonce}:{cnonce}"))?;
    }
    let uri = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let ha2 = hash(format!("{method}:{uri}"))?;
    let qop = get("qop").map(|q| q.split(',').map(str::trim).any(|q| q == "auth"));
    let mut answer = format!(r#"Digest username="{user}", realm="{realm}", nonce="{nonce}", uri="{uri}", algorithm={algorithm}"#);
    let response = if qop == Some(true) {
        answer.push_str(&format!(r#", qop=auth, nc=00000001, cnonce="{cnonce}""#));
        hash(format!("{ha1}:{nonce}:00000001:{cnonce}:auth:{ha2}"))?
    } else {
        hash(format!("{ha1}:{nonce}:{ha2}"))?
    };
    answer.push_str(&format!(r#", response="{response}""#));
    if let Some(opaque) = get("opaque") {
        answer.push_str(&format!(r#", opaque="{opaque}""#));
    }
    Some(answer)
}

/// `realm="a, b", nonce=x` as pairs, commas inside quotes kept.
fn auth_params(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut rest = text.trim();
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim().trim_start_matches(',').trim().to_string();
        let after = after.trim_start();
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"').unwrap_or(quoted.len());
            (quoted[..end].to_string(), quoted.get(end + 1..).unwrap_or_default())
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_string(), &after[end..])
        };
        pairs.push((key, value));
        rest = next.trim_start().trim_start_matches(',');
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_urls_and_form_values() {
        assert_eq!(encode_url("http://x/search?q=año nuevo&t=a%20b"), "http://x/search?q=a%C3%B1o%20nuevo&t=a%20b");
        assert_eq!(encode_url("http://x/a?b={c}|d"), "http://x/a?b=%7Bc%7D%7Cd");
        assert_eq!(encode_url("http://x/100%"), "http://x/100%25", "a lone % is encoded");
        assert_eq!(encode_component("a&b=c d+é"), "a%26b%3Dc%20d%2B%C3%A9");
        let mut identity = |text: &str| text.replace("{{name}}", "Ana & Bea");
        assert_eq!(form_body("user={{name}}\n&city=San José\n&ok=%20", &mut identity), "user=Ana%20%26%20Bea&city=San%20Jos%C3%A9&ok=%20");
        assert_eq!(form_body("{{whole}}", &mut |_| "a=1&b=2".into()), "a=1&b=2");
    }

    #[test]
    fn completes_urls() {
        let host = vec![("Host".to_string(), "api.test:8080".to_string())];
        assert_eq!(complete_url("/users?x=1", &host), "http://api.test:8080/users?x=1");
        assert_eq!(complete_url("/users", &[("host".into(), "api.test:443".into())]), "https://api.test:443/users");
        assert_eq!(complete_url("localhost:5000/x", &[]), "http://localhost:5000/x");
        assert_eq!(complete_url("https://a/b", &host), "https://a/b");
        assert_eq!(complete_url("/b", &[]), "/b", "nothing to complete it with");
    }

    #[test]
    fn writes_graphql_bodies() {
        let body: serde_json::Value = serde_json::from_str(&graphql_body("query GetUser($id: ID!) {\n  user(id: $id) { name }\n}\n\n{ \"id\": 7 }")).unwrap();
        assert_eq!(body, serde_json::json!({ "query": "query GetUser($id: ID!) {\n  user(id: $id) { name }\n}", "operationName": "GetUser", "variables": { "id": 7 } }));
        let body: serde_json::Value = serde_json::from_str(&graphql_body("{ me { id } }")).unwrap();
        assert_eq!(body, serde_json::json!({ "query": "{ me { id } }" }));
    }

    #[test]
    fn includes_files_in_bodies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hi {{name}}").unwrap();
        std::fs::write(dir.path().join("logo.png"), [0x89, b'P', 0, 1]).unwrap();
        let mut substitute = |text: &str| text.replace("{{name}}", "Ana");
        let (bytes, shown) = body_with_files("< ./note.txt", dir.path(), false, &mut substitute).unwrap();
        assert_eq!((bytes.as_slice(), shown.as_str()), (b"hi {{name}}".as_slice(), "hi {{name}}"), "`<` sends the file as it is");
        let (bytes, _) = body_with_files("<@ ./note.txt", dir.path(), false, &mut substitute).unwrap();
        assert_eq!(bytes, b"hi Ana");
        let template = "--b\nContent-Disposition: form-data; name=\"f\"; filename=\"logo.png\"\n\n< ./logo.png\n--b--";
        let (bytes, shown) = body_with_files(template, dir.path(), true, &mut substitute).unwrap();
        let mut expected = b"--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"logo.png\"\r\n\r\n".to_vec();
        expected.extend_from_slice(&[0x89, b'P', 0, 1]);
        expected.extend_from_slice(b"\r\n--b--");
        assert_eq!(bytes, expected);
        assert!(shown.contains("< ./logo.png (4 bytes)"), "{shown}");
        assert!(body_with_files("< ./missing.bin", dir.path(), false, &mut substitute).is_err());
    }

    #[test]
    fn encodes_plain_basic_credentials() {
        let encoded = "Basic dXNlcjpwYXNzd29yZA==";
        assert_eq!(encode_basic_auth("Basic user:password").as_deref(), Some(encoded));
        assert_eq!(encode_basic_auth("Basic user password").as_deref(), Some(encoded), "REST Client's form");
        assert_eq!(encode_basic_auth("basic user:password").as_deref(), Some("basic dXNlcjpwYXNzd29yZA=="));
        assert_eq!(encode_basic_auth("Basic user:pa:ss").as_deref(), Some("Basic dXNlcjpwYTpzcw=="), "split at the first colon");
        assert_eq!(encode_basic_auth(encoded), None, "already encoded");
        assert_eq!(encode_basic_auth("Bearer user:password"), None);
    }

    /// RFC 7616's example (section 3.9.1), with MD5 and SHA-256.
    #[test]
    fn answers_digest_challenges() {
        assert_eq!(digest_credentials("Digest Mufasa Circle of Life"), Some(("Mufasa".into(), "Circle of Life".into())));
        assert_eq!(digest_credentials(r#"Digest username="Mufasa", response="x""#), None);
        let url = Url::parse("http://www.example.org/dir/index.html").unwrap();
        let challenge = |algorithm: &str| format!(r#"Digest realm="http-auth@example.org", qop="auth, auth-int", algorithm={algorithm}, nonce="7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v", opaque="FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS""#);
        let cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ";
        let md5 = digest_answer(&challenge("MD5"), "GET", &url, "Mufasa", "Circle of Life", cnonce).unwrap();
        assert!(md5.contains(r#"response="8ca523f5e9506fed4657c9700eebdbec""#), "{md5}");
        assert!(md5.contains(r#"uri="/dir/index.html""#) && md5.contains("qop=auth, nc=00000001") && md5.contains(r#"opaque="FQhe"#), "{md5}");
        let sha = digest_answer(&challenge("SHA-256"), "GET", &url, "Mufasa", "Circle of Life", cnonce).unwrap();
        assert!(sha.contains(r#"response="753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1""#), "{sha}");
        assert_eq!(digest_answer("Basic realm=\"x\"", "GET", &url, "a", "b", cnonce), None);
    }
}
