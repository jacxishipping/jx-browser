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
    // Upgrade/Connection/Sec-WebSocket-Accept all come from
    // upgrade_response; writing them twice makes strict clients
    // (Node `ws`, i.e. Puppeteer) reject the handshake.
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
    /// Final fragment of the message.
    pub fin: bool,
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
///
/// `buf` carries partial-frame bytes across calls: the event/screencast
/// loops poll with short read timeouts, and a frame split across a
/// timeout must resume parsing where it left off instead of
/// desynchronizing the stream. On `Timeout` error the partial bytes stay
/// in `buf` for the next call.
pub fn read_client_frame(
    reader: &mut impl Read,
    buf: &mut Vec<u8>,
) -> JxResult<Option<ClientFrame>> {
    read_client_frame_capped(reader, buf, MAX_FRAME)
}

/// Like [`read_client_frame`] with a caller-chosen frame cap. The CDP
/// proxy needs far more than the 1 MiB control-channel cap (large
/// `Runtime.evaluate` results, screenshots).
pub fn read_client_frame_capped(
    reader: &mut impl Read,
    buf: &mut Vec<u8>,
    max_frame: usize,
) -> JxResult<Option<ClientFrame>> {
    loop {
        if let Some(frame) = try_parse_frame(buf, max_frame)? {
            return Ok(Some(frame));
        }
        let mut chunk = [0u8; 8192];
        match reader.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                return Err(JxError::protocol("truncated WebSocket frame"));
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > max_frame + 14 {
                    return Err(JxError::protocol("WebSocket frame too large"));
                }
            }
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
}

/// Parse one complete frame from the front of `buf`, consuming it.
/// `Ok(None)` means more bytes are needed.
fn try_parse_frame(buf: &mut Vec<u8>, max_frame: usize) -> JxResult<Option<ClientFrame>> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = buf[0] & 0x0F;
    if buf[0] & 0x70 != 0 {
        return Err(JxError::protocol("WebSocket RSV bits set"));
    }
    if !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
        return Err(JxError::protocol(format!(
            "unknown WebSocket opcode {opcode:#x}"
        )));
    }
    let masked = buf[1] & 0x80 != 0;
    if !masked {
        return Err(JxError::protocol("client frame must be masked"));
    }
    let mut len = (buf[1] & 0x7F) as usize;
    let mut offset = 2usize;
    if len == 126 {
        if buf.len() < offset + 2 {
            return Ok(None);
        }
        len = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as usize;
        offset += 2;
    } else if len == 127 {
        if buf.len() < offset + 8 {
            return Ok(None);
        }
        let raw = u64::from_be_bytes(buf[offset..offset + 8].try_into().unwrap());
        if raw > max_frame as u64 {
            return Err(JxError::protocol(format!("frame too large: {raw} bytes")));
        }
        len = raw as usize;
        offset += 8;
    }
    if len > max_frame {
        return Err(JxError::protocol(format!("frame too large: {len} bytes")));
    }
    // Control frames must be unfragmented and at most 125 bytes (RFC 6455).
    if opcode >= 0x8 && (!fin || len > 125) {
        return Err(JxError::protocol("invalid WebSocket control frame"));
    }
    if buf.len() < offset + 4 + len {
        return Ok(None);
    }
    let mask: [u8; 4] = buf[offset..offset + 4].try_into().unwrap();
    offset += 4;
    let mut payload = buf[offset..offset + len].to_vec();
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    buf.drain(..offset + len);
    Ok(Some(ClientFrame {
        opcode,
        fin,
        payload,
    }))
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

pub use jx_core::hash::{base64, sha1};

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

    #[test]
    fn upgrade_response_has_single_upgrade_header() {
        // Duplicate Upgrade headers make Node `ws` (Puppeteer) reject
        // the handshake with "Invalid Upgrade header".
        let req = crate::http::Request {
            method: "GET".to_string(),
            path: "/cdp".to_string(),
            query_string: String::new(),
            headers: [
                ("host".to_string(), "localhost".to_string()),
                ("upgrade".to_string(), "websocket".to_string()),
                ("connection".to_string(), "Upgrade".to_string()),
                (
                    "sec-websocket-key".to_string(),
                    "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
                ),
                ("sec-websocket-version".to_string(), "13".to_string()),
            ]
            .into_iter()
            .collect(),
            body: Vec::new(),
            remote: None,
        };
        let resp = upgrade_response(&req).unwrap();
        let mut out = Vec::new();
        write_upgrade(&mut out, &resp).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("Upgrade:").count(), 1, "{text}");
        assert_eq!(text.matches("Connection:").count(), 1, "{text}");
        assert!(text.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}
