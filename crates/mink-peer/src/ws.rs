use crate::transport::BoxedIo;
use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;

const OP_CONT: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BIN: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

pub fn ws_accept_key(sec_ws_key: &str) -> String {
    let mut input = Vec::with_capacity(sec_ws_key.len() + WS_GUID.len());
    input.extend_from_slice(sec_ws_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, &input);
    base64::engine::general_purpose::STANDARD.encode(hash.as_ref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

pub struct HttpUpgradeRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub leftover: Vec<u8>,
}

impl HttpUpgradeRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub async fn ws_server_read_request<S>(io: &mut S) -> Result<HttpUpgradeRequest>
where
    S: AsyncRead + Unpin,
{
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(pos) = find_header_end(&buf) {
                return Ok::<_, anyhow::Error>(pos);
            }
            ensure!(buf.len() < MAX_HTTP_HEADER_BYTES, "HTTP header too large");
            let n = io.read(&mut tmp).await?;
            if n == 0 {
                bail!("unexpected EOF reading HTTP request");
            }
            let take = n.min(MAX_HTTP_HEADER_BYTES - buf.len());
            buf.extend_from_slice(&tmp[..take]);
            if let Some(pos) = find_header_end(&buf) {
                return Ok(pos);
            }
        }
    })
    .await??;

    let head = std::str::from_utf8(&buf[..header_end]).context("invalid HTTP headers")?;
    let mut lines = head.split("\r\n");
    let req_line = lines.next().context("missing request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().context("missing method")?.to_owned();
    let path = parts.next().context("missing path")?.to_owned();
    let version = parts.next().context("missing HTTP version")?;
    ensure!(version == "HTTP/1.1", "unsupported HTTP version");
    ensure!(parts.next().is_none(), "malformed request line");

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once(':').context("malformed header")?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
    }
    let leftover = buf[header_end + 4..].to_vec();
    Ok(HttpUpgradeRequest {
        method,
        path,
        headers,
        leftover,
    })
}

pub async fn write_http_response<S>(io: &mut S, status: u16, reason: &str, body: &str) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    io.write_all(resp.as_bytes()).await?;
    io.flush().await?;
    Ok(())
}

pub async fn ws_server_upgrade<S>(mut io: S, req: &HttpUpgradeRequest) -> Result<WsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ensure!(req.method == "GET", "websocket upgrade requires GET");
    ensure!(
        req.header("sec-websocket-version") == Some("13"),
        "unsupported websocket version"
    );
    let key = req
        .header("sec-websocket-key")
        .context("missing sec-websocket-key")?;
    ensure!(
        !key.is_empty() && key.len() <= 64,
        "invalid sec-websocket-key"
    );
    let accept = ws_accept_key(key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    io.write_all(resp.as_bytes()).await?;
    io.flush().await?;
    Ok(WsStream {
        reader: WsReader {
            io,
            expect_masked: true,
            buf: req.leftover.clone(),
        },
        is_client: false,
        closed: false,
    })
}

pub async fn ws_client_handshake<S>(
    mut io: S,
    host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> Result<WsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ensure!(!has_ctl(host) && !has_ctl(path), "invalid header value");
    let mut raw_key = [0u8; 16];
    SystemRandom::new()
        .fill(&mut raw_key)
        .map_err(|_| anyhow::anyhow!("rng failed"))?;
    let ws_key = base64::engine::general_purpose::STANDARD.encode(raw_key);
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    for (k, v) in extra_headers {
        ensure!(!has_ctl(k) && !has_ctl(v), "invalid header");
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    io.write_all(req.as_bytes()).await?;
    io.flush().await?;

    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(pos) = find_header_end(&buf) {
                return Ok::<_, anyhow::Error>(pos);
            }
            ensure!(buf.len() < MAX_HTTP_HEADER_BYTES, "HTTP response too large");
            let n = io.read(&mut tmp).await?;
            if n == 0 {
                bail!("unexpected EOF during websocket handshake");
            }
            let take = n.min(MAX_HTTP_HEADER_BYTES - buf.len());
            buf.extend_from_slice(&tmp[..take]);
            if let Some(pos) = find_header_end(&buf) {
                return Ok(pos);
            }
        }
    })
    .await??;

    let head = std::str::from_utf8(&buf[..header_end]).context("invalid HTTP response")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().context("missing status line")?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .context("invalid status code")?;
    ensure!(
        status_code == 101,
        "websocket rejected with HTTP {status_code}"
    );

    let mut accept_ok = false;
    let expected_accept = ws_accept_key(&ws_key);
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("sec-websocket-accept")
        {
            accept_ok = v.trim() == expected_accept;
        }
    }
    ensure!(accept_ok, "invalid Sec-WebSocket-Accept");
    let leftover = buf[header_end + 4..].to_vec();
    Ok(WsStream {
        reader: WsReader {
            io,
            expect_masked: false,
            buf: leftover,
        },
        is_client: true,
        closed: false,
    })
}

fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

struct WsReader<R> {
    io: R,
    expect_masked: bool,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> WsReader<R> {
    async fn read_exact_buf(&mut self, dst: &mut [u8]) -> Result<()> {
        let mut off = 0;
        if !self.buf.is_empty() {
            let take = dst.len().min(self.buf.len());
            dst[..take].copy_from_slice(&self.buf[..take]);
            self.buf.drain(..take);
            off = take;
        }
        if off < dst.len() {
            self.io.read_exact(&mut dst[off..]).await?;
        }
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<(bool, u8, Vec<u8>)> {
        let mut head = [0u8; 2];
        self.read_exact_buf(&mut head).await?;
        let fin = (head[0] & 0x80) != 0;
        let rsv = head[0] & 0x70;
        ensure!(rsv == 0, "unsupported websocket RSV bits");
        let opcode = head[0] & 0x0F;
        let masked = (head[1] & 0x80) != 0;
        ensure!(masked == self.expect_masked, "invalid websocket mask bit");
        let len7 = head[1] & 0x7F;
        let len = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let mut ext = [0u8; 2];
                self.read_exact_buf(&mut ext).await?;
                u16::from_be_bytes(ext) as usize
            }
            _ => {
                let mut ext = [0u8; 8];
                self.read_exact_buf(&mut ext).await?;
                let v = u64::from_be_bytes(ext);
                ensure!(v <= MAX_WS_FRAME_BYTES as u64, "websocket frame too large");
                v as usize
            }
        };
        ensure!(len <= MAX_WS_FRAME_BYTES, "websocket frame too large");
        if opcode >= 0x8 {
            ensure!(fin && len <= 125, "invalid websocket control frame");
        }
        let mask = if masked {
            let mut m = [0u8; 4];
            self.read_exact_buf(&mut m).await?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.read_exact_buf(&mut payload).await?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
        }
        Ok((fin, opcode, payload))
    }
}

