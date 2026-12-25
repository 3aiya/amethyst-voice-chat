//! Amethyst Voice Chat: proximity voice chat for Horizon that works with servers running
//! Simple Voice Chat (2.6 and 2.7).
//!
//! * [`client`] talks to the server over plugin messages and decides what the player hears
//!   and sends; it knows nothing of the game's API.
//! * [`voice`] runs the voice session on threads of its own: UDP to the voice server, Opus,
//!   jitter buffers. [`audio`] owns the sound devices.
//! * This file is the only part that speaks to the game: the hooks hand the client what the
//!   game knows each tick and carry out what it asks for.
//!
//! Written for interoperability from the protocol's wire layout; no code, text or art of
//! Simple Voice Chat is included, and this mod is not affiliated with it.

#[cfg(not(target_arch = "wasm32"))]
pub mod audio;
#[cfg(target_arch = "wasm32")]
#[path = "audio_stub.rs"]
pub mod audio;
pub mod client;
pub mod packet;
pub mod proto;
pub mod voice;
pub mod wire;

use client::{Client, Hud, Keys, Settings, Status, Tick};
use mod_api::{
    ClientHost, Command, CommandEvent, ConfigPath, Corner, DrawContext, Flow, GuiDraw, Hooks, Identifier,
    KeyRegistration, Registrar, RegistrationContext, ServerboundPlayPacket, SettingSpec, Text,
};
use mod_api::text::TextContent;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;
use wire::Uuid;

pub const MOD_ID: &str = "amethyst_voice";

const KEY_PTT: &str = "push_to_talk";
const KEY_WHISPER: &str = "whisper";
const KEY_MUTE: &str = "mute";
const KEY_DEAFEN: &str = "deafen";
const KEY_MODE: &str = "toggle_mode";
const KEY_SETTINGS: &str = "open_settings";

const S_ENABLED: &str = "enabled";
const S_ACTIVATION: &str = "activation";
const S_THRESHOLD: &str = "threshold";
const S_MIC_GAIN: &str = "mic_gain";
const S_VOLUME: &str = "volume";
const S_HUD: &str = "hud";

/// How far around the player other players are looked up for positional voices.
const PLAYER_SCAN: f64 = 128.0;

struct State {
    client: Client,
    loaded: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

fn with_client<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = state();
    let s = guard.get_or_insert_with(|| State { client: Client::new(true), loaded: false });
    f(s)
}

fn label(key: &str) -> String {
    format!("{MOD_ID}.setting.{key}")
}

fn with_tooltip(spec: SettingSpec, key: &str) -> SettingSpec {
    spec.tooltip(format!("{}.tooltip", label(key)))
}

fn settings(host: &dyn ClientHost) -> Settings {
    let d = Settings::default();
    Settings {
        enabled: host.setting_bool(S_ENABLED).unwrap_or(d.enabled),
        push_to_talk: host.setting_choice(S_ACTIVATION).unwrap_or(0) == 0,
        threshold_db: host.setting_f64(S_THRESHOLD).map_or(d.threshold_db, |v| v as f32),
        mic_gain: host.setting_f64(S_MIC_GAIN).map_or(d.mic_gain, |v| (v / 100.0) as f32),
        volume: host.setting_f64(S_VOLUME).map_or(d.volume, |v| (v / 100.0) as f32),
        hud: host.setting_bool(S_HUD).unwrap_or(d.hud),
    }
}

fn clicks(host: &mut dyn ClientHost, key: &str) -> u32 {
    let mut n = 0;
    while n < 16 && host.consume_click(MOD_ID, key) {
        n += 1;
    }
    n
}

/// The local player's eyes and yaw.
fn listener(host: &dyn ClientHost) -> Option<([f64; 3], f32)> {
    let me = host.local_player()?.entity();
    let at = me.position(host)?;
    let [yaw, _] = me.rotation(host)?;
    Some(([at[0], at[1] + client::EYE_HEIGHT, at[2]], yaw))
}

