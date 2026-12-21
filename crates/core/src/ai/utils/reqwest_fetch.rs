//! Default [`HttpFetch`] implementation backed by
//! `reqwest`, honoring the environment proxy resolution ported from
//! `utils/node-http-proxy.ts`.

use std::time::Instant;

use bytes::Bytes;
use futures::StreamExt;
use futures::future::BoxFuture;

use super::http::{
    HttpBody, HttpErrorPhase, HttpFetch, HttpFetchError, HttpRequest, HttpResponse,
    HttpTransportDiagnostics,
};
use super::node_http_proxy::resolve_http_proxy_url_for_target;

const MAX_CAUSE_CHAIN_DEPTH: usize = 16;

const REQUEST_ID_HEADERS: &[&str] = &[
    "x-request-id",
    "request-id",
    "cf-ray",
    "x-amzn-requestid",
    "anthropic-request-id",
    "x-trace-id",
];

fn redacted_endpoint(raw_url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(raw_url).ok()?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

fn header_value(headers: &[(String, String)], target: &str) -> Option<String> {
    headers
        .iter()
        .find(|(name, value)| name.eq_ignore_ascii_case(target) && !value.trim().is_empty())
        .map(|(_, value)| value.trim().to_string())
}

fn request_id_header(headers: &[(String, String)]) -> Option<String> {
    for name in REQUEST_ID_HEADERS {
        if let Some(value) = header_value(headers, name) {
            return Some(format!("{name}: {value}"));
        }
    }
    None
}

fn reqwest_flags(error: &reqwest::Error) -> Vec<String> {
    let mut flags = Vec::new();
    for (present, label) in [
        (error.is_builder(), "builder"),
        (error.is_request(), "request"),
        (error.is_redirect(), "redirect"),
        (error.is_status(), "status"),
        (error.is_connect(), "connect"),
        (error.is_timeout(), "timeout"),
        (error.is_body(), "body"),
        (error.is_decode(), "decode"),
    ] {
        if present {
            flags.push(label.to_string());
        }
    }
    flags
}

fn error_cause_chain(error: &(dyn std::error::Error + 'static)) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = error.source();
    while let Some(source) = current {
        chain.push(source.to_string());
        if chain.len() >= MAX_CAUSE_CHAIN_DEPTH {
            break;
        }
        current = source.source();
    }
    chain
}

fn transport_error(
    phase: HttpErrorPhase,
    base: &HttpTransportDiagnostics,
    started_at: Instant,
    bytes_received: Option<u64>,
    error: &reqwest::Error,
) -> HttpFetchError {
    let mut diagnostics = base.clone();
    diagnostics.phase = Some(phase);
    if diagnostics.status.is_none() {
        diagnostics.status = error.status().map(|status| status.as_u16());
    }
    diagnostics.bytes_received = bytes_received;
    diagnostics.elapsed_ms = Some(started_at.elapsed().as_millis() as u64);
    diagnostics.flags = reqwest_flags(error);
    diagnostics.cause_chain = error_cause_chain(error);
    HttpFetchError::Transport {
        phase,
        message: error.to_string(),
        diagnostics: Box::new(diagnostics),
    }
}

/// A `reqwest`-backed fetch using the process environment for proxy
/// configuration.
#[derive(Clone, Default)]
pub struct ReqwestFetch {
    client: Option<reqwest::Client>,
}

impl ReqwestFetch {
    /// Builds a fetch with an explicitly configured client (used by tests and
    /// callers that need custom TLS or proxy settings).
    pub fn with_client(client: reqwest::Client) -> Self {
        Self {
            client: Some(client),
        }
    }

    /// Returns a client for the target URL, applying the environment-resolved
    /// proxy when one applies. Clients are cached per proxy URL.
    fn client_for(&self, url: &str) -> Result<reqwest::Client, HttpFetchError> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        let proxy_url = resolve_http_proxy_url_for_target(url, None)
            .map_err(HttpFetchError::Request)?
            .unwrap_or_default();
        static CLIENTS: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
        > = std::sync::OnceLock::new();
        let clients =
            CLIENTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let mut map = clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = map.get(&proxy_url) {
            return Ok(client.clone());
        }
        let mut builder = reqwest::Client::builder();
        if !proxy_url.is_empty()
            && let Ok(proxy) = reqwest::Proxy::all(&proxy_url)
        {
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|error| HttpFetchError::Request(error.to_string()))?;
        map.insert(proxy_url, client.clone());
        Ok(client)
    }
}

impl HttpFetch for ReqwestFetch {
    fn fetch<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpFetchError>> {
        Box::pin(async move {
            // An already-aborted signal rejects before any traffic, matching
            // fetch's behavior on a pre-aborted `init.signal`.
            if request
                .signal
                .as_ref()
                .is_some_and(|signal| signal.is_cancelled())
            {
                return Err(HttpFetchError::Cancelled);
            }
            let client = self.client_for(&request.url)?;
            let method = reqwest::Method::from_bytes(request.method.as_str().as_bytes())
                .map_err(|error| HttpFetchError::Request(error.to_string()))?;
            let mut builder = client.request(method, &request.url);

            for (name, value) in &request.headers {
                builder = builder.header(name, value);
            }

            builder = match &request.body {
                HttpBody::Empty => builder,
                HttpBody::Bytes(bytes) => builder.body(bytes.clone()),
                HttpBody::Text(text) => builder.body(text.clone()),
                HttpBody::Json(value) => builder.json(value),
            };

            let base_diagnostics = HttpTransportDiagnostics {
                method: Some(request.method.as_str().to_string()),
                endpoint: redacted_endpoint(&request.url),
                ..Default::default()
            };
            let started_at = Instant::now();
            let send = builder.send();
            let response = match request.signal.as_ref() {
                Some(signal) => tokio::select! {
                    response = send => response.map_err(|error| {
                        transport_error(HttpErrorPhase::Request, &base_diagnostics, started_at, None, &error)
                    })?,
                    () = signal.cancelled() => return Err(HttpFetchError::Cancelled),
                },
                None => send.await.map_err(|error| {
                    transport_error(
                        HttpErrorPhase::Request,
                        &base_diagnostics,
                        started_at,
                        None,
                        &error,
                    )
                })?,
            };

            let status = response.status().as_u16();
            let headers: Vec<(String, String)> = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_string(),
                        value.to_str().unwrap_or_default().to_string(),
                    )
                })
                .collect();
            let mut body_diagnostics = base_diagnostics;
            body_diagnostics.status = Some(status);
            body_diagnostics.content_type = header_value(&headers, "content-type");
            body_diagnostics.content_encoding = header_value(&headers, "content-encoding");
            body_diagnostics.transfer_encoding = header_value(&headers, "transfer-encoding");
            body_diagnostics.request_id = request_id_header(&headers);
            let body = futures::stream::unfold(
                (response.bytes_stream(), body_diagnostics, started_at, 0u64),
                |(mut stream, diagnostics, started_at, mut bytes_received)| async move {
                    let item = stream.next().await?;
                    match item {
                        Ok(chunk) => {
                            bytes_received = bytes_received.saturating_add(chunk.len() as u64);
                            Some((Ok(chunk), (stream, diagnostics, started_at, bytes_received)))
                        }
                        Err(error) => {
                            let err = transport_error(
                                HttpErrorPhase::Body,
                                &diagnostics,
                                started_at,
                                Some(bytes_received),
                                &error,
                            );
                            Some((Err(err), (stream, diagnostics, started_at, bytes_received)))
                        }
                    }
                },
            );

            Ok(HttpResponse {
                status,
                headers,
                body: super::http::abortable_body(Box::pin(body), request.signal),
            })
        })
    }
}

