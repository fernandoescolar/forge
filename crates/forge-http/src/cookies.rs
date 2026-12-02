//! The cookies responses set, sent back with later requests to the same site, as REST
//! Client does: a login that answers with a session cookie works for the next request.
//! Kept in memory for the session; `# @no-cookie-jar` leaves a request out.

use http_client::Url;

#[derive(Clone, Debug, PartialEq)]
struct Cookie {
    name: String,
    value: String,
    /// Lowercase, without a leading dot.
    domain: String,
    /// Sent to `domain` only, not its subdomains (no `Domain` attribute).
    host_only: bool,
    path: String,
    secure: bool,
    /// Unix time; `None` lasts the session.
    expires: Option<i64>,
}

#[derive(Debug, Default)]
pub struct Jar {
    cookies: Vec<Cookie>,
}

impl Jar {
    /// Keeps the cookie a `Set-Cookie` header of a response from `url` sets (or removes it,
    /// when it has expired).
    pub fn store(&mut self, url: &Url, set_cookie: &str, now: i64) {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else { return };
        let mut parts = set_cookie.split(';');
        let Some((name, value)) = parts.next().and_then(|pair| pair.split_once('=')) else { return };
        let mut cookie = Cookie {
            name: name.trim().to_string(),
            value: value.trim().trim_matches('"').to_string(),
            domain: host.clone(),
            host_only: true,
            path: default_path(url),
            secure: false,
            expires: None,
        };
        if cookie.name.is_empty() {
            return;
        }
        let mut max_age = None;
        for attribute in parts {
            let (key, value) = attribute.split_once('=').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((attribute.trim(), ""));
            match key.to_ascii_lowercase().as_str() {
                "domain" if !value.is_empty() => {
                    let domain = value.trim_start_matches('.').to_ascii_lowercase();
                    // A site can't set cookies for another one.
                    if !domain_matches(&host, &domain) {
                        return;
                    }
                    cookie.domain = domain;
                    cookie.host_only = false;
                }
                "path" if value.starts_with('/') => cookie.path = value.to_string(),
                "secure" => cookie.secure = true,
                "max-age" => max_age = value.parse::<i64>().ok(),
                "expires" => cookie.expires = parse_date(value),
                _ => {}
            }
        }
        if let Some(seconds) = max_age {
            cookie.expires = Some(now.saturating_add(seconds));
        }
        self.cookies.retain(|c| !(c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path));
        if cookie.expires.is_none_or(|expires| expires > now) {
            self.cookies.push(cookie);
        }
    }

    /// The `Cookie` header for a request to `url`, if any cookie goes there.
    pub fn header(&mut self, url: &Url, now: i64) -> Option<String> {
        self.cookies.retain(|c| c.expires.is_none_or(|expires| expires > now));
        let host = url.host_str()?.to_ascii_lowercase();
        let secure = url.scheme() == "https" || host == "localhost" || host == "127.0.0.1" || host == "[::1]";
        let path = url.path();
        let mut matching: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| if c.host_only { c.domain == host } else { domain_matches(&host, &c.domain) })
            .filter(|c| path_matches(path, &c.path))
            .filter(|c| !c.secure || secure)
            .collect();
        // Longer paths first, as browsers send them.
        matching.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        (!matching.is_empty()).then(|| matching.iter().map(|c| format!("{}={}", c.name, c.value)).collect::<Vec<_>>().join("; "))
    }

    pub fn clear(&mut self) {
        self.cookies.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }
}

/// `existing` (a request's own `Cookie` header) with the jar's cookies it doesn't name.
pub fn merge(existing: &str, from_jar: &str) -> String {
    let named: Vec<&str> = existing.split(';').filter_map(|pair| pair.split('=').next()).map(str::trim).collect();
    let mut out = existing.trim().trim_end_matches(';').to_string();
    for pair in from_jar.split("; ") {
        let name = pair.split('=').next().unwrap_or_default();
        if !named.contains(&name) {
            if !out.is_empty() {
                out.push_str("; ");
            }
            out.push_str(pair);
        }
    }
    out
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.'))
}

fn path_matches(request: &str, cookie: &str) -> bool {
    request == cookie || (request.starts_with(cookie) && (cookie.ends_with('/') || request[cookie.len()..].starts_with('/')))
}

/// The directory of `url`'s path (RFC 6265, 5.1.4).
fn default_path(url: &Url) -> String {
    let path = url.path();
    match path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(end) => path[..end].to_string(),
    }
}

/// `Wed, 21 Oct 2015 07:28:00 GMT`, or the older `Wed, 21-Oct-2015 07:28:00 GMT`.
fn parse_date(text: &str) -> Option<i64> {
    if let Ok(date) = chrono::DateTime::parse_from_rfc2822(text) {
        return Some(date.timestamp());
    }
    ["%a, %d-%b-%Y %H:%M:%S GMT", "%a, %d-%b-%y %H:%M:%S GMT", "%A, %d-%b-%y %H:%M:%S GMT"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(text, format).ok())
        .map(|date| date.and_utc().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn sends_cookies_back_where_they_belong() {
        let mut jar = Jar::default();
        jar.store(&url("http://api.test/auth/login"), "session=abc; Path=/; HttpOnly", 0);
        jar.store(&url("http://api.test/auth/login"), "step=2", 0);
        jar.store(&url("http://api.test/"), "wide=1; Domain=.api.test", 0);
        jar.store(&url("http://api.test/"), "evil=1; Domain=other.test", 0);
        jar.store(&url("https://api.test/"), "secret=s; Secure", 0);
        assert_eq!(jar.header(&url("http://api.test/me"), 1).as_deref(), Some("session=abc; wide=1"));
        assert_eq!(jar.header(&url("http://api.test/auth/again"), 1).as_deref(), Some("step=2; session=abc; wide=1"), "path /auth, from the login's URL");
        assert_eq!(jar.header(&url("http://v2.api.test/"), 1).as_deref(), Some("wide=1"), "only cookies with a Domain go to subdomains");
        assert_eq!(jar.header(&url("https://api.test/"), 1).as_deref(), Some("session=abc; wide=1; secret=s"));
        assert_eq!(jar.header(&url("http://other.test/"), 1), None);

        jar.store(&url("http://api.test/"), "session=new; Path=/", 2);
        assert_eq!(jar.header(&url("http://api.test/"), 3).as_deref(), Some("wide=1; session=new"), "replaced");
        jar.store(&url("http://api.test/"), "session=; Path=/; Max-Age=0", 4);
        jar.store(&url("http://api.test/"), "wide=; Domain=api.test; Expires=Thu, 01 Jan 1970 00:00:00 GMT", 4);
        assert_eq!(jar.header(&url("http://api.test/"), 5), None, "removed");
        jar.store(&url("http://api.test/"), "short=1; Max-Age=10", 100);
        assert!(jar.header(&url("http://api.test/"), 105).is_some() && jar.header(&url("http://api.test/"), 111).is_none(), "expires");
        assert_eq!(parse_date("Wed, 21-Oct-2015 07:28:00 GMT"), Some(1445412480));
    }

    #[test]
    fn merges_with_the_requests_own_cookies() {
        assert_eq!(merge("a=1", "a=2; b=3"), "a=1; b=3");
        assert_eq!(merge("", "b=3"), "b=3");
    }
}
