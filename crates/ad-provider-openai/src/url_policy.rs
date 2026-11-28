//! Which addresses may receive a credential.

/// The only place the ChatGPT token is sent (`SIWC_RESOURCE`).
pub const OFFICIAL_RESOURCE: &str = "https://api.openai.com/v1";

/// Plain HTTP to this machine, for fake servers in tests.
pub(crate) fn is_loopback_http(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::is_loopback_http;

    #[test]
    fn only_loopback_http_is_a_test_address() {
        assert!(is_loopback_http("http://127.0.0.1:8080/v1"));
        for url in [
            "http://127.0.0.1.example.com/v1",
            "http://user@127.0.0.1/v1",
            "https://127.0.0.1/v1",
            "http://localhost/v1",
            "http://example.com",
        ] {
            assert!(!is_loopback_http(url), "{url}");
        }
    }
}
