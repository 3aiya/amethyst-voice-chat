//! The voice session: the UDP link to the voice server, the microphone encoder and the
//! decoders and jitter buffers of the voices heard. It runs on threads of its own; the game
//! thread only writes [`Control`] and reads what [`Shared`] reports.

use crate::packet::{self, Crypto, Inbound, Outbound, Sound, SoundKind};
use crate::proto::{Codec, Secret};
use crate::wire::Uuid;
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const RATE: u32 = 48_000;
/// 20 ms at 48 kHz: the frame every voice packet carries.
pub const FRAME: usize = 960;
/// Frames a voice waits for before it plays, to ride out network jitter.
const PRIME_FRAMES: usize = 2;
/// More than this many frames queued and the oldest are dropped, so delay can't build up.
const MAX_QUEUED_FRAMES: usize = 12;
/// How long voice activation stays open after the voice falls below the threshold.
const VOICE_HANGOVER: Duration = Duration::from_millis(500);
/// How long push to talk keeps sending after the key is let go, so a word isn't cut.
const PTT_TAIL: Duration = Duration::from_millis(160);
/// A voice with nothing new for this long is no longer shown as talking.
const TALK_SHOWN_FOR: Duration = Duration::from_millis(250);
const SPEAKER_FORGOTTEN_AFTER: Duration = Duration::from_secs(10);
const AUTH_RETRY: Duration = Duration::from_secs(1);
/// The microphone buffer keeps at most this much audio (1 s).
const MIC_BUFFER_MAX: usize = RATE as usize;

/// What the game thread decides; read by the voice threads.
#[derive(Clone, Debug)]
pub struct Control {
    pub push_to_talk: bool,
    pub ptt_held: bool,
    pub whisper_held: bool,
    /// Voice activation opens above this level, in dBFS.
    pub threshold_db: f32,
    /// Microphone amplification, 1.0 = unchanged.
    pub mic_gain: f32,
    /// Volume of every voice heard, 1.0 = unchanged.
    pub volume: f32,
    pub muted: bool,
    pub deafened: bool,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            push_to_talk: true,
            ptt_held: false,
            whisper_held: false,
            threshold_db: -45.0,
            mic_gain: 1.0,
            volume: 1.0,
            muted: false,
            deafened: false,
            input_device: None,
            output_device: None,
        }
    }
}

/// Where the voice link stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LinkState {
    Connecting = 0,
    Connected = 1,
    /// The voice server stopped answering.
    Lost = 2,
    /// The voice server's address couldn't be found or reached.
    Failed = 3,
}

impl LinkState {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => LinkState::Connected,
            2 => LinkState::Lost,
            3 => LinkState::Failed,
            _ => LinkState::Connecting,
        }
    }
}

/// One voice heard: a player, a group member or a plugin's sound.
pub struct Speaker {
    pub sender: Uuid,
    pub kind: SoundKind,
    decoder: OpusDecoder,
    last_sequence: Option<i64>,
    queue: VecDeque<f32>,
    primed: bool,
    pub last_heard: Instant,
    /// Left and right gain, set by the game thread from where the voice comes from.
    pub gain: (f32, f32),
}

impl Speaker {
    fn new(sound: &Sound) -> Option<Self> {
        Some(Self {
            sender: sound.sender,
            kind: sound.kind,
            decoder: OpusDecoder::new(RATE as i32, 1).ok()?,
            last_sequence: None,
            queue: VecDeque::new(),
            primed: false,
            last_heard: Instant::now(),
            gain: (0.8, 0.8),
        })
    }

    fn push_pcm(&mut self, pcm: &[f32]) {
        self.queue.extend(pcm.iter().copied());
        let max = MAX_QUEUED_FRAMES * FRAME;
        if self.queue.len() > max {
            let extra = self.queue.len() - max;
            self.queue.drain(..extra);
        }
        if self.queue.len() >= PRIME_FRAMES * FRAME {
            self.primed = true;
        }
    }

