use std::{net::Ipv4Addr, time::Duration};

use holt_rpc::mcp::PresetError;
use oauth2::url::form_urlencoded;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{UNAVAILABLE, valid_secret};

const PATH: &str = "/oauth/callback";
/// How long a rejected connection takes whatever its peer is still sending
/// before it is dropped.
const DRAIN: Duration = Duration::from_secs(1);

pub(super) struct Listener {
    socket: TcpListener,
    host: String,
}

impl Listener {
    pub(super) async fn bind() -> Result<Self, PresetError> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let host = socket.local_addr().map_err(|_| UNAVAILABLE)?.to_string();
        Ok(Self { socket, host })
    }

    pub(super) fn redirect_uri(&self) -> String {
        format!("http://{}{PATH}", self.host)
    }

    pub(super) async fn receive(
        self,
        state: &str,
        expected_issuer: &str,
        require_iss: bool,
    ) -> Result<(String, Option<String>), PresetError> {
        loop {
            let (mut stream, _) = self.socket.accept().await.map_err(|_| UNAVAILABLE)?;
            let result = timeout(
                Duration::from_secs(3),
                read_callback(&mut stream, &self.host, state, expected_issuer, require_iss),
            )
            .await
            .ok()
            .flatten();
            let reply = if result.is_some() {
                "HTTP/1.1 200 OK\r\n"
            } else {
                "HTTP/1.1 400 Bad Request\r\n"
            };
            let body = "Return to Holt to check the connection.";
            let response = format!(
                "{reply}Connection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            if let Some(result) = result {
                return result;
            }
            // A socket dropped over bytes it never read is reset, and on
            // Windows the reset discards the reply the peer has not read yet.
            // Finish the reply, then take the rest of the request.
            let _ = stream.shutdown().await;
            let _ = timeout(DRAIN, drain(&mut stream)).await;
        }
    }
}

/// Reads and discards until the peer closes or the read fails.
async fn drain(stream: &mut TcpStream) {
    let mut buffer = [0u8; 8192];
    while let Ok(count) = stream.read(&mut buffer).await {
        if count == 0 {
            break;
        }
    }
}

async fn read_callback(
    stream: &mut TcpStream,
    host: &str,
    state: &str,
    expected_issuer: &str,
    require_iss: bool,
) -> Option<Result<(String, Option<String>), PresetError>> {
    let mut buffer = [0u8; 8192];
    let mut used = 0;
    loop {
        let count = stream.read(&mut buffer[used..]).await.ok()?;
        if count == 0 {
            return None;
        }
        used += count;
        if buffer[(used - count).saturating_sub(3)..used]
            .windows(4)
            .any(|part| part == b"\r\n\r\n")
        {
            break;
        }
    }
    let request = std::str::from_utf8(&buffer[..used]).ok()?;
    let mut lines = request.split_once("\r\n\r\n")?.0.lines();
    let target = lines
        .next()?
        .strip_prefix("GET ")?
        .strip_suffix(" HTTP/1.1")?;
    let (path, query) = target.split_once('?')?;
    let mut hosts = lines.filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case("Host").then(|| value.trim())
    });
    if path != PATH || hosts.next()? != host || hosts.next().is_some() || query.contains('#') {
        return None;
    }
    let mut params = std::collections::HashMap::new();
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        if params.insert(name, value).is_some() {
            return None;
        }
    }
    if params.get("state")? != state {
        return None;
    }
    let iss = params.get("iss").map(|value| value.as_ref());
    if (require_iss && iss.is_none()) || iss.is_some_and(|value| value != expected_issuer) {
        return None;
    }
    let received_issuer = iss.map(str::to_owned);
    match (params.get("code"), params.get("error")) {
        (Some(code), None) if valid_secret(code) => Some(Ok((code.to_string(), received_issuer))),
        (None, Some(error)) => Some(Err(match error.as_ref() {
            "invalid_scope" | "insufficient_scope" => PresetError::PermissionDenied,
            "temporarily_unavailable" | "server_error" => PresetError::ConnectionFailed,
            _ => PresetError::AuthDenied,
        })),
        _ => None,
    }
}
