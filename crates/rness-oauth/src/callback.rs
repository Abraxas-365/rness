//! The OAuth redirect leg: a one-shot loopback listener (browser login)
//! and a parser for a redirect URL pasted by hand (manual login, e.g. over
//! SSH where the browser runs on another machine).

use std::time::Duration;

/// What the authorization server sent back to the redirect URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackParams {
    pub code: String,
    pub state: String,
    /// RFC 9207 issuer identifier, when the server sends one.
    pub iss: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CallbackError {
    /// The server redirected with `error=` (user denied, bad request…).
    #[error("authorization failed: {error}{}", description.as_deref().map(|d| format!(" ({d})")).unwrap_or_default())]
    Denied {
        error: String,
        description: Option<String>,
    },
    #[error("the redirect has no authorization code")]
    MissingCode,
    #[error("state mismatch: this redirect belongs to another sign-in (possible CSRF)")]
    StateMismatch,
    #[error("issuer mismatch in the redirect (possible mix-up attack)")]
    IssuerMismatch,
    #[error("that is not this sign-in's redirect URL: {0}")]
    NotRedirect(&'static str),
    #[error("timed out after {0}s waiting for the browser redirect")]
    Timeout(u64),
    #[error("callback listener: {0}")]
    Io(String),
}

/// Extract the query string from `GET <path>?... HTTP/1.1`.
pub fn request_query(request: &str, path: &str) -> Option<String> {
    let line = request.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let target = parts.next()?;
    let (route, query) = target.split_once('?')?;
    (route == path).then(|| query.to_string())
}

/// First value of `name` in an `application/x-www-form-urlencoded` query.
pub fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (url_decode(k) == name).then(|| url_decode(v))
    })
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push(hi << 4 | lo);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the redirect parameters (no state check yet).
pub fn params_from_query(query: &str) -> Result<CallbackParams, CallbackError> {
    if let Some(error) = query_param(query, "error") {
        return Err(CallbackError::Denied {
            error,
            description: query_param(query, "error_description"),
        });
    }
    let code = query_param(query, "code").unwrap_or_default();
    if code.is_empty() {
        return Err(CallbackError::MissingCode);
    }
    Ok(CallbackParams {
        code,
        state: query_param(query, "state").unwrap_or_default(),
        iss: query_param(query, "iss"),
    })
}

impl CallbackParams {
    /// Check `state` (constant time) and the RFC 9207 `iss` against
    /// `issuer`: whenever `iss` is present, and also when absent if
    /// `require_iss` (the server advertises support). Trailing slashes are
    /// not significant. Returns the code on success.
    pub fn verify(
        self,
        expected_state: &str,
        issuer: Option<&str>,
        require_iss: bool,
    ) -> Result<String, CallbackError> {
        if !crate::constant_time_eq(&self.state, expected_state) {
            return Err(CallbackError::StateMismatch);
        }
        if let Some(issuer) = issuer {
            let same = |iss: &str| iss.trim_end_matches('/') == issuer.trim_end_matches('/');
            match self.iss.as_deref() {
                Some(iss) if !same(iss) => return Err(CallbackError::IssuerMismatch),
                None if require_iss => return Err(CallbackError::IssuerMismatch),
                _ => {}
            }
        }
        Ok(self.code)
    }
}