    /// Decodes one packet, concealing up to three lost frames before it.
    fn receive(&mut self, sound: &Sound) {
        self.last_heard = Instant::now();
        self.kind = sound.kind;
        if sound.opus.is_empty() {
            // The talk spurt ended: play what is queued, start the next one fresh.
            self.last_sequence = None;
            self.primed = !self.queue.is_empty();
            return;
        }
        let mut pcm = [0f32; FRAME];
        if let Some(last) = self.last_sequence {
            if sound.sequence <= last {
                return; // late or repeated
            }
            let lost = (sound.sequence - last - 1).min(3);
            for i in 0..lost {
                let filled = if i == lost - 1 {
                    // The frame just before this packet can come back from its redundancy.
                    self.decoder.decode_fec(&sound.opus, FRAME, &mut pcm)
                } else {
                    self.decoder.decode(&[], FRAME, &mut pcm)
                };
                if let Ok(n) = filled {
                    self.push_pcm(&pcm[..n.min(FRAME)]);
                }
            }
        }
        self.last_sequence = Some(sound.sequence);
        if let Ok(n) = self.decoder.decode(&sound.opus, FRAME, &mut pcm) {
            self.push_pcm(&pcm[..n.min(FRAME)]);
        }
    }

    fn talking(&self) -> bool {
        self.last_heard.elapsed() < TALK_SHOWN_FOR || (self.primed && !self.queue.is_empty())
    }
}

/// State the voice threads, the audio callbacks and the game thread share.
pub struct Shared {
    control: Mutex<Control>,
    speakers: Mutex<HashMap<Uuid, Speaker>>,
    mic: Mutex<VecDeque<f32>>,
    /// The microphone's level in dBFS, as f32 bits.
    mic_level: AtomicU32,
    sending: AtomicBool,
    link: AtomicU8,
    /// The audio thread reopens its devices when set.
    pub devices_changed: AtomicBool,
    /// The last audio device error, for the player.
    pub device_error: Mutex<Option<String>>,
}

impl Shared {
    pub fn new(control: Control) -> Arc<Self> {
        Arc::new(Self {
            control: Mutex::new(control),
            speakers: Mutex::new(HashMap::new()),
            mic: Mutex::new(VecDeque::new()),
            mic_level: AtomicU32::new((-100f32).to_bits()),
            sending: AtomicBool::new(false),
            link: AtomicU8::new(LinkState::Connecting as u8),
            devices_changed: AtomicBool::new(false),
            device_error: Mutex::new(None),
        })
    }

    pub fn control(&self) -> MutexGuard<'_, Control> {
        lock(&self.control)
    }

    pub fn speakers(&self) -> MutexGuard<'_, HashMap<Uuid, Speaker>> {
        lock(&self.speakers)
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level.load(Ordering::Relaxed))
    }

    /// Whether the microphone is being sent right now.
    pub fn sending(&self) -> bool {
        self.sending.load(Ordering::Relaxed)
    }

    pub fn link(&self) -> LinkState {
        LinkState::from_u8(self.link.load(Ordering::Relaxed))
    }

    fn set_link(&self, state: LinkState) {
        self.link.store(state as u8, Ordering::Relaxed);
    }

    /// The senders heard in the last moment.
    pub fn talking(&self) -> Vec<Uuid> {
        let speakers = self.speakers();
        let mut out: Vec<Uuid> = speakers.values().filter(|s| s.talking()).map(|s| s.sender).collect();
        out.sort();
        out.dedup();
        out
    }

    /// Microphone samples at 48 kHz mono, from the input callback.
    pub fn push_mic(&self, samples: impl Iterator<Item = f32>) {
        let mut mic = lock(&self.mic);
        mic.extend(samples);
        if mic.len() > MIC_BUFFER_MAX {
            let extra = mic.len() - MIC_BUFFER_MAX;
            mic.drain(..extra);
        }
    }

    fn take_mic_frame(&self) -> Option<[f32; FRAME]> {
        let mut mic = lock(&self.mic);
        if mic.len() < FRAME {
            return None;
        }
        let mut frame = [0f32; FRAME];
        for (slot, sample) in frame.iter_mut().zip(mic.drain(..FRAME)) {
            *slot = sample;
        }
        Some(frame)
    }

    pub fn clear_mic(&self) {
        lock(&self.mic).clear();
    }

    fn hear(&self, sound: &Sound) {
        let mut speakers = self.speakers();
        let speaker = match speakers.entry(sound.channel) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match Speaker::new(sound) {
                Some(s) => e.insert(s),
                None => return,
            },
        };
        speaker.receive(sound);
    }

    /// Mixes the next 20 ms of every voice into `out` (48 kHz, interleaved stereo).
    pub fn mix_frame(&self, out: &mut [[f32; 2]; FRAME]) {
        *out = [[0.0; 2]; FRAME];
        let (volume, deafened) = {
            let c = self.control();
            (c.volume, c.deafened)
        };
        let mut speakers = self.speakers();
        speakers.retain(|_, s| !s.queue.is_empty() || s.last_heard.elapsed() < SPEAKER_FORGOTTEN_AFTER);
        for speaker in speakers.values_mut() {
            if !speaker.primed {
                continue;
            }
            let (l, r) = (speaker.gain.0 * volume, speaker.gain.1 * volume);
            for slot in out.iter_mut() {
                let Some(sample) = speaker.queue.pop_front() else {
                    speaker.primed = false;
                    break;
                };
                if !deafened {
                    slot[0] += sample * l;
                    slot[1] += sample * r;
                }
            }
        }
        for slot in out.iter_mut() {
            slot[0] = soft_clip(slot[0]);
            slot[1] = soft_clip(slot[1]);
        }
    }
}

