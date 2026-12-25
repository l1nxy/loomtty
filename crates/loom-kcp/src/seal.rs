//! Datagram sealing: ChaCha20-Poly1305 with per-direction packet numbers.
//!
//! ```text
//! offset  size  field
//! 0       1     version       = 1
//! 1       8     session_id    u64 LE
//! 9       8     packet_number u64 LE, per direction, starts at 1
//! 17      n     ciphertext    (kind u8 || body)
//! 17+n    16    tag
//! ```
//!
//! Nonce = direction (u32 LE) || packet_number (u64 LE); AAD = header.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use zeroize::Zeroize;

use crate::replay::ReplayWindow;

pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 17;
pub const TAG_LEN: usize = 16;
/// Header + kind byte + tag.
pub const OVERHEAD: usize = HEADER_LEN + 1 + TAG_LEN;
/// Largest datagram either side sends (safe under common path MTUs,
/// including VPN encapsulation).
pub const MAX_DATAGRAM: usize = 1200;
/// KCP MTU so a KCP output buffer plus sealing fits one datagram.
pub const KCP_MTU: usize = MAX_DATAGRAM - OVERHEAD;
/// A sender that reaches this packet number closes the session.
pub const MAX_PACKET_NUMBER: u64 = 1 << 62;

/// Packet kinds, carried inside the ciphertext.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Data = 1,
    Ping = 2,
    Pong = 3,
    Close = 4,
}

impl Kind {
    pub fn from_u8(v: u8) -> Option<Kind> {
        match v {
            1 => Some(Kind::Data),
            2 => Some(Kind::Ping),
            3 => Some(Kind::Pong),
            4 => Some(Kind::Close),
            _ => None,
        }
    }
}

/// Direction label mixed into the nonce, so the two directions never share
/// a nonce and a reflected datagram fails authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Direction {
    ClientToServer = 1,
    ServerToClient = 2,
}

impl Direction {
    pub fn reverse(self) -> Direction {
        match self {
            Direction::ClientToServer => Direction::ServerToClient,
            Direction::ServerToClient => Direction::ClientToServer,
        }
    }
}

/// 256-bit session key, wiped on drop. Never logged.
#[derive(Clone)]
pub struct SessionKey([u8; 32]);

impl SessionKey {
    /// A fresh key from the OS CSPRNG.
    pub fn generate() -> std::io::Result<SessionKey> {
        let mut k = [0u8; 32];
        getrandom::fill(&mut k).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(SessionKey(k))
    }

    pub fn from_bytes(bytes: [u8; 32]) -> SessionKey {
        SessionKey(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn cipher(&self) -> ChaCha20Poly1305 {
        ChaCha20Poly1305::new(Key::from_slice(&self.0))
    }
}

impl Drop for SessionKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionKey(..)")
    }
}

/// Session id and packet number of a datagram, if its framing is valid.
/// Cheap (no crypto); used by the hub to route datagrams.
pub fn peek_header(datagram: &[u8]) -> Option<(u64, u64)> {
    if datagram.len() < OVERHEAD || datagram[0] != VERSION {
        return None;
    }
    let sid = u64::from_le_bytes(datagram[1..9].try_into().ok()?);
    let pn = u64::from_le_bytes(datagram[9..17].try_into().ok()?);
    Some((sid, pn))
}

fn nonce(dir: Direction, pn: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&(dir as u32).to_le_bytes());
    n[4..].copy_from_slice(&pn.to_le_bytes());
    n
}

#[derive(Debug, PartialEq, Eq)]
pub enum SealError {
    /// The packet number space is used up; the session must end.
    Exhausted,
    /// Body larger than a datagram can carry.
    TooLarge,
}

/// Sending half: seals datagrams for one direction.
pub struct Sealer {
    cipher: ChaCha20Poly1305,
    sid: u64,
    dir: Direction,
    next_pn: u64,
}