async fn write_ws_frame<W: AsyncWrite + Unpin>(
    io: &mut W,
    is_client: bool,
    opcode: u8,
    payload: &[u8],
) -> Result<()> {
    ensure!(payload.len() <= MAX_WS_FRAME_BYTES, "frame too large");
    let mut header = Vec::with_capacity(14 + payload.len());
    header.push(0x80 | opcode);
    let mask_bit = if is_client { 0x80 } else { 0x00 };
    if payload.len() <= 125 {
        header.push(mask_bit | (payload.len() as u8));
    } else if payload.len() <= 65535 {
        header.push(mask_bit | 126);
        header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        header.push(mask_bit | 127);
        header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    if is_client {
        let mut mask = [0u8; 4];
        SystemRandom::new()
            .fill(&mut mask)
            .map_err(|_| anyhow::anyhow!("rng failed"))?;
        header.extend_from_slice(&mask);
        let start = header.len();
        header.extend_from_slice(payload);
        for (i, b) in header[start..].iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    } else {
        header.extend_from_slice(payload);
    }
    io.write_all(&header).await?;
    io.flush().await?;
    Ok(())
}

pub struct WsStream<S> {
    reader: WsReader<S>,
    is_client: bool,
    closed: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        write_ws_frame(
            &mut self.reader.io,
            self.is_client,
            OP_TEXT,
            text.as_bytes(),
        )
        .await
    }

    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        write_ws_frame(&mut self.reader.io, self.is_client, OP_BIN, data).await
    }

    pub async fn send_ping(&mut self, data: &[u8]) -> Result<()> {
        ensure!(data.len() <= 125, "ping too large");
        write_ws_frame(&mut self.reader.io, self.is_client, OP_PING, data).await
    }

    pub async fn send_close(&mut self) -> Result<()> {
        if !self.closed {
            self.closed = true;
            let _ = write_ws_frame(&mut self.reader.io, self.is_client, OP_CLOSE, &[]).await;
        }
        Ok(())
    }

    pub async fn recv_message(&mut self) -> Result<WsMessage> {
        let mut frag_opcode: Option<u8> = None;
        let mut frag_buf: Vec<u8> = Vec::new();
        loop {
            let (fin, opcode, payload) = match self.reader.read_frame().await {
                Ok(frame) => frame,
                Err(_) if self.closed => return Ok(WsMessage::Close),
                Err(e) => return Err(e),
            };
            match opcode {
                OP_PING => {
                    write_ws_frame(&mut self.reader.io, self.is_client, OP_PONG, &payload).await?;
                }
                OP_PONG => {}
                OP_CLOSE => {
                    if !self.closed {
                        self.closed = true;
                        let _ = write_ws_frame(&mut self.reader.io, self.is_client, OP_CLOSE, &[])
                            .await;
                    }
                    return Ok(WsMessage::Close);
                }
                OP_TEXT | OP_BIN => {
                    ensure!(frag_opcode.is_none(), "interleaved websocket data frame");
                    if fin {
                        return if opcode == OP_TEXT {
                            Ok(WsMessage::Text(String::from_utf8(payload)?))
                        } else {
                            Ok(WsMessage::Binary(payload))
                        };
                    }
                    frag_opcode = Some(opcode);
                    frag_buf = payload;
                }
                OP_CONT => {
                    let op = frag_opcode.context("unexpected continuation frame")?;
                    ensure!(
                        frag_buf.len() + payload.len() <= MAX_WS_FRAME_BYTES,
                        "fragmented message too large"
                    );
                    frag_buf.extend_from_slice(&payload);
                    if fin {
                        let data = std::mem::take(&mut frag_buf);
                        return if op == OP_TEXT {
                            Ok(WsMessage::Text(String::from_utf8(data)?))
                        } else {
                            Ok(WsMessage::Binary(data))
                        };
                    }
                }
                _ => bail!("unsupported websocket opcode {opcode}"),
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> WsStream<S> {
    pub fn split_control(self) -> (WsControlReader<S>, WsControlWriter<S>) {
        let is_client = self.is_client;
        let expect_masked = self.reader.expect_masked;
        let buf = self.reader.buf;
        let (r, w) = tokio::io::split(self.reader.io);
        (
            WsControlReader {
                reader: WsReader {
                    io: r,
                    expect_masked,
                    buf,
                },
            },
            WsControlWriter { io: w, is_client },
        )
    }

    pub fn into_byte_stream(self) -> BoxedIo {
        let is_client = self.is_client;
        let expect_masked = self.reader.expect_masked;
        let buf = self.reader.buf;
        let (r, mut w) = tokio::io::split(self.reader.io);
        let mut ws_reader = WsReader {
            io: r,
            expect_masked,
            buf,
        };

        let (app_io, pump_io) = tokio::io::duplex(128 * 1024);
        let (mut pump_read, mut pump_write) = tokio::io::split(pump_io);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<(u8, Vec<u8>)>(16);

        tokio::spawn(async move {
            let mut frag_op: Option<u8> = None;
            let mut frag_buf: Vec<u8> = Vec::new();
            loop {
                let Ok((fin, op, payload)) = ws_reader.read_frame().await else {
                    break;
                };
                match op {
                    OP_PING => {
                        if ctrl_tx.send((OP_PONG, payload)).await.is_err() {
                            break;
                        }
                    }
                    OP_PONG => {}
                    OP_CLOSE => {
                        let _ = ctrl_tx.send((OP_CLOSE, Vec::new())).await;
                        break;
                    }
                    OP_BIN => {
                        if frag_op.is_some() {
                            break;
                        }
                        if fin {
                            if pump_write.write_all(&payload).await.is_err() {
                                break;
                            }
                        } else {
                            frag_op = Some(OP_BIN);
                            frag_buf = payload;
                        }
                    }
                    OP_CONT if frag_op == Some(OP_BIN) => {
                        if frag_buf.len() + payload.len() > MAX_WS_FRAME_BYTES {
                            break;
                        }
                        frag_buf.extend_from_slice(&payload);
                        if fin {
                            let data = std::mem::take(&mut frag_buf);
                            frag_op = None;
                            if pump_write.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                    }
                    _ => break,
                }
            }
            let _ = pump_write.shutdown().await;
        });

        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            let mut remote_closed = false;
            let mut ctrl_open = true;
            loop {
                if remote_closed {
                    match tokio::time::timeout(Duration::from_millis(250), pump_read.read(&mut buf))
                        .await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                            let _ = write_ws_frame(&mut w, is_client, OP_CLOSE, &[]).await;
                            break;
                        }
                        Ok(Ok(n)) => {
                            if write_ws_frame(&mut w, is_client, OP_BIN, &buf[..n])
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    continue;
                }
                tokio::select! {
                    biased;
                    ctrl = ctrl_rx.recv(), if ctrl_open => {
                        match ctrl {
                            Some((OP_CLOSE, _)) | None => {
                                remote_closed = true;
                                if ctrl.is_none() {
                                    ctrl_open = false;
                                }
                            }
                            Some((op, data)) => {
                                if write_ws_frame(&mut w, is_client, op, &data).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    read = pump_read.read(&mut buf) => {
                        match read {
                            Ok(0) => {
                                let _ = write_ws_frame(&mut w, is_client, OP_CLOSE, &[]).await;
                                break;
                            }
                            Ok(n) => {
                                if write_ws_frame(&mut w, is_client, OP_BIN, &buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            let _ = w.shutdown().await;
        });

        Box::new(app_io)
    }
}

pub struct WsControlReader<S> {
    reader: WsReader<tokio::io::ReadHalf<S>>,
}

pub struct WsControlWriter<S> {
    io: tokio::io::WriteHalf<S>,
    is_client: bool,
}

impl<S: AsyncRead + Unpin> WsControlReader<S> {
    pub async fn recv_binary(
        &mut self,
        pong_tx: &mpsc::Sender<Vec<u8>>,
    ) -> Result<Option<Vec<u8>>> {
        self.recv_binary_with_activity(pong_tx, || {}).await
    }

    pub async fn recv_binary_with_activity<F: Fn()>(
        &mut self,
        pong_tx: &mpsc::Sender<Vec<u8>>,
        on_activity: F,
    ) -> Result<Option<Vec<u8>>> {
        let mut frag = false;
        let mut buf = Vec::new();
        loop {
            let (fin, op, payload) = self.reader.read_frame().await?;
            match op {
                OP_PING => {
                    on_activity();
                    let _ = pong_tx.try_send(payload);
                }
                OP_PONG => {
                    on_activity();
                }
                OP_CLOSE => return Ok(None),
                OP_BIN => {
                    on_activity();
                    ensure!(!frag, "interleaved binary frame");
                    if fin {
                        return Ok(Some(payload));
                    }
                    frag = true;
                    buf = payload;
                }
                OP_CONT if frag => {
                    on_activity();
                    ensure!(buf.len() + payload.len() <= MAX_WS_FRAME_BYTES, "too large");
                    buf.extend_from_slice(&payload);
                    if fin {
                        return Ok(Some(std::mem::take(&mut buf)));
                    }
                }
                _ => bail!("unexpected websocket opcode {op}"),
            }
        }
    }

    pub async fn recv_text(&mut self, pong_tx: &mpsc::Sender<Vec<u8>>) -> Result<Option<String>> {
        self.recv_text_inner(pong_tx, None, |_| {}).await
    }

    /// Reads the next text message while enforcing `idle_timeout` per received WebSocket frame
    /// so control-plane `OP_PING`/`OP_PONG` frames reset the idle deadline.
    pub async fn recv_text_with_timeout(
        &mut self,
        pong_tx: &mpsc::Sender<Vec<u8>>,
        idle_timeout: Duration,
    ) -> Result<Option<String>> {
        self.recv_text_inner(pong_tx, Some(idle_timeout), |_| {})
            .await
    }

    /// Same as [`Self::recv_text_with_timeout`] while forwarding received `OP_PONG` payloads
    /// to `on_pong` for passive control-plane RTT measurement.
    pub async fn recv_text_with_timeout_and_pong<F: FnMut(Vec<u8>)>(
        &mut self,
        pong_tx: &mpsc::Sender<Vec<u8>>,
        idle_timeout: Duration,
        on_pong: F,
    ) -> Result<Option<String>> {
        self.recv_text_inner(pong_tx, Some(idle_timeout), on_pong)
            .await
    }

    async fn recv_text_inner<F: FnMut(Vec<u8>)>(
        &mut self,
        pong_tx: &mpsc::Sender<Vec<u8>>,
        idle_timeout: Option<Duration>,
        mut on_pong: F,
    ) -> Result<Option<String>> {
        let mut frag = false;
        let mut buf = Vec::new();
        loop {
            let (fin, op, payload) = match idle_timeout {
                Some(dur) => tokio::time::timeout(dur, self.reader.read_frame())
                    .await
                    .context("control idle timeout")??,
                None => self.reader.read_frame().await?,
            };
            match op {
                OP_PING => {
                    let _ = pong_tx.try_send(payload);
                }
                OP_PONG => {
                    on_pong(payload);
                }
                OP_CLOSE => return Ok(None),
                OP_TEXT => {
                    ensure!(!frag, "interleaved text frame");
                    if fin {
                        return Ok(Some(String::from_utf8(payload)?));
                    }
                    frag = true;
                    buf = payload;
                }
                OP_CONT if frag => {
                    ensure!(buf.len() + payload.len() <= MAX_WS_FRAME_BYTES, "too large");
                    buf.extend_from_slice(&payload);
                    if fin {
                        return Ok(Some(String::from_utf8(std::mem::take(&mut buf))?));
                    }
                }
                _ => bail!("unexpected websocket opcode {op}"),
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> WsControlWriter<S> {
    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        write_ws_frame(&mut self.io, self.is_client, OP_BIN, data).await
    }

    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        write_ws_frame(&mut self.io, self.is_client, OP_TEXT, text.as_bytes()).await
    }

    pub async fn send_ping(&mut self, data: &[u8]) -> Result<()> {
        write_ws_frame(&mut self.io, self.is_client, OP_PING, data).await
    }

    pub async fn send_pong(&mut self, data: &[u8]) -> Result<()> {
        write_ws_frame(&mut self.io, self.is_client, OP_PONG, data).await
    }

    pub async fn send_close(&mut self) -> Result<()> {
        write_ws_frame(&mut self.io, self.is_client, OP_CLOSE, &[]).await
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.io.shutdown().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn handshake_text_binary_ping_pong_and_byte_stream() -> Result<()> {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut c_ws, mut s_ws) = tokio::try_join!(
            ws_client_handshake(
                client_io,
                "relay.local",
                "/v1/control",
                &[("Authorization", "Bearer abc")]
            ),
            async {
                let mut io = server_io;
                let req = ws_server_read_request(&mut io).await?;
                assert_eq!(req.path, "/v1/control");
                assert_eq!(req.header("authorization"), Some("Bearer abc"));
                ws_server_upgrade(io, &req).await
            }
        )?;

        c_ws.send_ping(b"hi").await?;
        c_ws.send_text("hello relay").await?;
        assert_eq!(
            s_ws.recv_message().await?,
            WsMessage::Text("hello relay".into())
        );
        s_ws.send_binary(b"\x01\x02\x03").await?;
        assert_eq!(c_ws.recv_message().await?, WsMessage::Binary(vec![1, 2, 3]));
        c_ws.send_close().await?;
        assert_eq!(s_ws.recv_message().await?, WsMessage::Close);

        // ByteStream adapter over duplex handles 256 KiB bidirectional transfer.
        let (a_io, b_io) = tokio::io::duplex(64 * 1024);
        let (a_ws, b_ws) = tokio::try_join!(
            ws_client_handshake(a_io, "relay.local", "/v1/bridge/1", &[]),
            async {
                let mut io = b_io;
                let req = ws_server_read_request(&mut io).await?;
                ws_server_upgrade(io, &req).await
            }
        )?;
        let mut a_stream = a_ws.into_byte_stream();
        let mut b_stream = b_ws.into_byte_stream();
        let payload = vec![0x7Cu8; 256 * 1024];
        let p2 = payload.clone();
        let server_echo = tokio::spawn(async move {
            let mut got = vec![0u8; p2.len()];
            b_stream.read_exact(&mut got).await.unwrap();
            assert_eq!(got, p2);
            b_stream.write_all(&got).await.unwrap();
            b_stream.flush().await.unwrap();
        });
        a_stream.write_all(&payload).await?;
        a_stream.flush().await?;
        let mut back = vec![0u8; payload.len()];
        a_stream.read_exact(&mut back).await?;
        assert_eq!(back, payload);
        a_stream.shutdown().await?;
        server_echo.await?;
        Ok(())
    }

    #[tokio::test]
    async fn server_rejects_unmasked_client_frame() -> Result<()> {
        let (client_io, server_io) = tokio::io::duplex(8 * 1024);
        let (c_ws, mut s_ws) = tokio::try_join!(
            ws_client_handshake(client_io, "relay.local", "/v1/control", &[]),
            async {
                let mut io = server_io;
                let req = ws_server_read_request(&mut io).await?;
                ws_server_upgrade(io, &req).await
            }
        )?;
        // Send raw unmasked frame from client side: server must reject.
        let mut raw_client = c_ws.reader.io;
        raw_client.write_all(&[0x81, 0x02, b'h', b'i']).await?;
        assert!(s_ws.recv_message().await.is_err());
        Ok(())
    }
}
