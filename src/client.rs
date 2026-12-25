//! The voice chat client on the game thread: the handshake with the server, the players and
//! groups it announces, the player's commands and keys, and the session it starts. It knows
//! nothing of the game's API: the hooks hand it a [`Tick`] and carry out its [`Output`].

use crate::audio::{self, AudioIo};
use crate::packet::SoundKind;
use crate::proto::{self, Group, GroupType, PlayerState, Secret, Version};
use crate::voice::{self, Control, LinkState, Session, Shared};
use crate::wire::Uuid;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The protocol asked for first: Simple Voice Chat 2.6, the release most servers run. A 2.7
/// server refuses it (unless its backwards compatibility is on) and is asked in its own.
pub const FIRST_VERSION: Version = Version::V20;
/// A server refuses a version it doesn't speak with a chat message, which [`Client::refused`]
/// hears; if that never comes, ask in the other layout after this long.
const ASK_OTHER_AFTER: Duration = Duration::from_secs(3);
/// No answer to either request by then: the server has no voice chat.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// At most this many plugin messages a tick, well under the server's rate limit.
const MESSAGES_PER_TICK: usize = 4;
pub const EYE_HEIGHT: f64 = 1.62;

/// The player's settings, read each tick.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub push_to_talk: bool,
    pub threshold_db: f32,
    pub mic_gain: f32,
    pub volume: f32,
    pub hud: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true, push_to_talk: true, threshold_db: -45.0, mic_gain: 1.0, volume: 1.0, hud: true }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Keys {
    pub ptt: bool,
    pub whisper: bool,
    pub mute_clicks: u32,
    pub deafen_clicks: u32,
    pub mode_clicks: u32,
}

/// What the game tells the client this tick.
pub struct Tick<'a> {
    /// The address of the remote server joined; `None` in single player or the menus.
    pub server: Option<&'a str>,
    /// The player is in the world: plugin messages can be sent.
    pub in_world: bool,
    pub settings: Settings,
    pub keys: Keys,
    /// The local player's eyes and yaw.
    pub listener: Option<([f64; 3], f32)>,
    /// The players loaded here and where their eyes are.
    pub players: &'a [(Uuid, [f64; 3])],
    pub now: Instant,
}