fn soft_clip(x: f32) -> f32 {
    if x.abs() <= 0.9 { x } else { x.signum() * (0.9 + 0.1 * ((x.abs() - 0.9) * 10.0).tanh()) }
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Left and right gain of a voice at `source` for a listener at `listener` looking along
/// `yaw` (Minecraft degrees: 0 faces south, 90 west), fading out linearly over `range` blocks.
pub fn spatial_gain(listener: [f64; 3], yaw: f32, source: [f64; 3], range: f64) -> (f32, f32) {
    let d = [source[0] - listener[0], source[1] - listener[1], source[2] - listener[2]];
    let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let fade = (1.0 - dist / range.max(1.0)).clamp(0.0, 1.0) as f32;
    // Quieter at the edge than linear, as voices fade in the world.
    let fade = fade * fade.sqrt();
    let flat = (d[0] * d[0] + d[2] * d[2]).sqrt();
    if flat < 0.5 {
        return (fade, fade);
    }
    let yaw = f64::from(yaw).to_radians();
    let right = [-yaw.cos(), -yaw.sin()];
    let pan = ((d[0] * right[0] + d[2] * right[1]) / flat).clamp(-1.0, 1.0);
    // Constant power, centre at full level, a voice to one side silent in the other ear
    // only when straight beside the listener.
    let angle = (pan + 1.0) * std::f64::consts::FRAC_PI_4;
    let l = (std::f64::consts::SQRT_2 * angle.cos()).min(1.0) as f32;
    let r = (std::f64::consts::SQRT_2 * angle.sin()).min(1.0) as f32;
    (fade * (0.25 + 0.75 * l), fade * (0.25 + 0.75 * r))
}

/// The voice server's address: the host the server names, else the game server's host.
pub fn voice_address(voice_host: &str, game_address: &str, port: u16) -> String {
    let host = voice_host.trim();
    if !host.is_empty() {
        // The server may name a host with its own port.
        if host.parse::<SocketAddr>().is_ok() {
            return host.to_owned();
        }
        if let Some((name, p)) = host.rsplit_once(':')
            && !name.contains(':')
            && p.parse::<u16>().is_ok()
        {
            return host.to_owned();
        }
        return join_host_port(host, port);
    }
    join_host_port(&game_host(game_address), port)
}

/// The host part of a joined address (`play.example.net:25565`, `[::1]:25565`, `1.2.3.4`).
pub fn game_host(address: &str) -> String {
    let address = address.trim();
    if let Some(rest) = address.strip_prefix('[')
        && let Some((host, _)) = rest.split_once(']')
    {
        return host.to_owned();
    }
    match address.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.parse::<u16>().is_ok() => host.to_owned(),
        _ => address.to_owned(),
    }
}

