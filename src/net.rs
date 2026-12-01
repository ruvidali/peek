//! The HTTP policy for every request peek makes: https only, rustls with the platform's roots,
//! no redirects, bounded time, bounded bodies. Errors carry the host and a cause, never a URL
//! or a body.

use std::time::Duration;

/// Large enough for a few whole columns of a 166,000-row tab.
#[cfg_attr(
    test,
    expect(dead_code, reason = "the auth CLI calls this in a later commit")
)]
pub const MAX_BODY: usize = 256 << 20;
/// Google's error bodies are a few hundred bytes. Anything longer is cut, never echoed.
pub const MAX_ERROR_BODY: usize = 16 << 10;

pub fn client() -> Result<reqwest::Client, NetError> {
    builder()
        .https_only(true)
        .build()
        .map_err(|_| NetError::Client)
}

/// For tests against a local mock server, which speaks plain http.
#[cfg(test)]
pub fn plain_http_client() -> reqwest::Client {
    builder().build().expect("a plain client builds")
}

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .user_agent(concat!("peek/", env!("CARGO_PKG_VERSION")))
}

/// The body, or an error once it passes `cap` bytes.
pub async fn read_capped(
    mut response: reqwest::Response,
    cap: usize,
    host: &'static str,
) -> Result<Vec<u8>, NetError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| NetError::from_reqwest(host, &e))?
    {
        if body.len() + chunk.len() > cap {
            return Err(NetError::TooLarge { host, cap });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("could not reach {host}: {cause}. Check the network connection and retry")]
    Unreachable {
        host: &'static str,
        cause: &'static str,
    },
    #[error("{host} sent more than {} MiB. Narrow the request", cap >> 20)]
    TooLarge { host: &'static str, cap: usize },
    #[error("could not set up TLS for https requests")]
    Client,
}

impl NetError {
    /// `reqwest::Error`'s own text includes the URL, which can carry a range or a sheet id.
    pub fn from_reqwest(host: &'static str, e: &reqwest::Error) -> Self {
        let cause = if e.is_timeout() {
            "timed out"
        } else if e.is_connect() {
            "connection failed"
        } else if e.is_redirect() {
            "it answered with a redirect, which peek does not follow"
        } else if e.is_body() || e.is_decode() {
            "the response was cut short"
        } else {
            "the request failed"
        };
        NetError::Unreachable { host, cause }
    }
}