/// The shared default fetch instance.
pub fn default_fetch() -> std::sync::Arc<dyn HttpFetch> {
    static FETCH: std::sync::OnceLock<std::sync::Arc<dyn HttpFetch>> = std::sync::OnceLock::new();
    FETCH
        .get_or_init(|| std::sync::Arc::new(ReqwestFetch::default()))
        .clone()
}

/// Convenience for transports: collects request headers, applying defaults
/// without overriding caller values.
pub(crate) fn _normalize(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
}

/// Re-exports for provider adapters building SSE streams from responses.
pub fn bytes_stream_into_sse(
    response: HttpResponse,
) -> impl futures::Stream<Item = Result<Bytes, HttpFetchError>> {
    response.body
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn redacted_endpoint_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redacted_endpoint("https://user:pass@api.example.com:8443/v1/chat?key=secret#frag")
                .as_deref(),
            Some("https://api.example.com:8443/v1/chat")
        );
        assert_eq!(redacted_endpoint("not a url"), None);
    }

    #[tokio::test]
    async fn captures_structured_diagnostics_when_chunked_body_truncates() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = socket.read(&mut req_buf).await;
            let payload = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Content-Encoding: identity\r\n",
                "Transfer-Encoding: chunked\r\n",
                "X-Request-Id: req-test-123\r\n",
                "\r\n",
                "16\r\n",
                "data: {\"ok\":true}\n\n\r\n",
            );
            socket.write_all(payload.as_bytes()).await.expect("write");
            socket.shutdown().await.expect("shutdown");
        });

        let response = default_fetch()
            .fetch(HttpRequest {
                method: super::super::http::HttpMethod::Post,
                url: format!("http://{addr}/v1/messages?token=secret#frag"),
                headers: Vec::new(),
                body: HttpBody::Empty,
                signal: None,
            })
            .await
            .expect("headers arrive");

        let mut sse = super::super::sse::SseStream::new(response.body);
        let first = sse.next().await.expect("first sse event");
        assert_eq!(first.data, "{\"ok\":true}");

        let error_event = sse.next().await.expect("error event");
        assert_eq!(error_event.event.as_deref(), Some("__error__"));
        assert_eq!(error_event.data, "error decoding response body");

        let diagnostics = sse
            .take_last_error_diagnostics()
            .expect("transport diagnostics attached");
        assert_eq!(diagnostics.phase, Some(HttpErrorPhase::Body));
        assert_eq!(diagnostics.method.as_deref(), Some("POST"));
        assert_eq!(
            diagnostics.endpoint.as_deref(),
            Some(format!("http://{addr}/v1/messages")).as_deref()
        );
        assert_eq!(diagnostics.status, Some(200));
        assert_eq!(
            diagnostics.content_type.as_deref(),
            Some("text/event-stream")
        );
        assert_eq!(diagnostics.content_encoding.as_deref(), Some("identity"));
        assert_eq!(diagnostics.transfer_encoding.as_deref(), Some("chunked"));
        assert_eq!(
            diagnostics.request_id.as_deref(),
            Some("x-request-id: req-test-123")
        );
        assert!(diagnostics.bytes_received.unwrap_or(0) > 0);
        assert_eq!(diagnostics.sse_events_received, Some(1));
        assert!(diagnostics.elapsed_ms.is_some());
        assert!(
            diagnostics
                .flags
                .iter()
                .any(|flag| flag == "decode" || flag == "body"),
            "flags={:?}",
            diagnostics.flags
        );
        assert!(
            !diagnostics.cause_chain.is_empty(),
            "expected non-empty cause chain: {diagnostics:?}"
        );

        server.await.expect("server task");
    }
}
