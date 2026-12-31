// Where a request comes from: another website, and the name it used for this server
//
// Moonraker's checks of the Origin, Sec-Fetch-Site and Host headers (its
// ConnInfo and Authorization, as of c390c46). A page on another website can
// send requests from a browser on this network, and with a DNS name of its own
// that leads here it can read the answers too.

use super::*;

/// Whether a page of this server sent the request, or no page did
pub fn is_same_origin(req: &HttpRequest) -> bool {
    if let Some(site) = req.header("Sec-Fetch-Site") {
        return matches!(site.as_str(), "same-origin" | "none");
    }
    match request_origin(req) {
        None => true,
        Some(origin) => netloc(&origin).eq_ignore_ascii_case(&req.header("Host").unwrap_or_default()),
    }
}

pub fn request_origin(req: &HttpRequest) -> Option<String> {
    req.header("Origin").or_else(|| req.header("Sec-Websocket-Origin"))
}

/// The host and port of a URL, urlsplit(url).netloc
fn netloc(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or("");
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// The scheme, host and port of a URL that a redirect may lead to
pub fn redirect_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let named = netloc(url);
    let plain = matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() && !named.contains('@');
    // a browser reads a backslash as a slash, so the two would name different hosts
    (plain && !url.contains(['\\', '\r', '\n', '\t'])).then(|| format!("{}://{}", parsed.scheme(), named))
}

/// A Host header without its port, in lower case
fn host_name(host: &str) -> String {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    name.trim_end_matches('.').to_lowercase()
}

/// A name no website can have: an address, a name without a domain, or one in
/// a domain kept for local networks
fn is_local_name(name: &str) -> bool {
    let address = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')).unwrap_or(name);
    address.parse::<IpAddr>().is_ok()
        || !name.contains(['.', ':'])
        || [".local", ".internal", ".home.arpa"].iter().any(|d| name.ends_with(d))
}

impl Authorization {
    pub(super) fn matches_site(site: &str, patterns: &[Regex]) -> bool {
        patterns.iter().any(|re| re.find(site).is_some_and(|m| m.as_str().eq_ignore_ascii_case(site)))
    }

    /// Refuses a Host that allowed_hosts leaves out, for every request
    pub(super) fn check_allowed_host(&self, req: &HttpRequest) -> Result<(), HttpError> {
        if self.allowed_hosts.is_empty() || Self::matches_site(&req.header("Host").unwrap_or_default(), &self.allowed_hosts) {
            return Ok(());
        }
        Err(HttpError::with_reason(403, "Host is forbidden"))
    }

    /// Without allowed_hosts, a client is trusted for its address only when the
    /// name it used can't be a website's
    pub(super) fn check_trusted_host(&self, req: &HttpRequest) -> Result<(), HttpError> {
        let Some(host) = req.header("Host").filter(|_| self.allowed_hosts.is_empty()) else {
            return Ok(());
        };
        let name = host_name(&host);
        // the patterns seldom name a port, and the port says nothing about the name
        let sites = [format!("{}://{}", req.protocol, host), format!("{}://{}", req.protocol, name)];
        if is_local_name(&name)
            || name == crate::utils::hostname().to_lowercase()
            || self.trusted_domains.contains(&name)
            || sites.iter().any(|s| Self::matches_site(s, &self.cors_domains))
        {
            return Ok(());
        }
        if self.refused_hosts.borrow().len() < 20 && self.refused_hosts.borrow_mut().insert(name.clone()) {
            log::info!(
                "[authorization]: requests to '{}' are not trusted for their address, as a website could use that name. \
                 To allow it, add '*://{}' to 'cors_domains'",
                name,
                name
            );
        }
        Err(HttpError::with_reason(401, "Unauthorized Host domain"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_names() {
        for host in ["192.168.1.5", "192.168.1.5:10088", "[fe80::1]:7125", "[::1]", "localhost:7125", "Printer", "q2.local:10088", "Q2.LOCAL.", "a.home.arpa"] {
            assert!(is_local_name(&host_name(host)), "{host}");
        }
        for host in ["example.com", "192.168.1.5.example.com", "192.168.1.5x.example.com:80", "local.example.com", "notlocal.com", "1.2.3"] {
            assert!(!is_local_name(&host_name(host)), "{host}");
        }
    }

    #[test]
    fn redirects() {
        assert_eq!(redirect_origin("http://app.lan:80/x?y#z").as_deref(), Some("http://app.lan:80"));
        for url in ["javascript:alert(1)", "http://user@app.lan", "//app.lan", "http://", "http://app.lan\\@evil.example", "http://app.lan:99999/", "ftp://app.lan"] {
            assert_eq!(redirect_origin(url), None, "{url}");
        }
    }
}