impl Sealer {
    pub fn new(key: &SessionKey, sid: u64, dir: Direction) -> Sealer {
        Sealer {
            cipher: key.cipher(),
            sid,
            dir,
            next_pn: 1,
        }
    }

    /// Packet number the next datagram will use.
    pub fn next_packet_number(&self) -> u64 {
        self.next_pn
    }

    pub fn seal(&mut self, kind: Kind, body: &[u8]) -> Result<Vec<u8>, SealError> {
        if self.next_pn >= MAX_PACKET_NUMBER {
            return Err(SealError::Exhausted);
        }
        if OVERHEAD + body.len() > MAX_DATAGRAM {
            return Err(SealError::TooLarge);
        }
        let pn = self.next_pn;
        self.next_pn += 1;
        let mut out = Vec::with_capacity(OVERHEAD + body.len());
        out.push(VERSION);
        out.extend_from_slice(&self.sid.to_le_bytes());
        out.extend_from_slice(&pn.to_le_bytes());
        out.push(kind as u8);
        out.extend_from_slice(body);
        let (header, payload) = out.split_at_mut(HEADER_LEN);
        let tag = self
            .cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce(self.dir, pn)), header, payload)
            .map_err(|_| SealError::TooLarge)?;
        out.extend_from_slice(tag.as_slice());
        Ok(out)
    }
}

/// A successfully opened datagram.
#[derive(Debug)]
pub struct Opened {
    pub pn: u64,
    pub kind: Kind,
    pub body: Vec<u8>,
    /// True when `pn` is higher than every packet number seen before (the
    /// roaming rule only follows such datagrams).
    pub newest: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    Malformed,
    WrongSession,
    Replayed,
    Unauthenticated,
    UnknownKind,
}

/// Receiving half: authenticates datagrams from the peer's direction and
/// rejects replays.
pub struct Opener {
    cipher: ChaCha20Poly1305,
    sid: u64,
    peer_dir: Direction,
    window: ReplayWindow,
}

impl Opener {
    /// `peer_dir` is the direction of the datagrams this opener accepts.
    pub fn new(key: &SessionKey, sid: u64, peer_dir: Direction) -> Opener {
        Opener {
            cipher: key.cipher(),
            sid,
            peer_dir,
            window: ReplayWindow::new(),
        }
    }