/// The other players loaded around this one, by UUID, with where their eyes are.
fn players(host: &dyn ClientHost, around: [f64; 3]) -> Vec<(Uuid, [f64; 3])> {
    let Some(level) = host.client_session().client_level() else {
        return Vec::new();
    };
    let own = host.local_player().map(|p| p.uuid());
    let r = PLAYER_SCAN;
    let entities = level
        .entities_in(host, [around[0] - r, around[1] - r, around[2] - r], [around[0] + r, around[1] + r, around[2] + r])
        .unwrap_or_default();
    entities
        .into_iter()
        .filter_map(|entity| {
            if entity.kind(host)?.id(host) != "minecraft:player" {
                return None;
            }
            let uuid = entity.known_uuid(host)?;
            if Some(uuid) == own {
                return None;
            }
            let at = entity.position(host)?;
            Some((Uuid(uuid), [at[0], at[1] + client::EYE_HEIGHT, at[2]]))
        })
        .collect()
}

/// The translation key of Simple Voice Chat's "your version isn't compatible" chat line.
const INCOMPATIBLE_KEY: &str = "message.voicechat.incompatible_version";

/// Whether `text`, its arguments or its children use the translation `key`.
fn has_translation(text: &Text, key: &str) -> bool {
    let mut pending = vec![text];
    while let Some(t) = pending.pop() {
        if let TextContent::Translatable { key: k, arguments, .. } = &t.content {
            if k == key {
                return true;
            }
            pending.extend(arguments);
        }
        pending.extend(&t.children);
    }
    false
}

fn send_message(host: &mut dyn ClientHost, channel: &str, data: &[u8]) {
    let Ok(id) = Identifier::parse("minecraft:custom_payload") else {
        return;
    };
    let body = proto::custom_payload_body(channel, data);
    if let Err(e) = host.send_packet(ServerboundPlayPacket::new(id, body)) {
        log::warn!("voice chat: sending {channel} failed: {e:?}");
    }
}

fn say(host: &mut dyn ClientHost, line: &str) {
    let _ = host.chat_line(Text::literal(format!("[Voice] {line}")));
}

fn read_file(host: &dyn ClientHost, path: &str) -> Option<String> {
    let path = ConfigPath::new(path).ok()?;
    String::from_utf8(host.data_files().read(&path).ok()?).ok()
}

fn write_file(host: &dyn ClientHost, path: &str, text: &str) {
    if let Ok(p) = ConfigPath::new(path)
        && let Err(e) = host.data_files().write(&p, text.as_bytes())
    {
        log::warn!("voice chat: saving {path} failed: {e:?}");
    }
}

#[derive(Default)]
pub struct VoiceMod;

#[mod_api::horizon_mod]
impl Hooks for VoiceMod {
    fn register(&self, r: &mut dyn Registrar, _: &RegistrationContext) {
        let category = format!("{MOD_ID}.key.category");
        for (id, key) in [
            (KEY_PTT, "key.keyboard.caps.lock"),
            (KEY_WHISPER, "key.keyboard.unknown"),
            (KEY_MUTE, "key.keyboard.m"),
            (KEY_DEAFEN, "key.keyboard.n"),
            (KEY_MODE, "key.keyboard.unknown"),
            (KEY_SETTINGS, "key.keyboard.v"),
        ] {
            r.register_key_mapping(
                KeyRegistration::new(id, key).label(&format!("{MOD_ID}.key.{id}")).category(&category),
            );
        }
        let specs = [
            (S_ENABLED, SettingSpec::toggle(S_ENABLED, label(S_ENABLED), true)),
            (
                S_ACTIVATION,
                SettingSpec::choice(S_ACTIVATION, label(S_ACTIVATION), [label("activation.ptt"), label("activation.voice")], 0),
            ),
            (S_THRESHOLD, SettingSpec::range(S_THRESHOLD, label(S_THRESHOLD), -80.0, 0.0, 1.0, -45.0)),
            (S_MIC_GAIN, SettingSpec::range(S_MIC_GAIN, label(S_MIC_GAIN), 0.0, 300.0, 5.0, 100.0)),
            (S_VOLUME, SettingSpec::range(S_VOLUME, label(S_VOLUME), 0.0, 200.0, 5.0, 100.0)),
            (S_HUD, SettingSpec::toggle(S_HUD, label(S_HUD), true)),
        ];
        for (key, spec) in specs {
            let spec = with_tooltip(spec, key);
            if let Err(e) = r.register_setting(spec) {
                log::warn!("voice chat: a setting was refused: {e:?}");
            }
        }
    }