fn join_host_port(host: &str, port: u16) -> String {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

struct Link {
    socket: UdpSocket,
    to: SocketAddr,
    crypto: Crypto,
    secret: Secret,
}

impl Link {
    fn send(&self, packet: &Outbound) {
        let s = &self.secret;
        let datagram = packet::to_server(&self.crypto, s.version, s.connection_id, s.player, &s.key, packet);
        let _ = self.socket.send_to(&datagram, self.to);
    }
}

/// A running voice session; dropping it stops its threads.
pub struct Session {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Session {
    /// Starts the link to `address` (`host:port`); the name is looked up on the session's
    /// own thread so the game never waits for it.
    pub fn start(shared: Arc<Shared>, secret: Secret, address: String) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("amethyst-voice-net".into())
            .spawn(move || run(shared, secret, address, thread_stop))
            .ok();
        Self { stop, threads: thread.into_iter().collect() }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve(address: &str) -> Option<SocketAddr> {
    let all: Vec<SocketAddr> = address.to_socket_addrs().ok()?.collect();
    all.iter().find(|a| a.is_ipv4()).or(all.first()).copied()
}

fn run(shared: Arc<Shared>, secret: Secret, address: String, stop: Arc<AtomicBool>) {
    let Some(to) = resolve(&address) else {
        log::warn!("voice server {address} could not be found");
        shared.set_link(LinkState::Failed);
        return;
    };
    let bind: SocketAddr = if to.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
    let socket = match UdpSocket::bind(bind) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("voice socket could not open: {e}");
            shared.set_link(LinkState::Failed);
            return;
        }
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(20)));
    let send_socket = match socket.try_clone() {
        Ok(s) => s,
        Err(_) => {
            shared.set_link(LinkState::Failed);
            return;
        }
    };
    let link = Arc::new(Link { socket: send_socket, to, crypto: Crypto::new(&secret.key), secret: secret.clone() });
    log::info!("voice chat: connecting to {to} (protocol {})", secret.version.number());

    let encoder_stop = stop.clone();
    let encoder_shared = shared.clone();
    let encoder_link = link.clone();
    let encoder = std::thread::Builder::new()
        .name("amethyst-voice-mic".into())
        .spawn(move || run_encoder(encoder_shared, encoder_link, encoder_stop))
        .ok();

    let crypto = Crypto::new(&secret.key);
    let mut authenticated = false;
    let mut connected = false;
    let mut nonce = None;
    let mut last_try = Instant::now() - AUTH_RETRY;
    let mut last_keep_alive = Instant::now();
    let timeout = Duration::from_millis(u64::from(secret.keep_alive_ms) * 10);
    let mut buf = [0u8; 4096];

    while !stop.load(Ordering::Relaxed) {
        if !connected && last_try.elapsed() >= AUTH_RETRY {
            last_try = Instant::now();
            if authenticated {
                link.send(&Outbound::ConnectionCheck { nonce });
            } else {
                link.send(&Outbound::Authenticate);
            }
        }
        if connected && last_keep_alive.elapsed() > timeout {
            log::warn!("voice chat: the voice server stopped answering");
            shared.set_link(LinkState::Lost);
            connected = false;
            authenticated = false;
        }
        let n = match socket.recv_from(&mut buf) {
            Ok((n, from)) if from.ip() == to.ip() => n,
            Ok(_) => continue,
            Err(_) => continue,
        };
        match packet::from_server(&crypto, &buf[..n]) {
            Ok(Inbound::AuthenticateAck { nonce: n }) => {
                if !authenticated {
                    authenticated = true;
                    nonce = n;
                    last_try = Instant::now() - AUTH_RETRY;
                }
            }
            Ok(Inbound::ConnectionCheckAck) => {
                if authenticated && !connected {
                    connected = true;
                    last_keep_alive = Instant::now();
                    shared.set_link(LinkState::Connected);
                    log::info!("voice chat: connected");
                }
            }
            Ok(Inbound::Ping { id, timestamp }) => link.send(&Outbound::Pong { id, timestamp }),
            Ok(Inbound::KeepAlive) => {
                last_keep_alive = Instant::now();
                link.send(&Outbound::KeepAlive);
            }
            Ok(Inbound::Sound(sound)) => {
                if connected {
                    shared.hear(&sound);
                }
            }
            Err(_) => {}
        }
    }
    shared.sending.store(false, Ordering::Relaxed);
    if let Some(t) = encoder {
        let _ = t.join();
    }
}

fn new_encoder(codec: Codec) -> Option<OpusEncoder> {
    let app = match codec {
        Codec::Voip => Application::Voip,
        Codec::Audio => Application::Audio,
        Codec::LowDelay => Application::RestrictedLowDelay,
    };
    OpusEncoder::new(RATE as i32, 1, app).ok()
}

