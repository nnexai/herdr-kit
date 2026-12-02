use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

use crate::model::WsMessage;

#[derive(Debug, Clone)]
pub struct ShareClient {
    base_url: String,
    token: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedUrl {
    host: String,
    port: u16,
    base_path: String,
}

impl ShareClient {
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Self {
        let url = base_url.into().trim().trim_end_matches('/').to_string();
        Self { base_url: url, token }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn parse_url(&self) -> Result<ParsedUrl> {
        let rest = self
            .base_url
            .strip_prefix("http://")
            .or_else(|| self.base_url.strip_prefix("ws://"))
            .context("prototype client supports http:// or ws:// URLs (terminate TLS at reverse proxy/tunnel for enterprise deployment)")?;
        let (host_port, base_path) = match rest.split_once('/') {
            Some((hp, p)) => (hp, format!("/{}", p.trim_end_matches('/'))),
            None => (rest, String::new()),
        };
        let (host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
            (h.to_string(), p.parse::<u16>().context("invalid port")?)
        } else {
            (host_port.to_string(), 80)
        };
        Ok(ParsedUrl {
            host,
            port,
            base_path,
        })
    }

    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let (status, body) = self.request("GET", path, None).await?;
        if !(200..300).contains(&status) {
            bail!(
                "GET {path} failed with HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        serde_json::from_slice(&body).with_context(|| format!("decode JSON from GET {path}"))
    }

    pub async fn get_text(&self, path: &str) -> Result<String> {
        let (status, body) = self.request("GET", path, None).await?;
        if !(200..300).contains(&status) {
            bail!(
                "GET {path} failed with HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(String::from_utf8_lossy(&body).to_string())
    }

    pub async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        payload: &B,
    ) -> Result<T> {
        let bytes = serde_json::to_vec(payload)?;
        let (status, body) = self.request("POST", path, Some(&bytes)).await?;
        if !(200..300).contains(&status) {
            bail!(
                "POST {path} failed with HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        serde_json::from_slice(&body).with_context(|| format!("decode JSON from POST {path}"))
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        json_body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>)> {
        let parsed = self.parse_url()?;
        let full_path = format!("{}{path}", parsed.base_path);
        let mut stream = TcpStream::connect((parsed.host.as_str(), parsed.port))
            .await
            .with_context(|| format!("connect to {}:{}", parsed.host, parsed.port))?;

        let body_bytes = json_body.unwrap_or(&[]);
        let mut req = format!(
            "{method} {full_path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nAccept: application/json\r\n",
            parsed.host, parsed.port
        );
        if let Some(tok) = &self.token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if json_body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body_bytes.len()
            ));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).await?;
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).await?;
        }
        stream.flush().await?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        parse_http_response(&raw)
    }

    pub fn ws_url(&self, handle: &str, machine: &str) -> Result<String> {
        let parsed = self.parse_url()?;
        let mut url = format!(
            "ws://{}:{}{}/ws?handle={}&machine={}",
            parsed.host,
            parsed.port,
            parsed.base_path,
            url_encode(handle),
            url_encode(machine),
        );
        if let Some(tok) = &self.token {
            url.push_str(&format!("&token={}", url_encode(tok)));
        }
        Ok(url)
    }

    /// Connect to the live WebSocket relay and invoke `on_event` for each incoming message.
    pub async fn connect_ws(
        &self,
        handle: &str,
        machine: &str,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    > {
        let url = self.ws_url(handle, machine)?;
        let (ws_stream, _) = tokio_tungstenite::connect_async(&url)
            .await
            .with_context(|| format!("connect WebSocket {url}"))?;
        Ok(ws_stream)
    }
}

pub async fn ws_send(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    msg: &WsMessage,
) -> Result<()> {
    let text = serde_json::to_string(msg)?;
    ws.send(Message::Text(text.into())).await?;
    Ok(())
}

pub async fn ws_recv(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Result<Option<WsMessage>> {
    while let Some(frame) = ws.next().await {
        match frame? {
            Message::Text(text) => {
                let msg: WsMessage = serde_json::from_str(text.as_str())?;
                return Ok(Some(msg));
            }
            Message::Close(_) => return Ok(None),
            _ => continue,
        }
    }
    Ok(None)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response (missing header terminator)")?;
    let header_bytes = &raw[..split + 4];
    let body_raw = &raw[split + 4..];

    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    resp.parse(header_bytes).context("parse HTTP response")?;
    let status = resp.code.context("missing HTTP status code")?;

    let mut is_chunked = false;
    for h in resp.headers {
        if h.name.eq_ignore_ascii_case("transfer-encoding")
            && String::from_utf8_lossy(h.value)
                .to_ascii_lowercase()
                .contains("chunked")
        {
            is_chunked = true;
        }
    }

    let body = if is_chunked {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };
    Ok((status, body))
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_str = std::str::from_utf8(&data[..pos])?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(len_str, 16).context("invalid chunk size")?;
        data = &data[pos + 2..];
        if len == 0 {
            break;
        }
        if data.len() < len {
            bail!("truncated chunked body");
        }
        out.extend_from_slice(&data[..len]);
        data = &data[len..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}
