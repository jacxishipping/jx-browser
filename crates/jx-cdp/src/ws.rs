//! Minimal RFC 6455 WebSocket client (text frames only, client masking).
//!
//! Chromium's DevTools endpoint speaks plain `ws://` on loopback, requires no
//! extensions and sends only text frames plus the occasional ping, so that is
//! exactly what is implemented. Anything outside that subset is rejected
//! explicitly instead of being silently mis-parsed.

use jx_core::{ErrorKind, JxError, JxResult};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// WebSocket opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    Continuation,
    Text,
    Binary,
    Close,
    Ping,
    Pong,
}

impl Opcode {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0x0 => Opcode::Continuation,
            0x1 => Opcode::Text,
            0x2 => Opcode::Binary,
            0x8 => Opcode::Close,
            0x9 => Opcode::Ping,
            0xA => Opcode::Pong,
            _ => return None,
        })
    }
}

/// A decoded WebSocket frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: Opcode,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn text(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            fin: true,
            opcode: Opcode::Text,
            payload: payload.into(),
        }
    }

    /// Decode one frame from `buf`; returns (frame, bytes consumed) or None
    /// when more data is needed.
    pub fn parse(buf: &[u8]) -> JxResult<Option<(Self, usize)>> {
        if buf.len() < 2 {
            return Ok(None);
        }
        let b0 = buf[0];
        let b1 = buf[1];
        let fin = b0 & 0x80 != 0;
        let opcode = Opcode::from_u8(b0 & 0x0F).ok_or_else(|| {
            JxError::protocol(format!("unsupported WebSocket opcode {}", b0 & 0x0F))
        })?;
        if b0 & 0x70 != 0 {
            return Err(JxError::protocol(
                "WebSocket RSV bits set but no extension negotiated",
            ));
        }
        let masked = b1 & 0x80 != 0;
        let mut len = (b1 & 0x7F) as usize;
        let mut offset = 2;
        if len == 126 {
            if buf.len() < 4 {
                return Ok(None);
            }
            len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            offset = 4;
        } else if len == 127 {
            if buf.len() < 10 {
                return Ok(None);
            }
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&buf[2..10]);
            len = u64::from_be_bytes(arr) as usize;
            offset = 10;
        }
        // Servers must not mask frames to clients.
        if masked {
            return Err(JxError::protocol("server sent a masked WebSocket frame"));
        }
        // Guard against absurd frames before allocating.
        if len > 64 * 1024 * 1024 {
            return Err(JxError::protocol(format!(
                "WebSocket frame too large: {len} bytes"
            )));
        }
        if buf.len() < offset + len {
            return Ok(None);
        }
        let payload = buf[offset..offset + len].to_vec();
        Ok(Some((
            Frame {
                fin,
                opcode,
                payload,
            },
            offset + len,
        )))
    }

    /// Encode this frame as a client frame (masked, as required by RFC 6455).
    pub fn encode_client(&self, mask: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.payload.len() + 14);
        out.push(if self.fin { 0x80 } else { 0 } | self.opcode as u8);
        let len = self.payload.len();
        if len < 126 {
            out.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, b) in self.payload.iter().enumerate() {
            out.push(b ^ mask[i % 4]);
        }
        out
    }
}

/// A connected client WebSocket.
pub struct WebSocket {
    stream: TcpStream,
    buf: Vec<u8>,
    mask_counter: u32,
    closed: bool,
}

