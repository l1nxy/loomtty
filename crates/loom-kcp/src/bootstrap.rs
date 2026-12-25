//! Upgrade handshake carried over the SSH stream.
//!
//! The client writes an [`UpgradeRequest`] (beginning with the 4-byte magic
//! `LKCP` in place of the usual `LOOM` ClientHello), the server answers
//! with an [`UpgradeReply`], and after punching the client sends one
//! Select byte: [`SELECT_KCP`] or [`SELECT_STREAM`]. All integers are
//! little-endian. Both messages carry a length field so a peer can skip a
//! body it does not understand.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::seal::SessionKey;

pub const MAGIC: [u8; 4] = *b"LKCP";
pub const VERSION: u8 = 1;
/// Largest body either side accepts.
pub const MAX_BODY: usize = 512;
pub const MAX_CANDIDATES: usize = 4;
const FAMILY_V4: u8 = 4;
const CANDIDATE_LEN: usize = 7;
/// Body length of an OK reply.
pub const REPLY_BODY_LEN: usize = 8 + 32 + 2 + 2 + 2 + 2 + 4;

/// Client chose the UDP path; the SSH stream is closed afterwards.
pub const SELECT_KCP: u8 = b'K';
/// Client stays on the SSH stream; a ClientHello follows.
pub const SELECT_STREAM: u8 = b'S';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeRequest {
    /// UDP endpoints of the client the server should punch toward.
    pub candidates: Vec<SocketAddrV4>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    Disabled = 1,
    Busy = 2,
    UnsupportedVersion = 3,
    Error = 4,
}

impl Status {
    fn from_u8(v: u8) -> Status {
        match v {
            0 => Status::Ok,
            1 => Status::Disabled,
            2 => Status::Busy,
            3 => Status::UnsupportedVersion,
            _ => Status::Error,
        }
    }
}

/// Session parameters chosen by the server (authoritative for both ends).
#[derive(Debug, Clone)]
pub struct SessionParams {
    pub session_id: u64,
    pub key: SessionKey,
    pub udp_port: u16,
    pub dup_delay_ms: u16,
    pub dup_max_bytes: u16,
    pub keepalive_ms: u16,
    pub dead_after_ms: u32,
}

#[derive(Debug, Clone)]
pub enum UpgradeReply {
    Ok(SessionParams),
    /// Any non-OK status: the server continues on the same stream and
    /// expects a ClientHello next.
    Refused(Status),
}

/// Outcome of reading a request whose magic has already been consumed.
#[derive(Debug)]
pub enum RequestRead {
    Request(UpgradeRequest),
    /// A request version this server does not speak; its body was skipped
    /// so the stream is positioned at the following ClientHello.
    UnsupportedVersion(u8),
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

pub fn encode_request(req: &UpgradeRequest) -> Vec<u8> {
    let n = req.candidates.len().min(MAX_CANDIDATES);
    let body_len = 2 + CANDIDATE_LEN * n;
    let mut out = Vec::with_capacity(4 + 1 + 2 + body_len);
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&(body_len as u16).to_le_bytes());
    out.push(0); // flags
    out.push(n as u8);
    for c in &req.candidates[..n] {
        out.push(FAMILY_V4);
        out.extend_from_slice(&c.ip().octets());
        out.extend_from_slice(&c.port().to_le_bytes());
    }
    out
}

fn parse_request_body(body: &[u8]) -> io::Result<UpgradeRequest> {
    if body.len() < 2 {
        return Err(invalid("upgrade request body truncated"));
    }
    let n = body[1] as usize;
    if n > MAX_CANDIDATES {
        return Err(invalid("too many upgrade candidates"));
    }
    if body.len() < 2 + CANDIDATE_LEN * n {
        return Err(invalid("upgrade candidates truncated"));
    }
    let mut candidates = Vec::with_capacity(n);
    for i in 0..n {
        let c = &body[2 + CANDIDATE_LEN * i..2 + CANDIDATE_LEN * (i + 1)];
        if c[0] != FAMILY_V4 {
            // Unknown families are skipped (forward compatible).
            continue;
        }
        let ip = Ipv4Addr::new(c[1], c[2], c[3], c[4]);
        let port = u16::from_le_bytes([c[5], c[6]]);
        candidates.push(SocketAddrV4::new(ip, port));
    }
    Ok(UpgradeRequest { candidates })
}