/// The level of a frame in dBFS.
pub fn level_db(frame: &[f32]) -> f32 {
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    let rms = (sum / frame.len().max(1) as f32).sqrt();
    if rms <= 1e-6 { -100.0 } else { (20.0 * rms.log10()).max(-100.0) }
}

/// Decides, frame by frame, whether the microphone is sent.
#[derive(Default)]
pub struct Activation {
    open_until: Option<Instant>,
}

impl Activation {
    pub fn decide(&mut self, c: &Control, level: f32, now: Instant) -> bool {
        if c.muted || c.deafened {
            self.open_until = None;
            return false;
        }
        let pressed = c.ptt_held || c.whisper_held;
        let hold = if c.push_to_talk {
            if pressed { Some(PTT_TAIL) } else { None }
        } else if level >= c.threshold_db || c.whisper_held {
            Some(VOICE_HANGOVER)
        } else {
            None
        };
        if let Some(hold) = hold {
            self.open_until = Some(now + hold);
        }
        self.open_until.is_some_and(|until| now < until)
    }
}

fn run_encoder(shared: Arc<Shared>, link: Arc<Link>, stop: Arc<AtomicBool>) {
    let Some(mut encoder) = new_encoder(link.secret.codec) else {
        log::warn!("voice chat: the Opus encoder could not start");
        return;
    };
    let mut activation = Activation::default();
    let mut sequence: i64 = 0;
    let mut was_sending = false;
    let mut out = [0u8; packet::MAX_OPUS];
    let max_packet = link.secret.mtu.saturating_sub(128).clamp(64, packet::MAX_OPUS);
    while !stop.load(Ordering::Relaxed) {
        let Some(mut frame) = shared.take_mic_frame() else {
            std::thread::sleep(Duration::from_millis(4));
            continue;
        };
        let control = shared.control().clone();
        for s in frame.iter_mut() {
            *s = (*s * control.mic_gain).clamp(-1.0, 1.0);
        }
        let level = level_db(&frame);
        shared.mic_level.store(level.to_bits(), Ordering::Relaxed);
        let connected = shared.link() == LinkState::Connected;
        let send = connected && activation.decide(&control, level, Instant::now());
        if send {
            if !was_sending && let Some(fresh) = new_encoder(link.secret.codec) {
                encoder = fresh;
            }
            if let Ok(n) = encoder.encode(&frame, FRAME, &mut out[..max_packet]) {
                link.send(&Outbound::Mic {
                    opus: out[..n].to_vec(),
                    sequence,
                    whispering: control.whisper_held,
                });
                sequence += 1;
            }
        } else if was_sending {
            link.send(&Outbound::Mic { opus: Vec::new(), sequence, whispering: false });
            sequence += 1;
        }
        was_sending = send;
        shared.sending.store(send, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::SoundKind;

    #[test]
    fn voices_pan_to_the_side_they_come_from() {
        // Facing south (+z); east (+x) is on the left.
        let (l, r) = spatial_gain([0.0; 3], 0.0, [5.0, 0.0, 0.0], 48.0);
        assert!(l > r, "{l} {r}");
        let (l, r) = spatial_gain([0.0; 3], 0.0, [0.0, 0.0, 5.0], 48.0);
        assert!((l - r).abs() < 1e-4);
        assert_eq!(spatial_gain([0.0; 3], 0.0, [60.0, 0.0, 0.0], 48.0), (0.0, 0.0));
    }

    #[test]
    fn addresses_fall_back_to_the_game_host() {
        assert_eq!(voice_address("", "play.example.net:25565", 24454), "play.example.net:24454");
        assert_eq!(voice_address("", "[::1]:25565", 24454), "[::1]:24454");
        assert_eq!(voice_address("voice.example.net", "x", 24454), "voice.example.net:24454");
        assert_eq!(voice_address("voice.example.net:3000", "x", 24454), "voice.example.net:3000");
        assert_eq!(game_host("1.2.3.4"), "1.2.3.4");
    }

    #[test]
    fn activation_follows_the_mode() {
        let now = Instant::now();
        let mut a = Activation::default();
        let mut c = Control::default();
        assert!(!a.decide(&c, 0.0, now));
        c.ptt_held = true;
        assert!(a.decide(&c, -90.0, now));
        c.ptt_held = false;
        assert!(a.decide(&c, -90.0, now + Duration::from_millis(100)));
        assert!(!a.decide(&c, -90.0, now + Duration::from_millis(400)));
        c.push_to_talk = false;
        assert!(a.decide(&c, -20.0, now));
        c.muted = true;
        assert!(!a.decide(&c, -20.0, now));
    }

    /// A voice server on this machine, speaking protocol 21: the client must authenticate,
    /// pass the connection check, answer keep-alives, and play what it is sent.
    #[test]
    fn a_session_connects_to_a_local_voice_server() {
        use crate::proto::{Codec, Version};
        use crate::wire::{Reader, Writer};

        let key = [42u8; 16];
        let crypto = Crypto::new(&key);
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let port = server.local_addr().unwrap().port();
        let secret = Secret {
            version: Version::V21,
            key,
            connection_id: Uuid(0xC0),
            port,
            player: Uuid(0xA1),
            codec: Codec::Voip,
            mtu: 1024,
            distance: 48.0,
            keep_alive_ms: 1000,
            groups_enabled: true,
            voice_host: String::new(),
            allow_recording: false,
        };
        let shared = Shared::new(Control::default());
        let mut session = Session::start(shared.clone(), secret, format!("127.0.0.1:{port}"));

        let mut buf = [0u8; 4096];
        let mut receive = |server: &UdpSocket| -> (Vec<u8>, SocketAddr) {
            let (n, from) = server.recv_from(&mut buf).unwrap();
            let mut r = Reader::new(&buf[..n]);
            assert_eq!(r.u8().unwrap(), 0xFF);
            assert_eq!(r.uuid().unwrap(), Uuid(0xC0));
            (crypto.open(r.byte_array(4096).unwrap()).unwrap(), from)
        };
        let send = |server: &UdpSocket, to: SocketAddr, plain: &[u8]| {
            let mut w = Writer::new();
            w.u8(0xFF).byte_array(&crypto.seal(plain));
            server.send_to(&w.finish(), to).unwrap();
        };

        let (auth, client) = receive(&server);
        assert_eq!(auth, [0x05]);
        let mut ack = vec![0x06];
        ack.extend_from_slice(&[7; 16]);
        send(&server, client, &ack);
        // Late authentication repeats are fine; the check must carry the nonce.
        let check = loop {
            let (p, _) = receive(&server);
            if p[0] == 0x09 {
                break p;
            }
        };
        assert_eq!(&check[1..], &[7; 16]);
        send(&server, client, &[0x0A]);
        send(&server, client, &[0x08]);
        let keep_alive = loop {
            let (p, _) = receive(&server);
            if p[0] == 0x08 {
                break p;
            }
        };
        assert_eq!(keep_alive, [0x08]);
        assert_eq!(shared.link(), LinkState::Connected);

        let mut enc = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        let mut out = [0u8; 1275];
        let n = enc.encode(&[0.1; FRAME], FRAME, &mut out).unwrap();
        let mut w = Writer::new();
        w.u8(0x03).uuid(Uuid(0xB2)).uuid(Uuid(0xB2)).byte_array(&out[..n]).i64(0).u8(0);
        send(&server, client, &w.finish());
        let deadline = Instant::now() + Duration::from_secs(2);
        while shared.talking().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shared.talking(), vec![Uuid(0xB2)]);
        session.stop();
    }

    #[test]
    fn a_voice_round_trips_through_opus_and_the_jitter_buffer() {
        let shared = Shared::new(Control::default());
        let mut enc = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        let mut out = [0u8; 1275];
        for seq in 0..4 {
            let tone: Vec<f32> = (0..FRAME).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
            let n = enc.encode(&tone, FRAME, &mut out).unwrap();
            shared.hear(&Sound {
                channel: Uuid(1),
                sender: Uuid(1),
                opus: out[..n].to_vec(),
                sequence: seq,
                kind: SoundKind::Group,
            });
        }
        assert_eq!(shared.talking(), vec![Uuid(1)]);
        let mut mix = [[0f32; 2]; FRAME];
        shared.mix_frame(&mut mix);
        assert!(mix.iter().any(|s| s[0].abs() > 0.01));
    }
}
