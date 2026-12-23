use std::net::IpAddr;

pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("remote URL must not contain whitespace or control characters".into());
    }
    if raw.contains('?') {
        return Err("remote URL must not contain a query string".into());
    }
    if raw.contains('#') {
        return Err("remote URL must not contain a fragment".into());
    }
    if raw.contains('@') {
        return Err("remote URL must not contain userinfo".into());
    }
    if raw.contains('\\') {
        return Err("remote URL must not contain backslashes".into());
    }

    let (scheme_raw, rest) = raw
        .split_once("://")
        .ok_or_else(|| "remote URL must use http:// or https://".to_string())?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("remote URL must use http:// or https://".into());
    }

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("remote URL must include a host".into());
    }

    let host_port = if authority.starts_with('[') {
        let close = authority
            .find(']')
            .ok_or_else(|| "remote URL has an unclosed IPv6 host bracket".to_string())?;
        let host = &authority[..=close];
        if host.len() == 2 {
            return Err("remote URL must include a host".into());
        }
        let after = &authority[close + 1..];
        if let Some(port) = after.strip_prefix(':') {
            validate_port(port)?;
            format!("{}:{port}", host.to_ascii_lowercase())
        } else if after.is_empty() {
            host.to_ascii_lowercase()
        } else {
            return Err("remote URL has an invalid authority".into());
        }
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("remote URL has invalid brackets in host".into());
        }
        match authority.split_once(':') {
            Some((host, port)) => {
                if host.is_empty() {
                    return Err("remote URL must include a host".into());
                }
                if port.contains(':') {
                    return Err("remote URL IPv6 hosts must be wrapped in brackets".into());
                }
                validate_port(port)?;
                format!("{}:{port}", host.to_ascii_lowercase())
            }
            None => authority.to_ascii_lowercase(),
        }
    };

    let trimmed_path = path.trim_end_matches('/');
    Ok(format!("{scheme}://{host_port}{trimmed_path}"))
}

pub fn is_non_loopback_http(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    let host = if let Some(inner) = host_port.strip_prefix('[') {
        inner.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host == "localhost." || host.ends_with(".localhost") {
        return false;
    }
    !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn validate_port(port: &str) -> Result<(), String> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid port `{port}` in remote URL"));
    }
    let parsed: u16 = port
        .parse()
        .map_err(|_| format!("invalid port `{port}` in remote URL"))?;
    if parsed == 0 {
        return Err("port in remote URL must be greater than 0".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_url_lowercases_and_trims() {
        assert_eq!(
            normalize_base_url("HTTPS://Example.COM:8443/api///").unwrap(),
            "https://example.com:8443/api"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_base_url("http://[2001:DB8::1]:9000/").unwrap(),
            "http://[2001:db8::1]:9000"
        );
        assert_eq!(normalize_base_url("http://[::1]/").unwrap(), "http://[::1]");

        for bad in [
            "",
            "example.com",
            "ftp://example.com",
            "https://",
            "https:///path",
            "https://user:pass@example.com",
            "https://example.com?foo=bar",
            "https://example.com#frag",
            " https://example.com",
            "https://example.com/a b",
            "https://example.com:abc",
            "https://example.com:0",
            "https://example.com:99999",
            "https://example.com:",
            "https://[::1",
            "https://example.com\\foo",
            "http://evil.com\\@localhost",
        ] {
            assert!(
                normalize_base_url(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn non_loopback_http_detection() {
        assert!(is_non_loopback_http("http://example.com"));
        assert!(is_non_loopback_http("http://192.168.1.5:8080"));
        assert!(is_non_loopback_http("http://evil.com\\@localhost"));
        assert!(!is_non_loopback_http("https://example.com"));
        assert!(!is_non_loopback_http("http://127.0.0.1:8080"));
        assert!(!is_non_loopback_http("http://127.0.0.2:8080"));
        assert!(!is_non_loopback_http("http://localhost:8080"));
        assert!(!is_non_loopback_http("http://sub.localhost:8080"));
        assert!(!is_non_loopback_http("http://[::1]:8080"));
        assert!(!is_non_loopback_http("http://[0:0:0:0:0:0:0:1]:8080"));
    }
}
