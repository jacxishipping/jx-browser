//! Minimal RFC 6455 WebSocket *server* side.
//!
//! The client half already lives in `jx-cdp` (masked frames, text only). This
//! module implements the mirror image for the API service: the HTTP upgrade
//! handshake (SHA-1 + base64 of the client key), unmasked server frames, and
//! parsing of masked client frames. No dependencies, matching the project's
//! style.

use crate::http::Response;
use jx_core::{JxError, JxResult};
use std::io::{Read, Write};

/// The RFC 6455 GUID appended to the client key.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Largest frame accepted from a client.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Compute `Sec-WebSocket-Accept` for a client key.
pub fn accept_key(client_key: &str) -> String {
    let mut input = client_key.trim().as_bytes().to_vec();
    input.extend_from_slice(GUID.as_bytes());
    base64(&sha1(&input))
}

/// Build the 101 Switching Protocols response for an upgrade request.
pub fn upgrade_response(req: &crate::http::Request) -> JxResult<Response> {
    if !req.is_websocket_upgrade() {
        return Err(JxError::invalid_argument("not a WebSocket upgrade request"));
    }
    let key = req
        .header("sec-websocket-key")
        .ok_or_else(|| JxError::invalid_argument("missing Sec-WebSocket-Key"))?;
    let version = req.header("sec-websocket-version").unwrap_or("13");
    if version != "13" {
        return Err(JxError::new(
            jx_core::ErrorKind::Unsupported,
            format!("unsupported WebSocket version {version}"),
        ));
    }
    let mut resp = Response::new(101, "text/plain", Vec::new());
    resp.headers
        .push(("Upgrade".to_string(), "websocket".to_string()));
    resp.headers
        .push(("Connection".to_string(), "Upgrade".to_string()));
    resp.headers
        .push(("Sec-WebSocket-Accept".to_string(), accept_key(key)));
    Ok(resp)
}

/// Write the handshake response manually (101 must not carry Content-Length).
pub fn write_upgrade(stream: &mut impl Write, resp: &Response) -> std::io::Result<()> {
    let mut out = Vec::new();
    out.extend_from_slice(b"HTTP/1.1 101 Switching Protocols\r\n");
    out.extend_from_slice(b"Upgrade: websocket\r\n");
    out.extend_from_slice(b"Connection: Upgrade\r\n");
    for (name, value) in &resp.headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    stream.write_all(&out)?;
    stream.flush()
}

/// One frame read from a client.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientFrame {
    /// Raw opcode (0x1 text, 0x8 close, 0x9 ping, 0xA pong, ...).
    pub opcode: u8,
    pub payload: Vec<u8>,
}

impl ClientFrame {
    pub fn text(&self) -> Option<&str> {
        if self.opcode == 0x1 {
            std::str::from_utf8(&self.payload).ok()
        } else {
            None
        }
    }
}

/// Read one client frame (handling the mandatory client mask).
/// Returns `None` on a clean close.
pub fn read_client_frame(reader: &mut impl Read) -> JxResult<Option<ClientFrame>> {
    let mut head = [0u8; 2];
    if !read_exact_optional(reader, &mut head)? {
        return Ok(None);
    }
    let opcode = head[0] & 0x0F;
    if head[0] & 0x70 != 0 {
        return Err(JxError::protocol("WebSocket RSV bits set"));
    }
    let masked = head[1] & 0x80 != 0;
    let mut len = (head[1] & 0x7F) as usize;
    if len == 126 {
        let mut b = [0u8; 2];
        reader
            .read_exact(&mut b)
            .map_err(|e| JxError::protocol(format!("read frame length: {e}")))?;
        len = u16::from_be_bytes(b) as usize;
    } else if len == 127 {
        let mut b = [0u8; 8];
        reader
            .read_exact(&mut b)
            .map_err(|e| JxError::protocol(format!("read frame length: {e}")))?;
        len = u64::from_be_bytes(b) as usize;
    }
    if len > MAX_FRAME {
        return Err(JxError::protocol(format!("frame too large: {len} bytes")));
    }
    if !masked {
        return Err(JxError::protocol("client frame must be masked"));
    }
    let mut mask = [0u8; 4];
    reader
        .read_exact(&mut mask)
        .map_err(|e| JxError::protocol(format!("read mask: {e}")))?;
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| JxError::protocol(format!("read payload: {e}")))?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    Ok(Some(ClientFrame { opcode, payload }))
}

/// Send a text frame.
pub fn write_text(writer: &mut impl Write, text: &str) -> JxResult<()> {
    write_frame(writer, 0x1, text.as_bytes())
}

/// Send a ping.
pub fn write_ping(writer: &mut impl Write) -> JxResult<()> {
    write_frame(writer, 0x9, b"")
}

/// Send a binary frame.
pub fn write_binary(writer: &mut impl Write, data: &[u8]) -> JxResult<()> {
    write_frame(writer, 0x2, data)
}

/// Send a close frame.
pub fn write_close(writer: &mut impl Write) -> JxResult<()> {
    write_frame(writer, 0x8, &[])
}

fn write_frame(writer: &mut impl Write, opcode: u8, payload: &[u8]) -> JxResult<()> {
    let frame = encode_server_frame(opcode, payload);
    writer
        .write_all(&frame)
        .and_then(|_| writer.flush())
        .map_err(|e| JxError::internal(format!("write WebSocket frame: {e}")))
}

/// Encode an unmasked server frame.
pub fn encode_server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    let len = payload.len();
    if len < 126 {
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

fn read_exact_optional(stream: &mut impl Read, buf: &mut [u8]) -> JxResult<bool> {
    let mut read = 0;
    while read < buf.len() {
        match stream.read(&mut buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(false);
                }
                return Err(JxError::protocol("truncated WebSocket frame"));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(JxError::new(
                    jx_core::ErrorKind::Timeout,
                    "websocket read timed out",
                ))
            }
            Err(e) => return Err(JxError::protocol(format!("read frame: {e}"))),
        }
    }
    Ok(true)
}

/// SHA-1 (FIPS 180-4). Only used for the handshake key.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// Standard base64 with padding.
pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_example() {
        // From RFC 6455 section 1.3.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        // Multi-block input.
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn server_frames_are_unmasked_and_length_correct() {
        let short = encode_server_frame(0x1, b"hi");
        assert_eq!(short, vec![0x81, 0x02, b'h', b'i']);

        let payload = vec![b'x'; 300];
        let long = encode_server_frame(0x1, &payload);
        assert_eq!(long[0], 0x81);
        assert_eq!(long[1], 126);
        assert_eq!(u16::from_be_bytes([long[2], long[3]]) as usize, 300);
        assert_eq!(long.len(), 4 + 300);
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}
