//! The voice datagrams exchanged with a Simple Voice Chat voice server over UDP.
//!
//! A client datagram is `0xFF`, the connection id, then a VarInt-length AES-128-GCM sealed
//! packet (a 12-byte IV, the ciphertext and a 16-byte tag). A server datagram is `0xFF` and the
//! sealed packet. The sealed packet is one id byte and the packet's fields.

use crate::proto::Version;
use crate::wire::{Reader, Uuid, WireError, Writer};
use aes_gcm::aead::{Aead, AeadCore, OsRng};
use aes_gcm::{Aes128Gcm, Key, KeyInit, Nonce};

const MAGIC: u8 = 0xFF;
const IV_LEN: usize = 12;
/// The largest Opus packet the protocol carries.
pub const MAX_OPUS: usize = 1275;
const MAX_SEALED: usize = 4096;

const MIC: u8 = 0x01;
const PLAYER_SOUND: u8 = 0x02;
const GROUP_SOUND: u8 = 0x03;
const LOCATION_SOUND: u8 = 0x04;
const AUTHENTICATE: u8 = 0x05;
const AUTHENTICATE_ACK: u8 = 0x06;
const PING: u8 = 0x07;
const KEEP_ALIVE: u8 = 0x08;
const CONNECTION_CHECK: u8 = 0x09;
const CONNECTION_CHECK_ACK: u8 = 0x0A;

#[derive(Debug, PartialEq)]
pub enum PacketError {
    NotVoice,
    Crypto,
    Wire(WireError),
    UnknownId(u8),
}

impl From<WireError> for PacketError {
    fn from(e: WireError) -> Self {
        PacketError::Wire(e)
    }
}

pub struct Crypto {
    cipher: Aes128Gcm,
}

impl Crypto {
    pub fn new(key: &[u8; 16]) -> Self {
        Self { cipher: Aes128Gcm::new(Key::<Aes128Gcm>::from_slice(key)) }
    }

    /// A fresh random IV, then the ciphertext with its tag.
    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let iv = Aes128Gcm::generate_nonce(&mut OsRng);
        let sealed = self.cipher.encrypt(&iv, plain).expect("AES-GCM sealing does not fail");
        let mut out = Vec::with_capacity(IV_LEN + sealed.len());
        out.extend_from_slice(&iv);
        out.extend_from_slice(&sealed);
        out
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, PacketError> {
        if sealed.len() < IV_LEN + 16 {
            return Err(PacketError::Crypto);
        }
        let (iv, body) = sealed.split_at(IV_LEN);
        self.cipher.decrypt(Nonce::from_slice(iv), body).map_err(|_| PacketError::Crypto)
    }
}

/// What this client sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// One 20 ms Opus frame of the microphone; an empty frame ends a talk spurt.
    Mic { opus: Vec<u8>, sequence: i64, whispering: bool },
    Authenticate,
    ConnectionCheck { nonce: Option<[u8; 16]> },
    KeepAlive,
    /// The answer to a ping: the same packet back.
    Pong { id: Uuid, timestamp: i64 },
}

impl Outbound {
    fn encode(&self, version: Version, player: Uuid, key: &[u8; 16]) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Outbound::Mic { opus, sequence, whispering } => {
                w.u8(MIC).byte_array(opus).i64(*sequence).bool(*whispering);
            }
            Outbound::Authenticate => {
                w.u8(AUTHENTICATE);
                // Version 20 proves the client by repeating its id and secret inside.
                if version == Version::V20 {
                    w.uuid(player).raw(key);
                }
            }
            Outbound::ConnectionCheck { nonce } => {
                w.u8(CONNECTION_CHECK);
                if version == Version::V21
                    && let Some(nonce) = nonce
                {
                    w.raw(nonce);
                }
            }
            Outbound::KeepAlive => {
                w.u8(KEEP_ALIVE);
            }
            Outbound::Pong { id, timestamp } => {
                w.u8(PING).uuid(*id).i64(*timestamp);
            }
        }
        w.finish()
    }
}

/// Frames `packet` as a datagram to the voice server.
pub fn to_server(
    crypto: &Crypto,
    version: Version,
    connection_id: Uuid,
    player: Uuid,
    key: &[u8; 16],
    packet: &Outbound,
) -> Vec<u8> {
    let sealed = crypto.seal(&packet.encode(version, player, key));
    let mut w = Writer::new();
    w.u8(MAGIC).uuid(connection_id).byte_array(&sealed);
    w.finish()
}

/// How a voice reached this client.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SoundKind {
    /// A player's proximity voice, heard from where that player stands. `distance` is how far
    /// it carries (0 when the server leaves it to the client).
    Player { whispering: bool, distance: f32 },
    /// A voice in this player's group: no position.
    Group,
    /// A sound at a fixed place (a plugin's audio channel).
    Location { at: [f64; 3], distance: f32 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    /// The audio stream: a player's UUID or a plugin channel's id.
    pub channel: Uuid,
    pub sender: Uuid,
    pub opus: Vec<u8>,
    pub sequence: i64,
    pub kind: SoundKind,
}

/// What the server sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    Sound(Sound),
    AuthenticateAck { nonce: Option<[u8; 16]> },
    ConnectionCheckAck,
    Ping { id: Uuid, timestamp: i64 },
    KeepAlive,
}

fn skip_category(r: &mut Reader<'_>, flags: u8) -> Result<(), PacketError> {
    if flags & 0b10 != 0 {
        r.utf(16)?;
    }
    Ok(())
}