    pub fn open(&mut self, datagram: &[u8]) -> Result<Opened, OpenError> {
        let (sid, pn) = peek_header(datagram).ok_or(OpenError::Malformed)?;
        if sid != self.sid {
            return Err(OpenError::WrongSession);
        }
        if !self.window.precheck(pn) {
            return Err(OpenError::Replayed);
        }
        let (header, rest) = datagram.split_at(HEADER_LEN);
        let (ct, tag) = rest.split_at(rest.len() - TAG_LEN);
        let mut plain = ct.to_vec();
        self.cipher
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce(self.peer_dir, pn)),
                header,
                &mut plain,
                Tag::from_slice(tag),
            )
            .map_err(|_| OpenError::Unauthenticated)?;
        let newest = pn > self.window.max();
        self.window.commit(pn);
        let kind = Kind::from_u8(plain[0]).ok_or(OpenError::UnknownKind)?;
        plain.remove(0);
        Ok(Opened {
            pn,
            kind,
            body: plain,
            newest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> SessionKey {
        SessionKey::from_bytes([b; 32])
    }

    #[test]
    fn round_trip_and_overhead() {
        let k = key(7);
        let mut s = Sealer::new(&k, 42, Direction::ClientToServer);
        let mut o = Opener::new(&k, 42, Direction::ClientToServer);
        let d = s.seal(Kind::Data, b"hello").unwrap();
        assert_eq!(d.len(), OVERHEAD + 5);
        assert_eq!(peek_header(&d), Some((42, 1)));
        let opened = o.open(&d).unwrap();
        assert_eq!(opened.kind, Kind::Data);
        assert_eq!(opened.body, b"hello");
        assert_eq!(opened.pn, 1);
        assert!(opened.newest);
        assert_eq!(KCP_MTU, 1166);
    }

    #[test]
    fn any_flipped_bit_is_rejected() {
        let k = key(1);
        let mut s = Sealer::new(&k, 9, Direction::ServerToClient);
        let d = s.seal(Kind::Ping, &[1, 2, 3, 4, 5, 6, 7, 8, 1]).unwrap();
        for i in 0..d.len() {
            for bit in [0u8, 3, 7] {
                let mut bad = d.clone();
                bad[i] ^= 1 << bit;
                let mut o = Opener::new(&k, 9, Direction::ServerToClient);
                assert!(o.open(&bad).is_err(), "flip at byte {i} bit {bit} accepted");
            }
        }
    }

    #[test]
    fn wrong_key_and_reflection_are_rejected() {
        let k = key(3);
        let mut s = Sealer::new(&k, 5, Direction::ClientToServer);
        let d = s.seal(Kind::Data, b"x").unwrap();
        let mut other = Opener::new(&key(4), 5, Direction::ClientToServer);
        assert_eq!(other.open(&d).unwrap_err(), OpenError::Unauthenticated);
        // A client->server datagram fed to the client's own opener (which
        // expects server->client) must fail: direction is in the nonce.
        let mut reflected = Opener::new(&k, 5, Direction::ServerToClient);
        assert_eq!(reflected.open(&d).unwrap_err(), OpenError::Unauthenticated);
    }

    #[test]
    fn replays_and_duplicates_are_dropped_after_auth() {
        let k = key(5);
        let mut s = Sealer::new(&k, 1, Direction::ClientToServer);
        let mut o = Opener::new(&k, 1, Direction::ClientToServer);
        let a = s.seal(Kind::Data, b"a").unwrap();
        let b = s.seal(Kind::Data, b"b").unwrap();
        assert!(o.open(&b).unwrap().newest);
        let older = o.open(&a).unwrap();
        assert!(!older.newest, "reordered datagram must not count as newest");
        assert_eq!(o.open(&a).unwrap_err(), OpenError::Replayed);
        assert_eq!(o.open(&b).unwrap_err(), OpenError::Replayed);
    }

    #[test]
    fn forged_datagram_does_not_poison_the_window() {
        let k = key(6);
        let mut s = Sealer::new(&k, 1, Direction::ClientToServer);
        let mut o = Opener::new(&k, 1, Direction::ClientToServer);
        let good = s.seal(Kind::Data, b"ok").unwrap();
        let mut forged = good.clone();
        let last = forged.len() - 1;
        forged[last] ^= 0xff;
        assert_eq!(o.open(&forged).unwrap_err(), OpenError::Unauthenticated);
        assert!(o.open(&good).is_ok());
    }

    #[test]
    fn wrong_session_and_short_input() {
        let k = key(2);
        let mut s = Sealer::new(&k, 77, Direction::ClientToServer);
        let d = s.seal(Kind::Close, &[0]).unwrap();
        let mut o = Opener::new(&k, 78, Direction::ClientToServer);
        assert_eq!(o.open(&d).unwrap_err(), OpenError::WrongSession);
        assert_eq!(
            o.open(&d[..OVERHEAD - 1]).unwrap_err(),
            OpenError::Malformed
        );
        assert_eq!(peek_header(&[2u8; 40]), None);
    }

    #[test]
    fn oversized_body_and_exhaustion() {
        let k = key(8);
        let mut s = Sealer::new(&k, 1, Direction::ClientToServer);
        assert_eq!(
            s.seal(Kind::Data, &vec![0; KCP_MTU + 1]).unwrap_err(),
            SealError::TooLarge
        );
        assert!(s.seal(Kind::Data, &vec![0; KCP_MTU]).is_ok());
        s.next_pn = MAX_PACKET_NUMBER;
        assert_eq!(s.seal(Kind::Data, b"").unwrap_err(), SealError::Exhausted);
    }
}