/// Parse a redirect URL pasted from the browser's address bar. It must be
/// `redirect_uri` itself (same scheme, host, port and path) plus a query.
/// `Ok(None)` for a blank line.
pub fn parse_pasted_redirect(
    pasted: &str,
    redirect_uri: &str,
) -> Result<Option<CallbackParams>, CallbackError> {
    let pasted = pasted.trim();
    if pasted.is_empty() {
        return Ok(None);
    }
    let expected = reqwest::Url::parse(redirect_uri)
        .map_err(|_| CallbackError::NotRedirect("invalid redirect URI"))?;
    let got = reqwest::Url::parse(pasted)
        .map_err(|_| CallbackError::NotRedirect("paste the full URL from the address bar"))?;
    if got.scheme() != expected.scheme()
        || got.host_str() != expected.host_str()
        || got.port_or_known_default() != expected.port_or_known_default()
        || got.path() != expected.path()
    {
        return Err(CallbackError::NotRedirect(
            "it points somewhere else than this sign-in's callback",
        ));
    }
    let query = got
        .query()
        .ok_or(CallbackError::NotRedirect("the URL has no query string"))?;
    params_from_query(query).map(Some)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Write a tiny HTML page and close.
pub async fn respond_html(
    stream: &mut tokio::net::TcpStream,
    message: &str,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let body = format!(
        "<!DOCTYPE html><html><body><h2>{}</h2><script>window.close()</script></body></html>",
        escape_html(message)
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

/// A loopback listener for exactly one OAuth redirect on `path`.
pub struct Loopback {
    listener: tokio::net::TcpListener,
    path: String,
}

impl Loopback {
    /// Bind `127.0.0.1:<port>` (`0` = ephemeral). Never binds other
    /// interfaces.
    pub async fn bind(port: u16, path: &str) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        Ok(Self {
            listener,
            path: path.into(),
        })
    }

    pub fn port(&self) -> u16 {
        self.listener.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// `http://127.0.0.1:<port><path>` (RFC 8252 §7.3 / §8.3).
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port(), self.path)
    }

    /// Serve until the redirect for this sign-in (carrying `state`)
    /// arrives, answer it with `success` or a failure page, and return its
    /// parameters. Other requests (favicon probes, stray or forged
    /// redirects with another state) are refused and do not end the wait,
    /// so a local process cannot abort the sign-in. Bounded by `timeout`.
    pub async fn wait(
        self,
        success: &str,
        state: &str,
        timeout: Duration,
    ) -> Result<CallbackParams, CallbackError> {
        tokio::time::timeout(timeout, self.serve(success, state))
            .await
            .unwrap_or(Err(CallbackError::Timeout(timeout.as_secs())))
    }

    async fn serve(self, success: &str, state: &str) -> Result<CallbackParams, CallbackError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let (mut stream, _) = self
                .listener
                .accept()
                .await
                .map_err(|e| CallbackError::Io(e.to_string()))?;
            let mut buf = vec![0u8; 8192];
            let n = match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf)).await
            {
                Ok(Ok(n)) => n,
                _ => continue,
            };
            let request = String::from_utf8_lossy(&buf[..n]);
            let Some(query) = request_query(&request, &self.path) else {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
                    )
                    .await;
                continue;
            };
            let sent = query_param(&query, "state").unwrap_or_default();
            if !crate::constant_time_eq(&sent, state) {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let params = params_from_query(&query);
            let page = match &params {
                Ok(_) => success.to_string(),
                Err(error) => format!("Sign-in failed: {error}"),
            };
            let _ = respond_html(&mut stream, &page).await;
            return params;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_query_parsing() {
        let req =
            "GET /callback?code=abc%2F1&state=xyz&iss=https%3A%2F%2Fas HTTP/1.1\r\nHost: x\r\n\r\n";
        let q = request_query(req, "/callback").unwrap();
        assert_eq!(query_param(&q, "code").unwrap(), "abc/1");
        assert_eq!(query_param(&q, "state").unwrap(), "xyz");
        assert_eq!(query_param(&q, "iss").unwrap(), "https://as");
        assert!(query_param(&q, "error").is_none());
        assert!(request_query("GET /favicon.ico HTTP/1.1\r\n\r\n", "/callback").is_none());
        assert!(request_query("POST /callback?code=1 HTTP/1.1\r\n\r\n", "/callback").is_none());
        assert_eq!(url_decode("a%2"), "a%2");
        assert_eq!(url_decode("%zz+%41"), "%zz A");
        assert_eq!(url_decode("%é%"), "%é%", "multibyte after % must not panic");
    }

    #[test]
    fn params_and_verification() {
        let p = params_from_query("code=c&state=s").unwrap();
        assert_eq!(p.clone().verify("s", None, false).unwrap(), "c");
        assert_eq!(
            p.clone().verify("other", None, false),
            Err(CallbackError::StateMismatch)
        );
        // No iss: fine unless the server advertised it.
        assert_eq!(
            p.clone().verify("s", Some("https://as"), false).unwrap(),
            "c"
        );
        assert_eq!(
            p.verify("s", Some("https://as"), true),
            Err(CallbackError::IssuerMismatch)
        );
        let p = params_from_query("code=c&state=s&iss=https%3A%2F%2Fas").unwrap();
        assert_eq!(
            p.clone().verify("s", Some("https://as/"), true).unwrap(),
            "c"
        );
        // A present iss is always checked.
        assert_eq!(
            p.verify("s", Some("https://evil"), false),
            Err(CallbackError::IssuerMismatch)
        );
        assert_eq!(
            params_from_query("error=access_denied&error_description=nope"),
            Err(CallbackError::Denied {
                error: "access_denied".into(),
                description: Some("nope".into())
            })
        );
        assert_eq!(
            params_from_query("state=s"),
            Err(CallbackError::MissingCode)
        );
    }

    #[test]
    fn pasted_redirects() {
        let uri = "http://127.0.0.1:4242/callback";
        assert_eq!(parse_pasted_redirect("  ", uri), Ok(None));
        let p = parse_pasted_redirect(" http://127.0.0.1:4242/callback?code=c&state=s \n", uri)
            .unwrap()
            .unwrap();
        assert_eq!(p.code, "c");
        for bad in [
            "c#s",
            "http://127.0.0.1:9999/callback?code=c&state=s",
            "http://evil.example/callback?code=c&state=s",
            "http://127.0.0.1:4242/other?code=c&state=s",
            "http://127.0.0.1:4242/callback",
        ] {
            assert!(
                matches!(
                    parse_pasted_redirect(bad, uri),
                    Err(CallbackError::NotRedirect(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            parse_pasted_redirect("http://127.0.0.1:4242/callback?error=access_denied", uri),
            Err(CallbackError::Denied { .. })
        ));
    }

    #[tokio::test]
    async fn loopback_serves_one_redirect_and_ignores_probes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let lb = Loopback::bind(0, "/callback").await.unwrap();
        let port = lb.port();
        assert_eq!(
            lb.redirect_uri(),
            format!("http://127.0.0.1:{port}/callback")
        );
        let waiter = tokio::spawn(lb.wait("done <ok>", "s", Duration::from_secs(5)));
        let get = |path: &'static str| async move {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        };
        assert!(get("/favicon.ico").await.starts_with("HTTP/1.1 404"));
        // A forged redirect (wrong state, or an error without it) is refused
        // and does not end the sign-in.
        assert!(get("/callback?code=x&state=forged")
            .await
            .starts_with("HTTP/1.1 400"));
        assert!(get("/callback?error=access_denied")
            .await
            .starts_with("HTTP/1.1 400"));
        let page = get("/callback?code=c&state=s").await;
        assert!(page.contains("done &lt;ok&gt;"), "{page}");
        let params = waiter.await.unwrap().unwrap();
        assert_eq!(params.code, "c");
        assert_eq!(params.state, "s");
    }

    #[tokio::test]
    async fn loopback_times_out() {
        let lb = Loopback::bind(0, "/callback").await.unwrap();
        assert_eq!(
            lb.wait("x", "s", Duration::from_millis(20)).await,
            Err(CallbackError::Timeout(0))
        );
    }
}
