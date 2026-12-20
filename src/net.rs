//! Downloads and uploads through URLs that the caller signs (S3 or GCS pre-signed URLs, or any plain HTTP URL). The
//! service has no storage API, no keys and no bucket names: it sends each request to the URL with the headers that
//! the caller gives, and nothing else of its own except `Content-Type` and `Content-Length` on an upload.

use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use ureq::tls::{Certificate, RootCerts, TlsConfig};
use ureq::Agent;

/// A failed transfer: the HTTP status when the server answered, and a short text.
#[derive(Debug, Clone)]
pub struct NetError {
    pub status: Option<u16>,
    pub message: String,
}

impl NetError {
    fn new(status: Option<u16>, message: impl Into<String>) -> NetError {
        NetError { status, message: message.into() }
    }
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "HTTP {s}: {}", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

/// The client of one worker. `ca_file` (PEM) replaces the built-in Mozilla roots: for a private CA (tests, an
/// in-cluster object store). Redirects are not followed: a signed URL is for one host.
pub fn agent(ca_file: Option<&str>) -> Result<Agent, String> {
    let mut tls = TlsConfig::builder();
    if let Some(path) = ca_file {
        let pem = std::fs::read(path).map_err(|e| format!("MMP_CA_FILE {path}: {e}"))?;
        let certs = ureq::tls::parse_pem(&pem)
            .filter_map(|item| match item {
                Ok(ureq::tls::PemItem::Certificate(c)) => Some(Ok(c)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<Result<Vec<Certificate<'static>>, _>>()
            .map_err(|e| format!("MMP_CA_FILE {path}: {e}"))?;
        if certs.is_empty() {
            return Err(format!("MMP_CA_FILE {path}: no certificate"));
        }
        tls = tls.root_certs(RootCerts::new_with_certs(&certs));
    }
    Ok(Agent::config_builder()
        .tls_config(tls.build())
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(10)))
        .user_agent("media-processor")
        .build()
        .into())
}

fn left(deadline: Instant) -> Result<Duration, NetError> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() {
        return Err(NetError::new(None, "timeout: no time left"));
    }
    Ok(d)
}

/// The first part of an error body (S3 and GCS give a short XML or JSON text).
/// The error of a store, for the caller's log. S3 and GCS answer XML whose other elements can repeat the signed
/// request (`StringToSign`, `CanonicalRequest`, `SignatureProvided`): only `Code` and `Message` are kept.
fn body_text(resp: ureq::http::Response<ureq::Body>) -> String {
    let mut buf = Vec::new();
    let _ = resp.into_body().into_with_config().limit(4096).reader().take(4096).read_to_end(&mut buf);
    error_text(&String::from_utf8_lossy(&buf))
}

fn error_text(body: &str) -> String {
    let element = |name: &str| {
        let open = format!("<{name}>");
        let start = body.find(&open)? + open.len();
        let end = body[start..].find(&format!("</{name}>"))? + start;
        Some(body[start..end].trim().to_string())
    };
    let text = match (element("Code"), element("Message")) {
        (Some(c), Some(m)) => format!("{c}: {m}"),
        (Some(c), None) => c,
        _ if body.trim_start().starts_with('<') => "an XML error with no Code".to_string(),
        _ => without_queries(body.trim()),
    };
    text.chars().take(300).collect()
}

/// `text` with the query of every URL in it removed (a signed URL's query is a credential).
fn without_queries(text: &str) -> String {
    text.split(' ')
        .map(|w| match (w.contains("://"), w.find('?')) {
            (true, Some(q)) => &w[..q],
            _ => w,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A transport error, with no URL query in it.
fn transport(what: &str, url: &str, e: impl std::fmt::Display) -> NetError {
    let base = url.split('?').next().unwrap_or("");
    let text = e.to_string().replace(url, base);
    NetError::new(None, format!("{what}: {}", without_queries(&text)))
}

/// GET `url` into `dest`. More than `max_bytes` stops the download (`Content-Length` first, then while reading).
/// Returns the bytes written.
pub fn download(
    agent: &Agent,
    url: &str,
    headers: &[(String, String)],
    max_bytes: Option<u64>,
    dest: &Path,
    deadline: Instant,
) -> Result<u64, NetError> {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .config()
        .timeout_global(Some(left(deadline)?))
        .build()
        .call()
        .map_err(|e| transport("GET", url, e))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(NetError::new(Some(status), body_text(resp)));
    }
    let declared = resp.body().content_length();
    if let (Some(max), Some(len)) = (max_bytes, declared) {
        if len > max {
            return Err(NetError::new(Some(status), format!("too large: {len} bytes > {max}")));
        }
    }
    let limit = max_bytes.map_or(u64::MAX, |m| m + 1);
    let mut reader = resp.into_body().into_with_config().limit(u64::MAX).reader().take(limit);
    let mut file = std::fs::File::create(dest).map_err(|e| NetError::new(None, format!("{}: {e}", dest.display())))?;
    let n = std::io::copy(&mut reader, &mut file).map_err(|e| NetError::new(Some(status), format!("GET body: {e}")))?;
    file.flush().map_err(|e| NetError::new(None, e.to_string()))?;
    if let Some(max) = max_bytes.filter(|m| n > *m) {
        return Err(NetError::new(Some(status), format!("too large: more than {max} bytes")));
    }
    if declared.is_some_and(|len| len != n) {
        return Err(NetError::new(Some(status), format!("short body: {n} of {} bytes", declared.unwrap())));
    }
    Ok(n)
}

/// PUT the file `src` to `url` with a fixed `Content-Length` (S3 refuses a chunked upload to a signed URL). A
/// `Content-Type` among `headers` wins over `content_type` (it may be part of the signature).
pub fn upload(
    agent: &Agent,
    url: &str,
    headers: &[(String, String)],
    content_type: &str,
    src: &Path,
    deadline: Instant,
) -> Result<(), NetError> {
    let file = std::fs::File::open(src).map_err(|e| NetError::new(None, format!("{}: {e}", src.display())))?;
    let mut req = agent.put(url);
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        req = req.header("Content-Type", content_type);
    }
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .config()
        .timeout_global(Some(left(deadline)?))
        .build()
        .send(file)
        .map_err(|e| transport("PUT", url, e))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(NetError::new(Some(status), body_text(resp)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_no_credentials() {
        let aws = "<?xml version=\"1.0\"?><Error><Code>SignatureDoesNotMatch</Code><Message>The signature does not \
                   match.</Message><AWSAccessKeyId>AKIA</AWSAccessKeyId><StringToSign>AWS4-HMAC-SHA256 x</StringToSign>\
                   <SignatureProvided>abc123</SignatureProvided></Error>";
        assert_eq!(error_text(aws), "SignatureDoesNotMatch: The signature does not match.");
        assert_eq!(error_text("<Error><Details>x</Details></Error>"), "an XML error with no Code");
        assert_eq!(error_text("denied for https://h/b/k?X-Amz-Signature=s now"), "denied for https://h/b/k now");
        let url = "https://h/b/k?X-Goog-Signature=s";
        let e = transport("GET", url, format!("bad uri {url}"));
        assert_eq!(e.message, "GET: bad uri https://h/b/k");
    }
}