/// What the hooks carry out for the client.
#[derive(Debug, Default)]
pub struct Output {
    /// Plugin messages to send: channel and data.
    pub messages: Vec<(&'static str, Vec<u8>)>,
    /// Lines for the chat, shown to this player only.
    pub chat: Vec<String>,
    /// The activation setting to store: true = push to talk.
    pub set_push_to_talk: Option<bool>,
    /// Data files to write: path and contents.
    pub files: Vec<(&'static str, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Join {
    Idle,
    /// `version` is the layout asked for last; `other_asked` once both have been; `refusals`
    /// counts the server's "wrong version" answers.
    Asked { at: Instant, version: Version, other_asked: bool, refusals: u8 },
    NoVoice,
    Joined,
}

/// What the HUD shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Not on a server with voice chat: nothing is shown.
    Hidden,
    Disabled,
    Connecting,
    Lost,
    Failed,
    Ready { sending: bool, muted: bool, deafened: bool, push_to_talk: bool, whispering: bool },
}

pub struct Hud {
    pub status: Status,
    /// Who is talking: UUID and name.
    pub talking: Vec<(Uuid, String)>,
    pub group: Option<String>,
}

pub const VOLUMES_FILE: &str = "volumes.txt";
pub const DEVICES_FILE: &str = "devices.txt";

pub struct Client {
    open_devices: bool,
    server: Option<String>,
    join: Join,
    secret: Option<Secret>,
    shared: Option<Arc<Shared>>,
    session: Option<Session>,
    audio: Option<AudioIo>,
    states: HashMap<Uuid, PlayerState>,
    groups: BTreeMap<Uuid, Group>,
    group: Option<Uuid>,
    muted: bool,
    deafened: bool,
    settings: Settings,
    keys: Keys,
    sent_state: Option<(bool, bool)>,
    outbox: Vec<(&'static str, Vec<u8>)>,
    chat: Vec<String>,
    volumes: HashMap<Uuid, f32>,
    input_device: Option<String>,
    output_device: Option<String>,
    files: Vec<(&'static str, String)>,
    shown_link: Option<LinkState>,
}

impl Client {
    /// `open_devices` false keeps the sound devices closed (tests).
    pub fn new(open_devices: bool) -> Self {
        Self {
            open_devices,
            server: None,
            join: Join::Idle,
            secret: None,
            shared: None,
            session: None,
            audio: None,
            states: HashMap::new(),
            groups: BTreeMap::new(),
            group: None,
            muted: false,
            deafened: false,
            settings: Settings::default(),
            keys: Keys::default(),
            sent_state: None,
            outbox: Vec::new(),
            chat: Vec::new(),
            volumes: HashMap::new(),
            input_device: None,
            output_device: None,
            files: Vec::new(),
            shown_link: None,
        }
    }

    /// Reads the saved files (volumes, devices).
    pub fn load(&mut self, read: impl Fn(&str) -> Option<String>) {
        if let Some(text) = read(VOLUMES_FILE) {
            for line in text.lines() {
                if let Some((id, v)) = line.split_once('=')
                    && let (Some(id), Ok(v)) = (Uuid::parse(id.trim()), v.trim().parse::<f32>())
                {
                    self.volumes.insert(id, v.clamp(0.0, 2.0));
                }
            }
        }
        if let Some(text) = read(DEVICES_FILE) {
            for line in text.lines() {
                match line.split_once('=') {
                    Some(("input", name)) if !name.is_empty() => self.input_device = Some(name.to_owned()),
                    Some(("output", name)) if !name.is_empty() => self.output_device = Some(name.to_owned()),
                    _ => {}
                }
            }
        }
    }

    fn save_volumes(&mut self) {
        let mut lines: Vec<String> = self.volumes.iter().map(|(id, v)| format!("{id}={v}")).collect();
        lines.sort();
        self.files.push((VOLUMES_FILE, lines.join("\n")));
    }

    fn save_devices(&mut self) {
        let text = format!(
            "input={}\noutput={}",
            self.input_device.as_deref().unwrap_or(""),
            self.output_device.as_deref().unwrap_or("")
        );
        self.files.push((DEVICES_FILE, text));
    }

    /// Closes everything and forgets the server.
    pub fn leave(&mut self) {
        self.stop_voice();
        self.server = None;
        self.join = Join::Idle;
        self.secret = None;
        self.states.clear();
        self.groups.clear();
        self.group = None;
        self.sent_state = None;
        self.outbox.clear();
        self.shown_link = None;
    }

    fn stop_voice(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.stop();
        }
        if let Some(mut a) = self.audio.take() {
            a.stop();
        }
        self.shared = None;
    }

    fn start_voice(&mut self) {
        let Some(secret) = self.secret.clone() else {
            return;
        };
        let Some(server) = self.server.clone() else {
            return;
        };
        let shared = Shared::new(self.control());
        let address = voice::voice_address(&secret.voice_host, &server, secret.port);
        if self.open_devices {
            self.audio = Some(AudioIo::start(shared.clone()));
        }
        self.session = Some(Session::start(shared.clone(), secret, address));
        self.shared = Some(shared);
    }

    fn control(&self) -> Control {
        Control {
            push_to_talk: self.settings.push_to_talk,
            ptt_held: self.keys.ptt,
            whisper_held: self.keys.whisper,
            threshold_db: self.settings.threshold_db,
            mic_gain: self.settings.mic_gain,
            volume: self.settings.volume,
            muted: self.muted,
            deafened: self.deafened,
            input_device: self.input_device.clone(),
            output_device: self.output_device.clone(),
        }
    }

    fn own_uuid(&self) -> Option<Uuid> {
        self.secret.as_ref().map(|s| s.player)
    }

    /// The layout the server speaks: the secret's, or before it comes the one asked for last
    /// (the server sends the player list just before the secret).
    fn version(&self) -> Version {
        match (&self.secret, self.join) {
            (Some(s), _) => s.version,
            (None, Join::Asked { version, .. }) => version,
            (None, _) => FIRST_VERSION,
        }
    }

    pub fn tick(&mut self, t: Tick<'_>) -> Output {
        let server = t.server.map(str::to_owned);
        if server != self.server {
            self.leave();
            self.server = server;
        }
        self.settings = t.settings.clone();
        self.keys = t.keys.clone();
        if self.server.is_none() {
            return self.take_output(None);
        }

        for _ in 0..t.keys.mute_clicks {
            self.muted = !self.muted;
        }
        for _ in 0..t.keys.deafen_clicks {
            self.deafened = !self.deafened;
        }
        let mut set_push_to_talk = None;
        if t.keys.mode_clicks % 2 == 1 {
            let ptt = !self.settings.push_to_talk;
            self.settings.push_to_talk = ptt;
            set_push_to_talk = Some(ptt);
            self.chat.push(if ptt { "Voice chat: push to talk" } else { "Voice chat: voice activation" }.to_owned());
        }

        if t.in_world || self.join != Join::Idle {
            self.handshake(t.now);
        }

        let want_voice = self.settings.enabled && self.join == Join::Joined;
        if want_voice && self.session.is_none() {
            self.start_voice();
        } else if !want_voice && self.session.is_some() {
            self.stop_voice();
        }

        if let Some(shared) = self.shared.clone() {
            let control = self.control();
            {
                let mut c = shared.control();
                if c.input_device != control.input_device || c.output_device != control.output_device {
                    shared.devices_changed.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                *c = control;
            }
            self.place_voices(&shared, t.listener, t.players);
            self.report_link(&shared);
        }
        self.sync_state();
        self.take_output(set_push_to_talk)
    }

    fn handshake(&mut self, now: Instant) {
        match self.join {
            Join::Idle => {
                self.outbox.push(("minecraft:register", proto::register_payload()));
                self.outbox.push(("voicechat:request_secret", proto::request_secret(FIRST_VERSION)));
                self.join = Join::Asked { at: now, version: FIRST_VERSION, other_asked: false, refusals: 0 };
            }
            Join::Asked { at, version, other_asked: false, .. } if now.duration_since(at) >= ASK_OTHER_AFTER => {
                self.ask_other(at, version);
            }
            Join::Asked { at, other_asked: true, .. } if now.duration_since(at) >= GIVE_UP_AFTER => {
                self.join = Join::NoVoice;
            }
            _ => {}
        }
    }

    fn ask_other(&mut self, at: Instant, asked: Version) {
        let version = asked.other();
        self.outbox.push(("voicechat:request_secret", proto::request_secret(version)));
        let refusals = match self.join {
            Join::Asked { refusals, .. } => refusals,
            _ => 0,
        };
        self.join = Join::Asked { at, version, other_asked: true, refusals };
    }

    /// The server said, in chat, that the version asked for isn't the one it speaks. Asks in
    /// the other layout at once. True when the message answers this client's request and should
    /// be hidden: the player would see an untranslated key about a mod they don't have.
    pub fn refused(&mut self) -> bool {
        match self.join {
            Join::Asked { at, version, other_asked: false, .. } => {
                self.ask_other(at, version);
                self.join = Join::Asked { at, version: version.other(), other_asked: true, refusals: 1 };
                true
            }
            // The first refusal can come after the timeout already asked in the other layout.
            Join::Asked { at, version, other_asked: true, refusals: 0 } => {
                self.join = Join::Asked { at, version, other_asked: true, refusals: 1 };
                true
            }
            Join::Asked { .. } => {
                self.join = Join::NoVoice;
                self.chat.push(
                    "Voice chat: this server's Simple Voice Chat version isn't supported (2.6 and 2.7 are).".to_owned(),
                );
                true
            }
            Join::Joined => {
                // A late refusal of the other layout, after the secret came: the server now
                // takes this client for that version, so tell it again which one it speaks.
                self.outbox.push(("voicechat:request_secret", proto::request_secret(self.version())));
                true
            }
            Join::Idle | Join::NoVoice => false,
        }
    }

    fn report_link(&mut self, shared: &Shared) {
        let link = shared.link();
        if self.shown_link == Some(link) {
            return;
        }
        let first = self.shown_link.is_none();
        self.shown_link = Some(link);
        match link {
            LinkState::Connected => self.chat.push("Voice chat connected. Type /avc for help.".to_owned()),
            LinkState::Lost => self.chat.push("Voice chat: the voice server stopped answering, reconnecting...".to_owned()),
            LinkState::Failed => self.chat.push(
                "Voice chat: couldn't reach the voice server. The server may not have its voice port open.".to_owned(),
            ),
            LinkState::Connecting if !first => {}
            LinkState::Connecting => {}
        }
        if let Some(e) = voice::lock(&shared.device_error).take() {
            self.chat.push(format!("Voice chat: sound device problem: {e}"));
        }
    }

    fn place_voices(&self, shared: &Shared, listener: Option<([f64; 3], f32)>, players: &[(Uuid, [f64; 3])]) {
        let range = self.secret.as_ref().map_or(48.0, |s| s.distance);
        let positions: HashMap<Uuid, [f64; 3]> = players.iter().copied().collect();
        let mut speakers = shared.speakers();
        for speaker in speakers.values_mut() {
            let gain = match (speaker.kind, listener) {
                (SoundKind::Group, _) => (1.0, 1.0),
                (SoundKind::Location { at, distance }, Some((eye, yaw))) => {
                    voice::spatial_gain(eye, yaw, at, f64::from(distance).max(1.0))
                }
                (SoundKind::Player { distance, .. }, Some((eye, yaw))) => {
                    let range = if distance > 0.0 { f64::from(distance) } else { range };
                    match positions.get(&speaker.sender) {
                        Some(at) => voice::spatial_gain(eye, yaw, *at, range),
                        // Not loaded here: the server sent it, so it is in range; heard ahead.
                        None => (0.6, 0.6),
                    }
                }
                (_, None) => (0.6, 0.6),
            };
            let volume = self.volumes.get(&speaker.sender).copied().unwrap_or(1.0);
            speaker.gain = (gain.0 * volume, gain.1 * volume);
        }
    }

    /// Tells the server when this player mutes, deafens or turns voice chat off.
    fn sync_state(&mut self) {
        if self.join != Join::Joined {
            return;
        }
        let disabled = !self.settings.enabled || self.deafened;
        let state = (self.muted, disabled);
        if self.sent_state != Some(state) {
            self.sent_state = Some(state);
            self.outbox.push(proto::own_state(self.version(), self.muted, disabled));
        }
    }

    fn take_output(&mut self, set_push_to_talk: Option<bool>) -> Output {
        let n = self.outbox.len().min(MESSAGES_PER_TICK);
        Output {
            messages: self.outbox.drain(..n).collect(),
            chat: std::mem::take(&mut self.chat),
            set_push_to_talk,
            files: std::mem::take(&mut self.files),
        }
    }

    /// A `voicechat:*` plugin message from the server.
    pub fn message(&mut self, channel: &str, data: &[u8]) {
        let Some(name) = channel.strip_prefix("voicechat:") else {
            return;
        };
        if self.server.is_none() {
            return;
        }
        let version = self.version();
        match name {
            "secret" => {
                let prefer = match self.join {
                    Join::Asked { version, .. } => version,
                    _ => version,
                };
                match proto::parse_secret_any(prefer, data) {
                    Ok(secret) => {
                        let changed = self.secret.as_ref() != Some(&secret);
                        self.secret = Some(secret);
                        self.join = Join::Joined;
                        self.sent_state = None;
                        if changed {
                            // A new secret (the server restarted voice chat): reconnect.
                            self.stop_voice();
                            self.shown_link = None;
                        }
                    }
                    Err(e) => log::warn!("voice chat: unreadable secret: {e}"),
                }
            }
            "states" => {
                if let Ok(states) = proto::parse_states(version, data) {
                    self.states = states.into_iter().map(|s| (s.uuid, s)).collect();
                }
            }
            "state" => {
                if let Ok(s) = proto::parse_state(version, data) {
                    self.states.insert(s.uuid, s);
                }
            }
            "remove_state" => {
                if let Ok(id) = proto::parse_remove_state(data) {
                    self.states.remove(&id);
                }
            }
            "add_group" => {
                if let Ok(g) = proto::parse_add_group(data) {
                    self.groups.insert(g.id, g);
                }
            }
            "remove_group" => {
                if let Ok(id) = proto::parse_remove_group(data) {
                    self.groups.remove(&id);
                }
            }
            "joined_group" => {
                if let Ok((group, wrong_password)) = proto::parse_joined_group(data) {
                    if wrong_password {
                        self.chat.push("Voice chat: wrong group password.".to_owned());
                    } else if group != self.group {
                        match group.and_then(|id| self.groups.get(&id)) {
                            Some(g) => self.chat.push(format!("Voice chat: you joined the group {}.", g.name)),
                            None if group.is_none() => self.chat.push("Voice chat: you left the group.".to_owned()),
                            None => {}
                        }
                    }
                    if !wrong_password {
                        self.group = group;
                    }
                }
            }
            _ => {}
        }
    }

    pub fn hud(&self) -> Option<Hud> {
        if !self.settings.hud || self.server.is_none() || self.join != Join::Joined {
            return None;
        }
        let status = match (&self.shared, self.settings.enabled) {
            (_, false) => Status::Disabled,
            (None, true) => Status::Connecting,
            (Some(shared), true) => match shared.link() {
                LinkState::Connecting => Status::Connecting,
                LinkState::Lost => Status::Lost,
                LinkState::Failed => Status::Failed,
                LinkState::Connected => Status::Ready {
                    sending: shared.sending(),
                    muted: self.muted,
                    deafened: self.deafened,
                    push_to_talk: self.settings.push_to_talk,
                    whispering: self.keys.whisper,
                },
            },
        };
        let own = self.own_uuid();
        let talking = self
            .shared
            .as_ref()
            .map(|s| s.talking())
            .unwrap_or_default()
            .into_iter()
            .filter(|id| Some(*id) != own)
            .map(|id| {
                let name = self.states.get(&id).map_or_else(|| "?".to_owned(), |s| s.name.clone());
                (id, name)
            })
            .collect();
        let group = self.group.and_then(|id| self.groups.get(&id)).map(|g| g.name.clone());
        Some(Hud { status, talking, group })
    }

    /// Runs `/avc ...` (`line` without the slash). `None` when the line isn't this mod's.
    pub fn command(&mut self, line: &str) -> Option<Vec<String>> {
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("avc")) {
            return None;
        }
        let args: Vec<&str> = words.collect();
        Some(self.run(&args))
    }

    fn run(&mut self, args: &[&str]) -> Vec<String> {
        let sub = args.first().map(|s| s.to_ascii_lowercase());
        match sub.as_deref() {
            None => self.status_lines(),
            Some("help") => help(),
            Some("mute") => {
                self.muted = true;
                vec!["Microphone muted.".to_owned()]
            }
            Some("unmute") => {
                self.muted = false;
                vec!["Microphone on.".to_owned()]
            }
            Some("deafen") => {
                self.deafened = true;
                vec!["Deafened: you don't hear or send voices.".to_owned()]
            }
            Some("undeafen") => {
                self.deafened = false;
                vec!["You hear voices again.".to_owned()]
            }
            Some("groups") => self.group_lines(),
            Some("join") => self.join_group(&args[1..]),
            Some("create") => self.create_group(&args[1..]),
            Some("leave") => {
                if self.group.is_none() {
                    return vec!["You aren't in a group.".to_owned()];
                }
                self.outbox.push(("voicechat:leave_group", Vec::new()));
                vec![]
            }
            Some("volume") => self.set_volume(&args[1..]),
            Some("devices") => device_lines(self.input_device.as_deref(), self.output_device.as_deref()),
            Some(which @ ("input" | "output")) => self.set_device(which == "input", args.get(1).copied()),
            Some(other) => vec![format!("Unknown: /avc {other}. Type /avc help.")],
        }
    }

    fn status_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let state = match (self.server.is_some(), self.join) {
            (false, _) => "not on a server".to_owned(),
            (true, Join::Idle | Join::Asked { .. }) => "asking the server for voice chat...".to_owned(),
            (true, Join::NoVoice) => "this server has no Simple Voice Chat".to_owned(),
            (true, Join::Joined) => match &self.shared {
                None if !self.settings.enabled => "turned off in the mod's settings".to_owned(),
                None => "starting...".to_owned(),
                Some(s) => match s.link() {
                    LinkState::Connecting => "connecting to the voice server...".to_owned(),
                    LinkState::Connected => "connected".to_owned(),
                    LinkState::Lost => "the voice server stopped answering".to_owned(),
                    LinkState::Failed => "couldn't reach the voice server".to_owned(),
                },
            },
        };
        out.push(format!("Amethyst Voice Chat: {state}"));
        if let Some(secret) = &self.secret {
            out.push(format!(
                "Mode: {} | {}{}| range {:.0} blocks | Simple Voice Chat {}",
                if self.settings.push_to_talk { "push to talk" } else { "voice activation" },
                if self.muted { "muted " } else { "" },
                if self.deafened { "deafened " } else { "" },
                secret.distance,
                if secret.version == Version::V21 { "2.7" } else { "2.6" },
            ));
        }
        if let Some(shared) = &self.shared {
            out.push(format!(
                "Microphone level: {:.0} dB (voice activation threshold {:.0} dB)",
                shared.mic_level(),
                self.settings.threshold_db
            ));
        }
        if let Some(g) = self.group.and_then(|id| self.groups.get(&id)) {
            out.push(format!("Group: {}", g.name));
        }
        let others = self.states.values().filter(|s| Some(s.uuid) != self.own_uuid() && !s.disconnected).count();
        if self.join == Join::Joined {
            out.push(format!("{others} other player(s) with voice chat. /avc help lists the commands."));
        }
        out
    }