/// Read the rest of an UpgradeRequest after its 4-byte magic.
pub async fn read_request_after_magic<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<RequestRead> {
    let version = r.read_u8().await?;
    let body_len = r.read_u16_le().await? as usize;
    if body_len > MAX_BODY {
        return Err(invalid("upgrade request body too large"));
    }
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body).await?;
    if version != VERSION {
        return Ok(RequestRead::UnsupportedVersion(version));
    }
    parse_request_body(&body).map(RequestRead::Request)
}

/// Read a full UpgradeRequest including its magic (tests and tools).
pub async fn read_request<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<RequestRead> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).await?;
    if magic != MAGIC {
        return Err(invalid("bad upgrade magic"));
    }
    read_request_after_magic(r).await
}

pub fn encode_reply(reply: &UpgradeReply) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + REPLY_BODY_LEN);
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    match reply {
        UpgradeReply::Ok(p) => {
            out.push(Status::Ok as u8);
            out.extend_from_slice(&(REPLY_BODY_LEN as u16).to_le_bytes());
            out.extend_from_slice(&p.session_id.to_le_bytes());
            out.extend_from_slice(p.key.as_bytes());
            out.extend_from_slice(&p.udp_port.to_le_bytes());
            out.extend_from_slice(&p.dup_delay_ms.to_le_bytes());
            out.extend_from_slice(&p.dup_max_bytes.to_le_bytes());
            out.extend_from_slice(&p.keepalive_ms.to_le_bytes());
            out.extend_from_slice(&p.dead_after_ms.to_le_bytes());
        }
        UpgradeReply::Refused(status) => {
            out.push(*status as u8);
            out.extend_from_slice(&0u16.to_le_bytes());
        }
    }
    out
}

pub async fn write_reply<W: AsyncWrite + Unpin>(w: &mut W, reply: &UpgradeReply) -> io::Result<()> {
    let mut buf = encode_reply(reply);
    w.write_all(&buf).await?;
    // The key travelled through this buffer; wipe our copy.
    zeroize::Zeroize::zeroize(&mut buf);
    w.flush().await
}

pub async fn write_request<W: AsyncWrite + Unpin>(
    w: &mut W,
    req: &UpgradeRequest,
) -> io::Result<()> {
    w.write_all(&encode_request(req)).await?;
    w.flush().await
}

