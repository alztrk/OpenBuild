//! Minimal HTTP transport abstraction.

use crate::error::PkgError;

/// An outgoing HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Full URL.
    pub url: String,
    /// Headers to send, in order.
    pub headers: Vec<(String, String)>,
}

/// An HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// Status code.
    pub status: u16,
    /// Response headers, names lowercased.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Returns a header value by (case-insensitive) name.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Performs HTTP requests.
pub trait HttpTransport: Send + Sync {
    /// Performs a GET request.
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, PkgError>;
}

/// Transport backed by a reusable `ureq::Agent` so TLS and TCP connections
/// are pooled across requests.
#[derive(Debug, Clone)]
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    /// Creates a transport with a fresh connection-pooling agent.
    #[must_use]
    pub fn new() -> Self {
        Self {
            agent: ureq::Agent::new_with_defaults(),
        }
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransport for UreqTransport {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, PkgError> {
        let mut builder = self
            .agent
            .get(&request.url)
            .config()
            .http_status_as_error(false)
            .build();

        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }

        let mut response = builder.call().map_err(|error| PkgError::Http {
            url: request.url.clone(),
            message: error.to_string(),
        })?;

        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    value.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();

        let body = response
            .body_mut()
            .read_to_vec()
            .map_err(|error| PkgError::Http {
                url: request.url.clone(),
                message: error.to_string(),
            })?;

        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::HttpResponse;

    #[test]
    fn reads_headers_case_insensitively() {
        let response = HttpResponse {
            status: 200,
            headers: vec![("ETag".to_owned(), "\"abc\"".to_owned())],
            body: Vec::new(),
        };

        assert_eq!(response.header("etag"), Some("\"abc\""));
        assert_eq!(response.header("missing"), None);
    }

    #[test]
    fn creates_reusable_ureq_transport() {
        let transport = super::UreqTransport::new();
        let _cloned = transport.clone();
    }
}