    fn client_tick_pre(&self, host: &mut dyn ClientHost, _: &mut mod_api::ClientTickPreEvent) {
        if !host.on(MOD_ID) {
            return;
        }
        // Voice runs only on another machine's server, never in single player.
        let server = host
            .client_session()
            .client_server()
            .filter(|s| !s.integrated_local)
            .and_then(|s| s.address);
        // The handshake starts once the player is in the world (the play phase).
        let in_world = host.local_player().is_some();
        let playing = host.playing();
        let keys = Keys {
            ptt: playing && host.is_down(MOD_ID, KEY_PTT),
            whisper: playing && host.is_down(MOD_ID, KEY_WHISPER),
            mute_clicks: clicks(host, KEY_MUTE),
            deafen_clicks: clicks(host, KEY_DEAFEN),
            mode_clicks: clicks(host, KEY_MODE),
        };
        let settings = settings(&*host);
        let listener = server.as_ref().and_then(|_| listener(&*host));
        let players = listener.map(|(eye, _)| players(&*host, eye)).unwrap_or_default();

        let out = with_client(|s| {
            if !s.loaded {
                s.loaded = true;
                s.client.load(|p| read_file(&*host, p));
            }
            s.client.tick(Tick {
                server: server.as_deref(),
                in_world,
                settings,
                keys,
                listener,
                players: &players,
                now: Instant::now(),
            })
        });
        for (channel, data) in &out.messages {
            send_message(host, channel, data);
        }
        for line in &out.chat {
            say(host, line);
        }
        if let Some(ptt) = out.set_push_to_talk {
            host.set_setting(MOD_ID, S_ACTIVATION, if ptt { "0" } else { "1" });
        }
        for (path, text) in &out.files {
            write_file(&*host, path, text);
        }
        // Works in single player too, so voice chat can be set up before joining a server.
        if clicks(host, KEY_SETTINGS) > 0 && !host.open_mod_settings(MOD_ID) {
            log::warn!("voice chat: the settings page didn't open");
        }
    }

    fn client_packet(&self, _: &mut dyn ClientHost, event: &mut mod_api::ClientPacketEvent<'_>) {
        if let Some(payload) = &event.packet.custom_payload
            && payload.channel.starts_with("voicechat:")
        {
            with_client(|s| s.client.message(&payload.channel, &payload.data));
        }
    }

    fn client_chat_received(&self, _: &mut dyn ClientHost, event: &mut mod_api::ClientChatReceivedEvent<'_>) -> Flow {
        // A Simple Voice Chat server answers a version it doesn't speak with this message.
        if event.system
            && has_translation(event.message, INCOMPATIBLE_KEY)
            && with_client(|s| s.client.refused())
        {
            return Flow::Cancel;
        }
        Flow::Continue
    }

    fn client_disconnecting(&self, _: &dyn ClientHost, _: &mut mod_api::ClientDisconnectingEvent) {
        with_client(|s| s.client.leave());
    }

    fn client_stopping(&self, _: &mut dyn ClientHost, _: &mut mod_api::ClientStoppingEvent) {
        with_client(|s| s.client.leave());
    }

    fn register_client_commands(&self, _: &mut dyn ClientHost, event: &mut mod_api::RegisterClientCommandsEvent<'_>) {
        for usage in [
            "avc",
            "avc help",
            "avc mute",
            "avc unmute",
            "avc deafen",
            "avc undeafen",
            "avc groups",
            "avc join <group:word> [password:word]",
            "avc leave",
            "avc create <name:word> [rest:text]",
            "avc volume <player:word> <percent:integer>",
            "avc devices",
            "avc input <number:integer>",
            "avc output <number:integer>",
        ] {
            event.commands.push(Command::new(usage));
        }
    }

    fn command(&self, host: &mut dyn ClientHost, event: &mut CommandEvent<'_>) -> Flow {
        if !host.on(MOD_ID) {
            return Flow::Continue;
        }
        let Some(lines) = with_client(|s| s.client.command(event.command)) else {
            return Flow::Continue;
        };
        for line in &lines {
            say(host, line);
        }
        Flow::Cancel
    }

    fn render_gui_post(&self, host: &dyn ClientHost, event: &mut mod_api::RenderGuiPostEvent<'_>) {
        if !host.on(MOD_ID) {
            return;
        }
        // Never wait on the game thread's lock from a frame.
        let hud = match STATE.try_lock() {
            Ok(guard) => guard.as_ref().and_then(|s| s.client.hud()),
            Err(_) => None,
        };
        if let Some(hud) = hud {
            draw_hud(host, &mut *event.draw, event.corners, &hud);
        }
    }
}

