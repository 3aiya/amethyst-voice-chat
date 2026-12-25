# Amethyst Voice Chat

Proximity voice chat for [Horizon](https://github.com/horizon-rust/horizon) that works with servers running
**Simple Voice Chat** 2.6 or 2.7. Join such a server and talk with the players there, whether they play Java
Edition with Simple Voice Chat or Horizon with this mod.

- **Push to talk** (hold Caps Lock) or **voice activation** with an adjustable threshold.
- **Whisper** (unbound by default), **mute** (M) and **deafen** (N).
- **Positional voices**: nearby players are heard from where they stand, left or right, and fade with distance.
- **Groups**: list, join (with password), create (normal, open or isolated) and leave.
- **Per-player volume**, microphone volume and voice volume.
- **Microphone and speaker choice** without rejoining.
- A small HUD: your voice state in the bottom left, who is talking (with their face) and your group in the top left.

## Requirements

- A Horizon launcher that builds native mods (Amethyst Launcher or Horizon Launcher). This is a native mod: the
  launcher compiles it on your computer against the Horizon build you play. Native code runs with your rights.
- The server runs Simple Voice Chat (the mod or the plugin) and its voice UDP port is reachable. On other servers
  and in single player the mod does nothing.

## Install

From a release `.hmod`:

- **Amethyst Launcher**: right-click the Amethyst Horizon card, **Mods > Add file**, pick `amethyst_voice.hmod`,
  switch it on and allow native mods when asked, then press **Play**. The first start downloads Rust, MinGW-w64 and
  Horizon's SDK (about 800 MB) and builds the mod; later starts reuse the build.
- **Horizon Launcher**: open **Mods**, install the file into your instance, allow native code when asked, then
  **Build**.

From source:

```sh
cargo install --locked --git https://github.com/horizon-rust/horizon cargo-horizon-mod
cargo horizon-mod build      # writes target/horizon-mod/amethyst_voice.hmod
```

## Keys

| Action | Default |
| --- | --- |
| Push to talk (hold) | Caps Lock |
| Whisper (hold) | not bound |
| Open voice chat settings | V |
| Mute microphone | M |
| Deafen | N |
| Switch push to talk / voice activation | not bound |

Rebind them in **Options > Controls > Amethyst Voice Chat**. Settings (on/off, activation, threshold, volumes, HUD)
open with **V** in game, or from **Options > Mods > Amethyst Voice Chat > Config**.

## Commands

| Command | |
| --- | --- |
| `/avc` | Status, mode and your microphone level |
| `/avc help` | All commands |
| `/avc mute`, `unmute`, `deafen`, `undeafen` | |
| `/avc groups` | The server's groups |
| `/avc join <group> [password]`, `/avc leave` | |
| `/avc create <name> [password] [normal\|open\|isolated]` | Make a group and join it |
| `/avc volume <player> <0-200>` | One player's volume, in percent |
| `/avc devices`, `/avc input <n>`, `/avc output <n>` | Pick the microphone and speakers (0 = system default) |

## Network and privacy

- On a server with Simple Voice Chat, the mod asks the server for voice chat over the game connection
  (`voicechat:*` plugin messages), then exchanges AES-128-GCM encrypted voice with the voice server the game
  server names, over UDP. It connects to nothing else.
- The microphone opens when voice chat connects and closes when you leave the server or turn voice chat off.
  Your voice is sent only while push to talk or whisper is held (plus a short tail), or with voice activation
  while you are louder than the threshold, never while muted or deafened.
- Nothing is recorded. Per-player volumes and the chosen devices are kept in
  `horizon-mod-data/amethyst_voice/`.

## How it is built

| File | |
| --- | --- |
| `src/lib.rs` | The hooks: keys, settings, commands, HUD; the only part that talks to the game |
| `src/client.rs` | The handshake, players and groups, commands; no game API, so it is unit tested |
| `src/voice.rs` | The voice session: UDP link, Opus encoder, decoders, jitter buffers, positional gain |
| `src/audio.rs` | Microphone and speakers through `cpal`, resampled to and from 48 kHz |
| `src/proto.rs`, `src/packet.rs`, `src/wire.rs` | The wire formats |

`cargo test` runs the tests, including a session against a voice server on this machine.

## Credits and licence

MIT. Works with servers running [Simple Voice Chat](https://github.com/henkelmax/simple-voice-chat) by Max
Henkel. This mod is not affiliated with Simple Voice Chat. It implements the protocol for interoperability and
contains none of Simple Voice Chat's code, text or art. Opus codec: [rusty-opus](https://crates.io/crates/rusty-opus).
