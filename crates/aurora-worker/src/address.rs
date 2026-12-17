//! The server address a worker talks to. Plain `http://` is refused unless
//! the server is on this machine or the owner says `--allow-http`, so the
//! worker key and the run keys never cross a network in clear text.

use std::fmt;
use std::net::IpAddr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAddress {
    pub https: bool,
    /// Without the brackets of an IPv6 address.
    pub host: String,
    pub port: u16,
    /// A path the server is served under, without a trailing `/`; usually empty.
    pub base: String,
}

impl ServerAddress {
    /// Parses `https://host[:port][/path]`. `allow_http` permits a plain
    /// `http://` address that is not loopback.
    pub fn parse(text: &str, allow_http: bool) -> Result<ServerAddress, String> {
        let text = text.trim();
        let Some((scheme, rest)) = text.split_once("://") else {
            return Err(format!(
                "the server address {text:?} must start with https:// (or http:// for this machine)"
            ));
        };
        let https = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => {
                return Err(format!(
                    "the server address must use https://, not {scheme}://"
                ));
            }
        };
        if rest.contains(['?', '#']) {
            return Err("the server address must not have a query or a fragment".into());
        }
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        };
        if authority.contains('@') {
            return Err("the server address must not contain a user name or password".into());
        }
        let default_port = if https { 443 } else { 80 };
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let Some((host, after)) = inner.split_once(']') else {
                return Err("the server address has an unclosed [".into());
            };
            let port = match after {
                "" => default_port,
                _ => parse_port(after.strip_prefix(':').unwrap_or("x"))?,
            };
            (host.to_string(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host.to_string(), parse_port(port)?),
                None => (authority.to_string(), default_port),
            }
        };
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("the server address has no valid host".into());
        }
        let address = ServerAddress {
            https,
            host,
            port,
            base: path.trim_end_matches('/').to_string(),
        };
        if !https && !allow_http && !address.is_loopback() {
            return Err(format!(
                "refusing plain http:// to {}: the worker key would cross the network unencrypted. \
                 Use https://, or pass --allow-http if this network is trusted",
                address.host
            ));
        }
        Ok(address)
    }

    /// `localhost` or a loopback IP address.
    pub fn is_loopback(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost")
            || self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// The value of the `Host` header.
    pub(crate) fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default_port = if self.https { 443 } else { 80 };
        if self.port == default_port {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn parse_port(text: &str) -> Result<u16, String> {
    match text.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("the server address has an invalid port {text:?}")),
    }
}

impl fmt::Display for ServerAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.https { "https" } else { "http" };
        write!(f, "{scheme}://{}{}", self.host_header(), self.base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_addresses_parse() {
        let a = ServerAddress::parse("https://nas.example:8787/", false).unwrap();
        assert!(a.https);
        assert_eq!(
            (a.host.as_str(), a.port, a.base.as_str()),
            ("nas.example", 8787, "")
        );
        assert_eq!(a.to_string(), "https://nas.example:8787");
        let b = ServerAddress::parse("HTTPS://nas.example/aurora/", false).unwrap();
        assert_eq!((b.port, b.base.as_str()), (443, "/aurora"));
        assert_eq!(b.to_string(), "https://nas.example/aurora");
        let c = ServerAddress::parse("https://[fd00::1]:9000", false).unwrap();
        assert_eq!((c.host.as_str(), c.port), ("fd00::1", 9000));
        assert_eq!(c.to_string(), "https://[fd00::1]:9000");
    }

    #[test]
    fn plain_http_is_refused_unless_loopback_or_allowed() {
        for remote in [
            "http://nas.example:8787",
            "http://192.168.1.20:8787",
            "http://[fd00::1]:8787",
            "HTTP://nas.example",
        ] {
            let err = ServerAddress::parse(remote, false).unwrap_err();
            assert!(err.contains("--allow-http"), "{remote}: {err}");
            assert!(ServerAddress::parse(remote, true).is_ok(), "{remote}");
        }
        for local in [
            "http://localhost:8787",
            "http://127.0.0.1:8787",
            "http://127.4.5.6",
            "http://[::1]:8787",
        ] {
            let a = ServerAddress::parse(local, false).unwrap();
            assert!(a.is_loopback() && !a.https, "{local}");
        }
    }

    #[test]
    fn malformed_addresses_are_refused() {
        for bad in [
            "nas.example:8787",
            "ftp://nas.example",
            "https://",
            "https://user:pw@nas.example",
            "https://nas.example:0",
            "https://nas.example:99999",
            "https://nas.example/?x=1",
            "https://[::1",
            "https://[::1]x",
        ] {
            assert!(ServerAddress::parse(bad, true).is_err(), "{bad}");
        }
    }
}