pub async fn read_reply<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<UpgradeReply> {
    let mut head = [0u8; 8];
    r.read_exact(&mut head).await?;
    if head[..4] != MAGIC {
        return Err(invalid("bad upgrade reply magic"));
    }
    if head[4] != VERSION {
        return Err(invalid("unsupported upgrade reply version"));
    }
    let status = Status::from_u8(head[5]);
    let body_len = u16::from_le_bytes([head[6], head[7]]) as usize;
    if body_len > MAX_BODY {
        return Err(invalid("upgrade reply body too large"));
    }
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body).await?;
    if status != Status::Ok {
        return Ok(UpgradeReply::Refused(status));
    }
    if body_len < REPLY_BODY_LEN {
        return Err(invalid("upgrade reply body truncated"));
    }
    let u16_at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
    let mut key = [0u8; 32];
    key.copy_from_slice(&body[8..40]);
    let params = SessionParams {
        session_id: u64::from_le_bytes(body[0..8].try_into().expect("8 bytes")),
        key: SessionKey::from_bytes(key),
        udp_port: u16_at(40),
        dup_delay_ms: u16_at(42),
        dup_max_bytes: u16_at(44),
        keepalive_ms: u16_at(46),
        dead_after_ms: u32::from_le_bytes(body[48..52].try_into().expect("4 bytes")),
    };
    key.iter_mut().for_each(|b| *b = 0);
    zeroize::Zeroize::zeroize(&mut body);
    Ok(UpgradeReply::Ok(params))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> SessionParams {
        SessionParams {
            session_id: 0x1122_3344_5566_7788,
            key: SessionKey::from_bytes([9; 32]),
            udp_port: 40000,
            dup_delay_ms: 15,
            dup_max_bytes: 300,
            keepalive_ms: 1000,
            dead_after_ms: 15000,
        }
    }

    #[tokio::test]
    async fn request_round_trip() {
        let req = UpgradeRequest {
            candidates: vec![
                "192.0.2.1:5000".parse().unwrap(),
                "10.0.0.2:6000".parse().unwrap(),
            ],
        };
        let bytes = encode_request(&req);
        let mut r = &bytes[..];
        match read_request(&mut r).await.unwrap() {
            RequestRead::Request(got) => assert_eq!(got, req),
            other => panic!("{other:?}"),
        }
        assert!(r.is_empty());
    }

    #[tokio::test]
    async fn reply_round_trip_ok_and_refused() {
        let bytes = encode_reply(&UpgradeReply::Ok(params()));
        let UpgradeReply::Ok(p) = read_reply(&mut &bytes[..]).await.unwrap() else {
            panic!("expected ok");
        };
        assert_eq!(p.session_id, 0x1122_3344_5566_7788);
        assert_eq!(p.key.as_bytes(), &[9; 32]);
        assert_eq!(
            (
                p.udp_port,
                p.dup_delay_ms,
                p.dup_max_bytes,
                p.keepalive_ms,
                p.dead_after_ms
            ),
            (40000, 15, 300, 1000, 15000)
        );
        for status in [Status::Disabled, Status::Busy, Status::UnsupportedVersion] {
            let bytes = encode_reply(&UpgradeReply::Refused(status));
            assert_eq!(bytes.len(), 8);
            match read_reply(&mut &bytes[..]).await.unwrap() {
                UpgradeReply::Refused(s) => assert_eq!(s, status),
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn truncated_input_is_an_error() {
        let bytes = encode_request(&UpgradeRequest {
            candidates: vec!["192.0.2.1:5000".parse().unwrap()],
        });
        for cut in 0..bytes.len() {
            assert!(read_request(&mut &bytes[..cut]).await.is_err(), "cut {cut}");
        }
        let reply = encode_reply(&UpgradeReply::Ok(params()));
        for cut in 0..reply.len() {
            assert!(read_reply(&mut &reply[..cut]).await.is_err(), "cut {cut}");
        }
    }

    #[tokio::test]
    async fn candidate_count_and_body_limits() {
        // n_candidates > 4
        let mut bytes = MAGIC.to_vec();
        bytes.push(VERSION);
        let body = [0u8, 5]
            .iter()
            .copied()
            .chain([0u8; 35])
            .collect::<Vec<_>>();
        bytes.extend_from_slice(&(body.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&body);
        assert!(read_request(&mut &bytes[..]).await.is_err());
        // body_len > 512
        let mut bytes = MAGIC.to_vec();
        bytes.push(VERSION);
        bytes.extend_from_slice(&513u16.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 513]);
        assert!(read_request(&mut &bytes[..]).await.is_err());
        // The encoder never emits more than four candidates.
        let many = UpgradeRequest {
            candidates: vec!["192.0.2.1:1".parse().unwrap(); 9],
        };
        let mut r = &encode_request(&many)[..];
        let RequestRead::Request(got) = read_request(&mut r).await.unwrap() else {
            panic!()
        };
        assert_eq!(got.candidates.len(), MAX_CANDIDATES);
    }

    #[tokio::test]
    async fn unknown_version_skips_body_and_leaves_stream_usable() {
        let mut bytes = MAGIC.to_vec();
        bytes.push(9);
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(b"xyz");
        bytes.extend_from_slice(b"LOOM-next");
        let mut r = &bytes[..];
        match read_request(&mut r).await.unwrap() {
            RequestRead::UnsupportedVersion(9) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(r, b"LOOM-next");
    }
}