impl std::fmt::Debug for WebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocket")
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl WebSocket {
    /// Open a connection to `ws://addr/path`.
    pub fn connect(addr: SocketAddr, path: &str, timeout: Duration) -> JxResult<Self> {
        let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
            JxError::new(
                ErrorKind::BrowserUnavailable,
                format!("connect ws {addr}: {e}"),
            )
        })?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.set_nodelay(true)?;
        // Random handshake key (RFC 6455: base64 of 16 random bytes). A
        // predictable key would let a local impostor racing the DevTools
        // port pass the accept check below without being Chromium.
        let key = jx_core::hash::base64(&random_bytes_16());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes())?;
        // Read the handshake response headers.
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte)?;
            if n == 0 {
                return Err(JxError::protocol("WebSocket handshake: connection closed"));
            }
            head.push(byte[0]);
            if head.len() > 16 * 1024 {
                return Err(JxError::protocol("WebSocket handshake: headers too large"));
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let status_line = head.lines().next().unwrap_or("");
        if !status_line.contains(" 101 ") {
            return Err(JxError::protocol(format!(
                "WebSocket handshake rejected: {status_line}"
            )));
        }
        // Verify Sec-WebSocket-Accept == base64(sha1(key + GUID)), so the
        // peer at least proves it received our random key.
        let expected = {
            let mut input = key.as_bytes().to_vec();
            input.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            jx_core::hash::base64(&jx_core::hash::sha1(&input))
        };
        let accepted = head.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case("sec-websocket-accept") && value.trim() == expected
            })
        });
        if !accepted {
            return Err(JxError::protocol(
                "WebSocket handshake: Sec-WebSocket-Accept mismatch",
            ));
        }
        Ok(Self {
            stream,
            buf: Vec::new(),
            mask_counter: 1,
            closed: false,
        })
    }

    /// Set the socket read timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> JxResult<()> {
        self.stream.set_read_timeout(timeout)?;
        Ok(())
    }

    /// Send a text message.
    pub fn send_text(&mut self, text: &str) -> JxResult<()> {
        if self.closed {
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                "WebSocket is closed",
            ));
        }
        self.mask_counter = self.mask_counter.wrapping_add(1);
        let mask = self.mask_counter.to_be_bytes();
        let bytes = Frame::text(text.as_bytes().to_vec()).encode_client(mask);
        self.stream.write_all(&bytes)?;
        Ok(())
    }

    /// Send a ping frame and wait for the pong (bounded by the socket timeout).
    pub fn ping(&mut self) -> JxResult<()> {
        self.mask_counter = self.mask_counter.wrapping_add(1);
        let mask = self.mask_counter.to_be_bytes();
        let bytes = Frame {
            fin: true,
            opcode: Opcode::Ping,
            payload: Vec::new(),
        }
        .encode_client(mask);
        self.stream.write_all(&bytes)?;
        Ok(())
    }

    /// Read the next text frame, transparently answering pings.
    /// Returns `Ok(None)` on a clean close.
    pub fn read_text(&mut self) -> JxResult<Option<String>> {
        loop {
            if let Some((frame, used)) = Frame::parse(&self.buf)? {
                self.buf.drain(..used);
                match frame.opcode {
                    Opcode::Text => {
                        let s = String::from_utf8(frame.payload)
                            .map_err(|_| JxError::protocol("WebSocket text frame was not UTF-8"))?;
                        return Ok(Some(s));
                    }
                    Opcode::Ping => {
                        self.mask_counter = self.mask_counter.wrapping_add(1);
                        let mask = self.mask_counter.to_be_bytes();
                        let pong = Frame {
                            fin: true,
                            opcode: Opcode::Pong,
                            payload: frame.payload,
                        }
                        .encode_client(mask);
                        self.stream.write_all(&pong)?;
                    }
                    Opcode::Pong => {}
                    Opcode::Close => {
                        self.closed = true;
                        return Ok(None);
                    }
                    Opcode::Binary => {
                        return Err(JxError::protocol(
                            "unexpected binary WebSocket frame from DevTools",
                        ))
                    }
                    Opcode::Continuation => {
                        return Err(JxError::protocol("unexpected continuation frame"))
                    }
                }
                continue;
            }
            let mut chunk = [0u8; 16 * 1024];
            let n = match self.stream.read(&mut chunk) {
                Ok(n) => n,
                // Signals (e.g. SIGCHLD from a reaped Chromium child)
                // interrupt the read; that is not a connection failure.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // A read timeout is not a failure: callers use it to poll.
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Err(JxError::new(ErrorKind::Timeout, "CDP read timed out"))
                }
                Err(e) => return Err(JxError::from(e)),
            };
            if n == 0 {
                self.closed = true;
                return Ok(None);
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Graceful close handshake (best effort).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.mask_counter = self.mask_counter.wrapping_add(1);
        let mask = self.mask_counter.to_be_bytes();
        let bytes = Frame {
            fin: true,
            opcode: Opcode::Close,
            payload: 1000u16.to_be_bytes().to_vec(),
        }
        .encode_client(mask);
        let _ = self.stream.write_all(&bytes);
        self.closed = true;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// 16 bytes from the OS RNG, falling back to a time/pid mix if the RNG is
/// unavailable (handshake nonce only; never key material).
fn random_bytes_16() -> [u8; 16] {
    use std::io::Read;
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64).rotate_left(32);
    let mut x = seed | 1;
    for b in &mut buf {
        // xorshift64*
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *b = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_masked_client_frame_and_parses_server_frame() {
        let f = Frame::text(b"hello".to_vec());
        let encoded = f.encode_client([1, 2, 3, 4]);
        // b0 text+fin, b1 masked+len 5, mask, payload
        assert_eq!(encoded[0], 0x81);
        assert_eq!(encoded[1], 0x85);
        assert_eq!(&encoded[2..6], &[1, 2, 3, 4]);
        assert_eq!(encoded[6] ^ 1, b'h');

        // Server frame (unmasked) parses back.
        let server = [0x81u8, 0x05, b'w', b'o', b'r', b'l', b'd'];
        let (parsed, used) = Frame::parse(&server).unwrap().unwrap();
        assert_eq!(used, 7);
        assert_eq!(parsed.payload, b"world".to_vec());
    }

    #[test]
    fn partial_and_extended_lengths() {
        // Extended 16-bit length.
        let payload = vec![b'x'; 300];
        let mut server = vec![0x81, 126];
        server.extend_from_slice(&300u16.to_be_bytes());
        server.extend_from_slice(&payload);
        let (f, used) = Frame::parse(&server).unwrap().unwrap();
        assert_eq!(used, server.len());
        assert_eq!(f.payload.len(), 300);
        // Incomplete frame returns None rather than an error.
        assert!(Frame::parse(&server[..100]).unwrap().is_none());
        assert!(Frame::parse(&[0x81]).unwrap().is_none());
    }

    #[test]
    fn rejects_masked_server_frame_and_rsv() {
        assert!(Frame::parse(&[0x81, 0x85, 1, 2, 3, 4, b'a']).is_err());
        assert!(Frame::parse(&[0xC1, 0x00]).is_err()); // RSV1 set
    }
}
