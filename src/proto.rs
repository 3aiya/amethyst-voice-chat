//! The voice chat messages that travel over the game connection as plugin messages
//! (`voicechat:*` channels), in the layout Simple Voice Chat servers use, so this client can
//! join their voice chat. Written for interoperability from the wire layout; no code of
//! Simple Voice Chat is included.
//!
//! Two protocol versions are in use: Simple Voice Chat 2.6 servers speak 20 and 2.7 servers 21.
//! They differ in the secret, the player state and the client's own state message.

use crate::wire::{Reader, Uuid, WireError, WireResult, Writer};

pub const GROUP_NAME_MAX: usize = 24;
pub const GROUP_PASSWORD_MAX: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    /// Simple Voice Chat 2.6.
    V20,
    /// Simple Voice Chat 2.7.
    V21,
}

impl Version {
    pub fn number(self) -> i32 {
        match self {
            Version::V20 => 20,
            Version::V21 => 21,
        }
    }

    pub fn other(self) -> Self {
        match self {
            Version::V20 => Version::V21,
            Version::V21 => Version::V20,
        }
    }
}

/// Every channel this client reads or writes, announced with `minecraft:register` so a server
/// on a plugin platform knows the client listens on them.
pub const CHANNELS: [&str; 13] = [
    "voicechat:request_secret",
    "voicechat:secret",
    "voicechat:update_state",
    "voicechat:client_state",
    "voicechat:state",
    "voicechat:states",
    "voicechat:remove_state",
    "voicechat:add_group",
    "voicechat:remove_group",
    "voicechat:joined_group",
    "voicechat:set_group",
    "voicechat:leave_group",
    "voicechat:create_group",
];

/// `minecraft:register`'s payload: the channel ids separated by NUL bytes.
pub fn register_payload() -> Vec<u8> {
    CHANNELS.join("\0").into_bytes()
}

/// The body of a serverbound `minecraft:custom_payload` packet: the channel id, then the data.
pub fn custom_payload_body(channel: &str, data: &[u8]) -> Vec<u8> {
    let mut w = Writer::new();
    w.utf(channel).raw(data);
    w.finish()
}

/// `voicechat:request_secret`: asks the server to set up voice chat for this player.
pub fn request_secret(version: Version) -> Vec<u8> {
    let mut w = Writer::new();
    w.i32(version.number());
    w.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Voip,
    Audio,
    LowDelay,
}

/// What `voicechat:secret` tells the client: how to reach the voice server and its settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Secret {
    pub version: Version,
    pub key: [u8; 16],
    /// The id every datagram to the server starts with (the player's UUID on version 20).
    pub connection_id: Uuid,
    pub port: u16,
    pub player: Uuid,
    pub codec: Codec,
    pub mtu: usize,
    /// How far a normal voice carries, in blocks.
    pub distance: f64,
    pub keep_alive_ms: u32,
    pub groups_enabled: bool,
    /// The voice server's host; empty means the game server's.
    pub voice_host: String,
    pub allow_recording: bool,
}

/// Reads a secret laid out for `version`; the whole payload must be used.
pub fn parse_secret(version: Version, data: &[u8]) -> WireResult<Secret> {
    let mut r = Reader::new(data);
    let mut key = [0; 16];
    key.copy_from_slice(r.take(16)?);
    let connection = match version {
        Version::V21 => Some(r.uuid()?),
        Version::V20 => None,
    };
    let port = u16::try_from(r.i32()?).map_err(|_| WireError::Invalid)?;
    let player = r.uuid()?;
    let codec = match r.u8()? {
        1 => Codec::Audio,
        2 => Codec::LowDelay,
        _ => Codec::Voip,
    };
    let mtu = r.i32()?.clamp(256, 4096) as usize;
    let distance = r.f64()?;
    let keep_alive_ms = r.i32()?.max(100) as u32;
    let groups_enabled = r.bool()?;
    let voice_host = r.utf(32767)?;
    let allow_recording = r.bool()?;
    r.finish()?;
    if !distance.is_finite() || port == 0 {
        return Err(WireError::Invalid);
    }
    Ok(Secret {
        version,
        key,
        connection_id: connection.unwrap_or(player),
        port,
        player,
        codec,
        mtu,
        distance,
        keep_alive_ms,
        groups_enabled,
        voice_host,
        allow_recording,
    })
}

