//! The server of a git build's URL (change git-source G1, G7), one parser for the client and
//! the agent, so both agree on the server a credential is for.

/// Why a URL is refused.
pub const NOT_HTTPS: &str = "not an https:// URL";
pub const USERINFO: &str = "a URL with a user or password is refused";
pub const NO_SERVER: &str = "no server";

/// `HOST[:PORT]` of an `https://` URL with no user or password.
pub fn server_of(url: &str) -> Result<&str, &'static str> {
    let rest = url.strip_prefix("https://").ok_or(NOT_HTTPS)?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return Err(USERINFO);
    }
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(NO_SERVER);
    }
    Ok(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_of_urls() {
        assert_eq!(server_of("https://example.com/o/r"), Ok("example.com"));
        assert_eq!(
            server_of("https://example.com:8443/r.git"),
            Ok("example.com:8443")
        );
        assert_eq!(server_of("https://h?x"), Ok("h"));
        assert_eq!(server_of("http://example.com/r"), Err(NOT_HTTPS));
        assert_eq!(server_of("ssh://example.com/r"), Err(NOT_HTTPS));
        assert_eq!(server_of("https://u:p@example.com/r"), Err(USERINFO));
        assert_eq!(server_of("https:///r"), Err(NO_SERVER));
        assert_eq!(server_of("https://a b/r"), Err(NO_SERVER));
    }
}