    fn group_lines(&self) -> Vec<String> {
        if !self.secret.as_ref().is_some_and(|s| s.groups_enabled) {
            return vec!["Groups are off on this server.".to_owned()];
        }
        let visible: Vec<&Group> = self.groups.values().filter(|g| !g.hidden).collect();
        if visible.is_empty() {
            return vec!["No groups yet. Make one with /avc create <name> [password].".to_owned()];
        }
        let mut out = vec!["Groups:".to_owned()];
        for g in visible {
            let members = self.states.values().filter(|s| s.group == Some(g.id)).count();
            out.push(format!(
                " {} ({}, {} member(s){}){}",
                g.name,
                g.kind.name(),
                members,
                if g.has_password { ", password" } else { "" },
                if Some(g.id) == self.group { " <- you" } else { "" }
            ));
        }
        out
    }

    fn join_group(&mut self, args: &[&str]) -> Vec<String> {
        let Some(name) = args.first() else {
            return vec!["Usage: /avc join <group> [password]".to_owned()];
        };
        let Some(group) = self.groups.values().find(|g| g.name.eq_ignore_ascii_case(name)) else {
            return vec![format!("No group named {name}. /avc groups lists them.")];
        };
        let password = args.get(1).copied();
        if group.has_password && password.is_none() {
            return vec![format!("{} needs a password: /avc join {} <password>", group.name, group.name)];
        }
        self.outbox.push(("voicechat:set_group", proto::join_group(group.id, password)));
        vec![]
    }