const WHITE: u32 = 0xFFFF_FFFF;
const GREY: u32 = 0xFFAA_AAAA;
const GREEN: u32 = 0xFF55_FF55;
const RED: u32 = 0xFFFF_5555;
const YELLOW: u32 = 0xFFFF_FF55;
const AMETHYST: u32 = 0xFFC3_8CFF;

fn status_line(status: &Status) -> Option<(String, u32)> {
    Some(match status {
        Status::Hidden => return None,
        Status::Disabled => ("Voice off".to_owned(), GREY),
        Status::Connecting => ("Voice connecting...".to_owned(), YELLOW),
        Status::Lost => ("Voice reconnecting...".to_owned(), YELLOW),
        Status::Failed => ("Voice unavailable".to_owned(), RED),
        Status::Ready { deafened: true, .. } => ("Deafened".to_owned(), RED),
        Status::Ready { muted: true, .. } => ("Muted".to_owned(), RED),
        Status::Ready { sending: true, whispering: true, .. } => ("Whispering".to_owned(), AMETHYST),
        Status::Ready { sending: true, .. } => ("Talking".to_owned(), GREEN),
        Status::Ready { push_to_talk: true, .. } => ("Push to talk".to_owned(), GREY),
        Status::Ready { .. } => ("Voice activation".to_owned(), GREY),
    })
}

/// A small microphone: a capsule on a stand.
fn draw_mic(draw: &mut dyn DrawContext, x: f32, y: f32, colour: u32) {
    draw.fill([x + 3.0, y + 1.0, 4.0, 6.0], colour);
    draw.fill([x + 1.0, y + 5.0, 1.0, 2.0], colour);
    draw.fill([x + 8.0, y + 5.0, 1.0, 2.0], colour);
    draw.fill([x + 2.0, y + 7.0, 6.0, 1.0], colour);
    draw.fill([x + 4.5, y + 8.0, 1.0, 1.0], colour);
    draw.fill([x + 3.0, y + 9.0, 4.0, 1.0], colour);
}

fn draw_hud(host: &dyn ClientHost, draw: &mut dyn DrawContext, corners: &mut mod_api::Corners, hud: &Hud) {
    if host.native_corner_shown(Corner::BottomLeft)
        && let Some((text, colour)) = status_line(&hud.status)
    {
        let w = 14.0 + draw.text_width(&text) + 4.0;
        let (x, y) = corners.place(Corner::BottomLeft, w, 12.0);
        draw.fill([x, y, w, 12.0], 0x9000_0000);
        draw_mic(draw, x + 2.0, y + 1.0, colour);
        if matches!(hud.status, Status::Ready { muted: true, .. } | Status::Ready { deafened: true, .. }) {
            // Struck through.
            for i in 0..10 {
                draw.fill([x + 2.0 + i as f32, y + 1.0 + i as f32, 1.0, 1.0], RED);
            }
        }
        draw.text(&text, [x + 14.0, y + 2.0], colour, true);
    }
    if host.native_corner_shown(Corner::TopLeft) {
        if let Some(group) = &hud.group {
            let text = format!("Group: {group}");
            let w = draw.text_width(&text) + 6.0;
            let (x, y) = corners.place(Corner::TopLeft, w, 12.0);
            draw.fill([x, y, w, 12.0], 0x9000_0000);
            draw.text(&text, [x + 3.0, y + 2.0], AMETHYST, true);
        }
        let max = (draw.size()[1] / 24.0).floor().max(3.0) as usize;
        for (uuid, name) in hud.talking.iter().take(max) {
            let w = draw.text_width(name) + 22.0;
            let (x, y) = corners.place(Corner::TopLeft, w, 16.0);
            draw.fill([x, y, w, 16.0], 0x7000_0000);
            let _ = draw.gui_paint(&[GuiDraw::PlayerFace {
                uuid: uuid.0,
                x: (x + 1.0) as i32,
                y: (y + 1.0) as i32,
                size: 14,
                hat: true,
                flip: false,
                color: WHITE,
            }]);
            // A green frame: this player is talking.
            draw.fill([x, y, 16.0, 1.0], GREEN);
            draw.fill([x, y + 15.0, 16.0, 1.0], GREEN);
            draw.fill([x, y + 1.0, 1.0, 14.0], GREEN);
            draw.fill([x + 15.0, y + 1.0, 1.0, 14.0], GREEN);
            draw.text(name, [x + 19.0, y + 4.0], WHITE, true);
        }
    }
}