/// Reads a secret when either version may have answered (version 21's has one UUID more).
pub fn parse_secret_any(prefer: Version, data: &[u8]) -> WireResult<Secret> {
    parse_secret(prefer, data).or_else(|_| parse_secret(prefer.other(), data))
}

/// The client's own state, with its channel: `client_state` (21) or `update_state` (20).
pub fn own_state(version: Version, muted: bool, disabled: bool) -> (&'static str, Vec<u8>) {
    let mut w = Writer::new();
    match version {
        Version::V21 => {
            w.bool(muted).bool(disabled);
            ("voicechat:client_state", w.finish())
        }
        Version::V20 => {
            w.bool(disabled);
            ("voicechat:update_state", w.finish())
        }
    }
}

/// What the server says about one player.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerState {
    pub uuid: Uuid,
    pub name: String,
    pub muted: bool,
    pub disabled: bool,
    pub disconnected: bool,
    pub group: Option<Uuid>,
}

fn read_state(version: Version, r: &mut Reader<'_>) -> WireResult<PlayerState> {
    match version {
        Version::V21 => {
            let flags = r.u8()?;
            let uuid = r.uuid()?;
            let name = r.utf(256)?;
            let group = if flags & 0x20 != 0 { Some(r.uuid()?) } else { None };
            Ok(PlayerState {
                uuid,
                name,
                // Muted or force-muted; disabled or force-disabled.
                muted: flags & 0b11 != 0,
                disabled: flags & 0b1100 != 0,
                disconnected: flags & 0x10 != 0,
                group,
            })
        }
        Version::V20 => {
            let disabled = r.bool()?;
            let disconnected = r.bool()?;
            let uuid = r.uuid()?;
            let name = r.utf(32767)?;
            let group = if r.bool()? { Some(r.uuid()?) } else { None };
            Ok(PlayerState { uuid, name, muted: false, disabled, disconnected, group })
        }
    }
}

/// `voicechat:state`: one player changed.
pub fn parse_state(version: Version, data: &[u8]) -> WireResult<PlayerState> {
    let mut r = Reader::new(data);
    let state = read_state(version, &mut r)?;
    r.finish()?;
    Ok(state)
}

/// `voicechat:states`: everyone the server knows.
pub fn parse_states(version: Version, data: &[u8]) -> WireResult<Vec<PlayerState>> {
    let mut r = Reader::new(data);
    let count = usize::try_from(r.i32()?).map_err(|_| WireError::Invalid)?;
    if count > 100_000 {
        return Err(WireError::Invalid);
    }
    let mut out = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        out.push(read_state(version, &mut r)?);
    }
    r.finish()?;
    Ok(out)
}