    fn create_group(&mut self, args: &[&str]) -> Vec<String> {
        if !self.secret.as_ref().is_some_and(|s| s.groups_enabled) {
            return vec!["Groups are off on this server.".to_owned()];
        }
        let Some(name) = args.first() else {
            return vec!["Usage: /avc create <name> [password] [normal|open|isolated]".to_owned()];
        };
        if name.chars().count() > proto::GROUP_NAME_MAX {
            return vec![format!("Group names have at most {} characters.", proto::GROUP_NAME_MAX)];
        }
        let (password, kind) = match (args.get(1), args.get(2)) {
            (Some(p), Some(k)) => (Some(*p), GroupType::parse(k)),
            (Some(p), None) => match GroupType::parse(p) {
                Some(k) => (None, Some(k)),
                None => (Some(*p), Some(GroupType::Normal)),
            },
            (None, _) => (None, Some(GroupType::Normal)),
        };
        let Some(kind) = kind else {
            return vec!["The group type is normal, open or isolated.".to_owned()];
        };
        self.outbox.push(("voicechat:create_group", proto::create_group(name, password, kind)));
        vec![]
    }

    fn set_volume(&mut self, args: &[&str]) -> Vec<String> {
        let (Some(name), Some(percent)) = (args.first(), args.get(1)) else {
            return vec!["Usage: /avc volume <player> <0-200>".to_owned()];
        };
        let Ok(percent) = percent.trim_end_matches('%').parse::<f32>() else {
            return vec!["The volume is a number from 0 to 200.".to_owned()];
        };
        let Some(state) = self.states.values().find(|s| s.name.eq_ignore_ascii_case(name)) else {
            return vec![format!("{name} isn't in voice chat here.")];
        };
        let (id, shown) = (state.uuid, state.name.clone());
        let v = (percent / 100.0).clamp(0.0, 2.0);
        if (v - 1.0).abs() < f32::EPSILON {
            self.volumes.remove(&id);
        } else {
            self.volumes.insert(id, v);
        }
        self.save_volumes();
        vec![format!("{shown}'s volume: {:.0}%", v * 100.0)]
    }