pub fn from_server(crypto: &Crypto, datagram: &[u8]) -> Result<Inbound, PacketError> {
    let mut outer = Reader::new(datagram);
    if outer.u8().map_err(|_| PacketError::NotVoice)? != MAGIC {
        return Err(PacketError::NotVoice);
    }
    let sealed = outer.byte_array(MAX_SEALED)?;
    let plain = crypto.open(sealed)?;
    let mut r = Reader::new(&plain);
    let id = r.u8()?;
    Ok(match id {
        PLAYER_SOUND => {
            let channel = r.uuid()?;
            let sender = r.uuid()?;
            let opus = r.byte_array(MAX_OPUS)?.to_vec();
            let sequence = r.i64()?;
            let distance = r.f32()?;
            let flags = r.u8()?;
            skip_category(&mut r, flags)?;
            Inbound::Sound(Sound {
                channel,
                sender,
                opus,
                sequence,
                kind: SoundKind::Player { whispering: flags & 1 != 0, distance },
            })
        }
        GROUP_SOUND => {
            let channel = r.uuid()?;
            let sender = r.uuid()?;
            let opus = r.byte_array(MAX_OPUS)?.to_vec();
            let sequence = r.i64()?;
            let flags = r.u8()?;
            skip_category(&mut r, flags)?;
            Inbound::Sound(Sound { channel, sender, opus, sequence, kind: SoundKind::Group })
        }
        LOCATION_SOUND => {
            let channel = r.uuid()?;
            let sender = r.uuid()?;
            let at = [r.f64()?, r.f64()?, r.f64()?];
            let opus = r.byte_array(MAX_OPUS)?.to_vec();
            let sequence = r.i64()?;
            let distance = r.f32()?;
            let flags = r.u8()?;
            skip_category(&mut r, flags)?;
            Inbound::Sound(Sound {
                channel,
                sender,
                opus,
                sequence,
                kind: SoundKind::Location { at, distance },
            })
        }
        AUTHENTICATE_ACK => {
            // Version 21 hands over the nonce the connection check repeats; 20 sends nothing.
            let nonce = if r.remaining() >= 16 {
                let mut n = [0; 16];
                n.copy_from_slice(r.take(16)?);
                Some(n)
            } else {
                None
            };
            Inbound::AuthenticateAck { nonce }
        }
        CONNECTION_CHECK_ACK => Inbound::ConnectionCheckAck,
        PING => Inbound::Ping { id: r.uuid()?, timestamp: r.i64()? },
        KEEP_ALIVE => Inbound::KeepAlive,
        other => return Err(PacketError::UnknownId(other)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_datagram(crypto: &Crypto, plain: &[u8]) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(MAGIC).byte_array(&crypto.seal(plain));
        w.finish()
    }

    #[test]
    fn sealing_round_trips_with_fresh_ivs() {
        let c = Crypto::new(&[3; 16]);
        let a = c.seal(b"hello");
        assert_ne!(a, c.seal(b"hello"));
        assert_eq!(c.open(&a).unwrap(), b"hello");
        assert_eq!(Crypto::new(&[4; 16]).open(&a), Err(PacketError::Crypto));
    }

    #[test]
    fn client_datagrams_carry_magic_connection_and_sealed_packet() {
        let key = [1; 16];
        let c = Crypto::new(&key);
        let d = to_server(&c, Version::V21, Uuid(77), Uuid(5), &key, &Outbound::KeepAlive);
        let mut r = Reader::new(&d);
        assert_eq!(r.u8().unwrap(), MAGIC);
        assert_eq!(r.uuid().unwrap(), Uuid(77));
        let plain = c.open(r.byte_array(4096).unwrap()).unwrap();
        assert_eq!(plain, [KEEP_ALIVE]);
    }

    #[test]
    fn handshake_differs_by_version() {
        let key = [2; 16];
        assert_eq!(Outbound::Authenticate.encode(Version::V21, Uuid(1), &key), [AUTHENTICATE]);
        assert_eq!(Outbound::Authenticate.encode(Version::V20, Uuid(1), &key).len(), 1 + 16 + 16);
        let check = Outbound::ConnectionCheck { nonce: Some([9; 16]) };
        assert_eq!(check.encode(Version::V21, Uuid(1), &key).len(), 17);
        assert_eq!(check.encode(Version::V20, Uuid(1), &key).len(), 1);
    }

    #[test]
    fn server_packets_decode() {
        let c = Crypto::new(&[5; 16]);
        let mut w = Writer::new();
        w.u8(PLAYER_SOUND).uuid(Uuid(1)).uuid(Uuid(2)).byte_array(&[8, 8]).i64(4).f32(48.0).u8(0b11).utf("music");
        match from_server(&c, &server_datagram(&c, &w.finish())).unwrap() {
            Inbound::Sound(s) => {
                assert_eq!((s.sender, s.sequence, s.opus.as_slice()), (Uuid(2), 4, &[8u8, 8][..]));
                assert_eq!(s.kind, SoundKind::Player { whispering: true, distance: 48.0 });
            }
            other => panic!("{other:?}"),
        }
        let mut ack = vec![AUTHENTICATE_ACK];
        ack.extend_from_slice(&[6; 16]);
        assert_eq!(
            from_server(&c, &server_datagram(&c, &ack)).unwrap(),
            Inbound::AuthenticateAck { nonce: Some([6; 16]) }
        );
        assert_eq!(from_server(&c, &[0, 1]), Err(PacketError::NotVoice));
    }
}