/// `voicechat:remove_state`: a player left.
pub fn parse_remove_state(data: &[u8]) -> WireResult<Uuid> {
    let mut r = Reader::new(data);
    let id = r.uuid()?;
    r.finish()?;
    Ok(id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupType {
    /// Members hear each other and the players near them.
    Normal,
    /// Members hear each other, and players near them hear the group too.
    Open,
    /// Members hear only each other.
    Isolated,
}

impl GroupType {
    fn from_wire(v: i16) -> Self {
        match v {
            1 => GroupType::Open,
            2 => GroupType::Isolated,
            _ => GroupType::Normal,
        }
    }

    fn to_wire(self) -> i16 {
        match self {
            GroupType::Normal => 0,
            GroupType::Open => 1,
            GroupType::Isolated => 2,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "normal" => Some(GroupType::Normal),
            "open" => Some(GroupType::Open),
            "isolated" => Some(GroupType::Isolated),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            GroupType::Normal => "normal",
            GroupType::Open => "open",
            GroupType::Isolated => "isolated",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub id: Uuid,
    pub name: String,
    pub has_password: bool,
    pub persistent: bool,
    pub hidden: bool,
    pub kind: GroupType,
}

/// `voicechat:add_group`: a group appeared or changed.
pub fn parse_add_group(data: &[u8]) -> WireResult<Group> {
    let mut r = Reader::new(data);
    let group = Group {
        id: r.uuid()?,
        name: r.utf(GROUP_NAME_MAX * 4)?,
        has_password: r.bool()?,
        persistent: r.bool()?,
        hidden: r.bool()?,
        kind: GroupType::from_wire(r.i16()?),
    };
    r.finish()?;
    Ok(group)
}

/// `voicechat:remove_group`.
pub fn parse_remove_group(data: &[u8]) -> WireResult<Uuid> {
    parse_remove_state(data)
}

/// `voicechat:joined_group`: the group this player is in now, and whether a join was refused
/// for a wrong password.
pub fn parse_joined_group(data: &[u8]) -> WireResult<(Option<Uuid>, bool)> {
    let mut r = Reader::new(data);
    let group = if r.bool()? { Some(r.uuid()?) } else { None };
    let wrong_password = r.bool()?;
    r.finish()?;
    Ok((group, wrong_password))
}

/// `voicechat:set_group`: join a group.
pub fn join_group(group: Uuid, password: Option<&str>) -> Vec<u8> {
    let mut w = Writer::new();
    w.uuid(group).bool(password.is_some());
    if let Some(password) = password {
        w.utf(password);
    }
    w.finish()
}

/// `voicechat:create_group`: make a group (and join it).
pub fn create_group(name: &str, password: Option<&str>, kind: GroupType) -> Vec<u8> {
    let mut w = Writer::new();
    w.utf(name).bool(password.is_some());
    if let Some(password) = password {
        w.utf(password);
    }
    w.i16(kind.to_wire());
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret_bytes(version: Version) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&[7; 16]);
        if version == Version::V21 {
            w.uuid(Uuid(9));
        }
        w.i32(24454).uuid(Uuid(5)).u8(0).i32(1024).f64(48.0).i32(1000).bool(true).utf("").bool(false);
        w.finish()
    }

    #[test]
    fn secrets_are_read_for_either_version() {
        let s21 = parse_secret_any(Version::V21, &secret_bytes(Version::V21)).unwrap();
        assert_eq!((s21.version, s21.connection_id, s21.port), (Version::V21, Uuid(9), 24454));
        let s20 = parse_secret_any(Version::V21, &secret_bytes(Version::V20)).unwrap();
        assert_eq!((s20.version, s20.connection_id), (Version::V20, Uuid(5)));
        assert!(s20.groups_enabled && s20.distance == 48.0);
    }

    #[test]
    fn states_decode_flags() {
        let mut w = Writer::new();
        w.i32(1).u8(0b10_0001).uuid(Uuid(3)).utf("Steve").uuid(Uuid(4));
        let states = parse_states(Version::V21, &w.finish()).unwrap();
        assert_eq!(states[0].name, "Steve");
        assert!(states[0].muted && !states[0].disabled);
        assert_eq!(states[0].group, Some(Uuid(4)));
    }

    #[test]
    fn group_messages_round_trip_their_layout() {
        let mut w = Writer::new();
        w.uuid(Uuid(1)).utf("Team").bool(true).bool(false).bool(false).i16(2);
        let g = parse_add_group(&w.finish()).unwrap();
        assert_eq!((g.name.as_str(), g.kind, g.has_password), ("Team", GroupType::Isolated, true));
        let body = create_group("Team", None, GroupType::Open);
        assert_eq!(body, [4, b'T', b'e', b'a', b'm', 0, 0, 1]);
        assert_eq!(join_group(Uuid(1), Some("pw")).len(), 16 + 1 + 3);
    }
}