    fn set_device(&mut self, input: bool, index: Option<&str>) -> Vec<String> {
        let (inputs, outputs) = audio::device_names();
        let list = if input { &inputs } else { &outputs };
        let Some(index) = index.and_then(|i| i.parse::<usize>().ok()) else {
            return vec![format!("Usage: /avc {} <number>, from /avc devices (0 = system default)", if input { "input" } else { "output" })];
        };
        let choice = match index {
            0 => None,
            n => match list.get(n - 1) {
                Some(name) => Some(name.clone()),
                None => return vec![format!("There is no device {n}. /avc devices lists them.")],
            },
        };
        let shown = choice.clone().unwrap_or_else(|| "system default".to_owned());
        if input {
            self.input_device = choice;
        } else {
            self.output_device = choice;
        }
        self.save_devices();
        vec![format!("{}: {shown}", if input { "Microphone" } else { "Speakers" })]
    }
}

fn help() -> Vec<String> {
    [
        "Amethyst Voice Chat commands:",
        " /avc - status and microphone level",
        " /avc mute | unmute | deafen | undeafen",
        " /avc groups - list the server's groups",
        " /avc join <group> [password] | /avc leave",
        " /avc create <name> [password] [normal|open|isolated]",
        " /avc volume <player> <0-200>",
        " /avc devices | /avc input <n> | /avc output <n>",
        "Settings: press V (default), or Options > Mods > Amethyst Voice Chat. Keys: Options > Controls.",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

fn device_lines(input: Option<&str>, output: Option<&str>) -> Vec<String> {
    let (inputs, outputs) = audio::device_names();
    let mut out = vec![format!("Microphones (now: {}):", input.unwrap_or("system default"))];
    out.push(" 0: system default".to_owned());
    out.extend(inputs.iter().enumerate().map(|(i, n)| format!(" {}: {n}", i + 1)));
    out.push(format!("Speakers (now: {}):", output.unwrap_or("system default")));
    out.push(" 0: system default".to_owned());
    out.extend(outputs.iter().enumerate().map(|(i, n)| format!(" {}: {n}", i + 1)));
    out.push("Pick one with /avc input <n> or /avc output <n>.".to_owned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Writer;

    fn tick(c: &mut Client, server: Option<&str>, now: Instant) -> Output {
        c.tick(Tick {
            server,
            in_world: true,
            settings: Settings::default(),
            keys: Keys::default(),
            listener: None,
            players: &[],
            now,
        })
    }

    fn secret(version: Version) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&[1; 16]);
        if version == Version::V21 {
            w.uuid(Uuid(2));
        }
        w.i32(24454).uuid(Uuid(3)).u8(0).i32(1024).f64(48.0).i32(1000).bool(true).utf("").bool(false);
        w.finish()
    }

    #[test]
    fn the_handshake_asks_in_both_layouts_then_gives_up() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        let out = tick(&mut c, Some("example.net"), t0);
        let channels: Vec<_> = out.messages.iter().map(|m| m.0).collect();
        assert_eq!(channels, ["minecraft:register", "voicechat:request_secret"]);
        assert_eq!(out.messages[1].1, 20i32.to_be_bytes());
        let out = tick(&mut c, Some("example.net"), t0 + ASK_OTHER_AFTER);
        assert_eq!(out.messages[0].1, 21i32.to_be_bytes());
        tick(&mut c, Some("example.net"), t0 + GIVE_UP_AFTER);
        assert_eq!(c.join, Join::NoVoice);
        assert!(c.hud().is_none());
    }

    #[test]
    fn a_refusal_asks_in_the_other_layout_at_once_and_is_hidden() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        tick(&mut c, Some("example.net"), t0);
        // A 2.7 server refuses 20: ask 21 in the same tick, not 3 s later.
        assert!(c.refused());
        let out = tick(&mut c, Some("example.net"), t0);
        assert_eq!(out.messages, vec![("voicechat:request_secret", 21i32.to_be_bytes().to_vec())]);
        // The player list comes before the secret, in the layout just asked for.
        let mut w = Writer::new();
        w.i32(1).u8(0).uuid(Uuid(5)).utf("Alex");
        c.message("voicechat:states", &w.finish());
        assert_eq!(c.states.get(&Uuid(5)).map(|s| s.name.as_str()), Some("Alex"));
        c.message("voicechat:secret", &secret(Version::V21));
        assert_eq!((c.join, c.version()), (Join::Joined, Version::V21));
        assert!(out.chat.is_empty());
    }

    #[test]
    fn two_refusals_give_up_with_a_line_of_our_own() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        tick(&mut c, Some("example.net"), t0);
        assert!(c.refused() && c.refused());
        assert_eq!(c.join, Join::NoVoice);
        assert!(c.chat[0].contains("isn't supported"));
        // Not asked by this client: shown as the server sent it.
        assert!(!c.refused());
    }

    #[test]
    fn a_late_refusal_after_the_timeout_neither_gives_up_nor_breaks_the_join() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        tick(&mut c, Some("example.net"), t0);
        tick(&mut c, Some("example.net"), t0 + ASK_OTHER_AFTER);
        // A slow 2.6 server answers 20 with the secret, then refuses 21.
        c.message("voicechat:secret", &secret(Version::V20));
        assert!(c.refused());
        let out = tick(&mut c, Some("example.net"), t0 + ASK_OTHER_AFTER);
        assert!(out.messages.contains(&("voicechat:request_secret", 20i32.to_be_bytes().to_vec())));
        assert_eq!(c.join, Join::Joined);
    }

    #[test]
    fn version_20_player_states_are_read_before_the_secret() {
        let mut c = Client::new(false);
        tick(&mut c, Some("example.net"), Instant::now());
        let mut w = Writer::new();
        w.i32(1).bool(false).bool(false).uuid(Uuid(5)).utf("Steve").bool(false);
        c.message("voicechat:states", &w.finish());
        assert_eq!(c.states.get(&Uuid(5)).map(|s| s.name.as_str()), Some("Steve"));
    }

    #[test]
    fn a_secret_joins_and_the_own_state_is_sent() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        tick(&mut c, Some("example.net"), t0);
        c.message("voicechat:secret", &secret(Version::V21));
        assert_eq!(c.join, Join::Joined);
        let out = tick(&mut c, Some("example.net"), t0);
        assert_eq!(out.messages, vec![("voicechat:client_state", vec![0, 0])]);
        assert!(c.session.is_some());
        c.run(&["mute"]);
        let out = tick(&mut c, Some("example.net"), t0);
        assert_eq!(out.messages, vec![("voicechat:client_state", vec![1, 0])]);
        // Leaving the server closes everything.
        tick(&mut c, None, t0);
        assert!(c.session.is_none() && c.secret.is_none());
    }

    #[test]
    fn groups_are_joined_by_name() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        tick(&mut c, Some("example.net"), t0);
        c.message("voicechat:secret", &secret(Version::V20));
        let mut w = Writer::new();
        w.uuid(Uuid(9)).utf("Team").bool(true).bool(false).bool(false).i16(0);
        c.message("voicechat:add_group", &w.finish());
        assert!(c.run(&["join", "team"])[0].contains("password"));
        assert!(c.run(&["join", "team", "pw"]).is_empty());
        assert_eq!(c.outbox.last().unwrap().0, "voicechat:set_group");
        let mut w = Writer::new();
        w.bool(true).uuid(Uuid(9)).bool(false);
        c.message("voicechat:joined_group", &w.finish());
        assert_eq!(c.group, Some(Uuid(9)));
        assert!(c.chat.last().unwrap().contains("Team"));
        assert!(c.command("say hi").is_none());
        assert!(c.command("avc groups").unwrap()[1].contains("<- you"));
    }

    #[test]
    fn volumes_are_saved_and_loaded() {
        let mut c = Client::new(false);
        let t0 = Instant::now();
        tick(&mut c, Some("example.net"), t0);
        let mut w = Writer::new();
        w.i32(1).bool(false).bool(false).uuid(Uuid(5)).utf("Alex").bool(false);
        c.message("voicechat:states", &w.finish());
        assert_eq!(c.run(&["volume", "alex", "150"]), ["Alex's volume: 150%"]);
        let out = tick(&mut c, Some("example.net"), t0);
        let (path, text) = out.files[0].clone();
        assert_eq!(path, VOLUMES_FILE);
        let mut d = Client::new(false);
        d.load(|p| (p == VOLUMES_FILE).then(|| text.clone()));
        assert_eq!(d.volumes.get(&Uuid(5)), Some(&1.5));
    }
}
