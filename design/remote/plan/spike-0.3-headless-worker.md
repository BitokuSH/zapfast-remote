# Spike 0.3: headless worker

Question (phase 0, step 0.3): what stops `backend::worker` from compiling
without `gui`?

Answer: very little that is structural. With 41 dependencies made optional
under `gui` and about 40 small, mechanical edits, `cargo check
--no-default-features --features server --lib` succeeds, and the default
build (`gui,local`) still checks with no warnings. The only blocker that is
more than a `cfg` or a moved function is the call media in `calls.rs`, which
phase 6.1 already plans to split.

**Verdict: go for ADR-011 (one crate, Cargo features).** A general `Host`
trait is not needed. Two seams are real runtime polymorphism and get a trait:
the archive key store (keyring-core's own `CredentialStoreApi`, no new trait)
and call media (`CallMedia`, phase 6.1). Everything else is `cfg`.

## Method

- Throwaway git worktree at the commit that added the feature skeleton, own
  `target/`. No spike code is committed; this file is the only output.
- Made GUI and device crates optional (`dep:`) under `gui`, the OS keyring
  stores optional under `local`, gated UI modules in `src/lib.rs`, then built
  `cargo check --no-default-features --features server --lib` and fixed each
  layer until it compiled. Line numbers below are in the original tree.
- Four rounds: 126 errors (name resolution), then 24 (calls and stragglers),
  then 10 (calls reaching into device structs), then 0 with 9 dead-code
  warnings.
- Result: the server build resolves 477 crates against 829 for the default
  build. `cargo tree -i` finds no egui, eframe, winit, wayland-client, zbus,
  ashpd, cpal, rodio, fastframe-audio, sonora, nokhwa, linuxvideo or rfd.
- Not run: tests, binaries, clippy, macOS and Windows (only Linux was
  compiled; the per-target dependency lists were edited by analogy).

## Dependencies

Optional under `gui` (41): `eframe`, `egui`, `egui_extras`, `skrifa`,
`resvg`, `rfd`, `arboard`, `open`, `rodio`, `rtrb`, `sonora`, `sonora-aec3`,
`symphonia`; `fastframe-` `icons`, `fonts`, `emoji`, `text`, `theme`,
`tray`, `shell`, `titlebar`, `instance`, `scroll`, `desktop`, `dock`,
`autostart`, `notifications`, `power`, `audio`, `update`, `ui`; per target
`zbus`, `linuxvideo`, `raw-window-handle`, `wl-clipboard-rs`, `winit`,
`tray-icon`, `objc2`, `objc2-app-kit`, `nokhwa`, `windows`.

Optional under `local` (3): `zbus-secret-service-keyring-store`,
`apple-native-keyring-store`, `windows-native-keyring-store`.

Must stay for `engine`: `whatsapp-rust`, `tokio`, `rusqlite`,
`keyring-core`, `opus` and `ogg` (voice notes are encoded in the worker),
`openh264` and `mp4` (the worker reads a poster frame of a sent video),
`image`, `rasterlottie`, `webp-animation`, `libwebp-sys2`, `zip`,
`emojis` (sticker metadata and search use it; first tried optional, had to
come back), `reqwest`, `ureq`, `rustls`, `qrcode`, `fastframe-i18n`,
`fastframe-log` (`redact`), `fastframe-file`, `mime_guess2`, `phonenumber`,
`jiff`. Left non-optional and unverified: `libc`, `windows-sys`,
`objc2-foundation` (locale clock format; probably fine headless).

The `zapfast` binary needs `required-features = ["gui"]`.

## Blockers by category

### 1. GUI types in `Command` and `Event` (20 sites)

| Site | Type | Fix |
| --- | --- | --- |
| `backend.rs:936`, `:1570` (`PicturePreviewReady`) | `egui::ColorImage` | neutral `Rgba { size, pixels }` |
| `backend.rs:1759-1760` (`Event::CallVideo`), `calls.rs:21`, `:542-547` (`VideoTick`) | `Arc<egui::ColorImage>` | same `Rgba`; app converts at texture upload (7 sites in `app.rs`) |
| `backend.rs:928-960`, `:1569-1580`, `model.rs:2542`, `:2555` | `crate::app::AttachmentId` (a `u64` alias, `app.rs:1178`) | move the alias to `model` |
| `backend.rs:1334-1338`, `:1774`, `:1779` | `crate::updates::*` | `cfg(gui)` on `CheckForUpdates`, `InspectUpdate`, `DownloadUpdate`, `InstallUpdate`, `UpdateSupport`, `UpdateDownloaded` (Local class) |
| `backend.rs:1939` | `fastframe_shell::Waker` | `cfg(gui)` re-export; elsewhere a small `Waker` with `clone` and `wake` (the hub's notifier on the server). Engine uses only `clone` (35) and `wake` (40) |
| `backend.rs:2100` | `egui::Context` (demo only) | already `cfg(any(test, demo))`; make it `all(.., gui)` |

`Rgba` should keep the premultiplied RGBA bytes egui uses so the UI side can
build a `ColorImage` without a per-pixel conversion; measure the copy for
720p call frames before settling.

### 2. UI-only items in `model.rs` (2)

- `model.rs:2968` `enum Action` (views to app) references `ui::list_nav::Step`
  (`:3624`), `app_lock::FormMode` (`:3758`), `app::ComposerMention`
  (`:3798`), `app::AttachmentId`, theme and font settings. Fix: `cfg(gui)`
  on the enum (it never reaches the worker).
- `model.rs:1462` calls `markup::links`: see category 6.

### 3. File dialogs in the worker (14 sites, 14 commands)

`rfd::FileDialog` runs on `spawn_blocking` in the worker:
`worker.rs:8539` (`PickFiles`), `:8685` (`PickChatSound`), `:8704`
(`PickDownloadFolder`), `:8723` (`PickWallpaperImage`), `:8747`
(`PickProfilePicture`), `:8835` (`PickGroupPicture`), `:8924`
(`PickNotificationSound`), `:8943` (`SaveAttachmentAs`), `:9034`
(`SaveAttachments`), `:9098` (`PickStickerPicture`), `:9227`
(`PickStickerArchive`); `worker/chat_export.rs:150` (`ExportChat`),
`worker/new_group.rs:27` (`PickNewGroupPicture`), `worker/statuses.rs:531`
(`PickStatusImage`).

Two kinds: pure local picks (sounds, folder, wallpaper, save-as) and picks
that continue into the engine through a command that already takes a path
(`Picked`, `SetProfilePicture`, `SetGroupPicture`, `StickerPicturePicked`,
`StickerPackImported`). Fix for 2.1: `cfg(gui)` on the 14 variants and arms
(ADR-003 Local class). For the remote client (phase 3) the dialog moves to
the window side and sends the existing path command with a blob reference.
Chat export also writes the file locally, so it is a phase 3 question.

### 4. Other OS integration in the worker (8 arms)

- Opener: `worker.rs:8987` `ShowFileInFolder`, `:9020` `OpenLog`
  (`crate::opener`, uses `open` and `zbus`).
- Wallpaper: `:8716` `PickWallpaperImage`, `:8741` `RemoveWallpaperImage`
  (`crate::wallpaper`, uses `resvg` and egui).
- Updates: `:9552` `InspectUpdate`, `:9565` `DownloadUpdate`, `:9587`
  `InstallUpdate`, `:9598` `CheckForUpdates` (`crate::updates`).

Fix: `cfg(gui)` with the variants; all are Local class.

### 5. Keyring (1 function)

`archive/encryption.rs:141` `platform_store()` picks the OS store per target.
keyring-core already abstracts stores (`CredentialStoreApi`), and the tests
use its mock. Fix: `cfg(feature = "local")` on the OS branch; under `server`
return a key-file store (ADR-013, `ZAPFAST_KEY_FILE`, `0600`, created on
first start, never a fallback). About 80 lines in `src/remote/`. The rest of
the archive (SQLCipher, migration) compiled unchanged.

### 6. Shared modules that mix engine and UI code (12 items)

| Site | Needed by engine | Fix |
| --- | --- | --- |
| `markup.rs:10-292` (egui `LayoutJob`, cache, paint) vs `:294+` (parser) | `links`, `plain` (`model.rs:1462`, `worker.rs:17476`) | `cfg(gui)` on the layout half, or move the parser to `markup/parse.rs`; 21 items gated in the spike |
| `a11y.rs:43` `fill`; `a11y.rs:300`, `:315` use `ui::calls::Entry` | `fill` (`worker.rs:4971`, `:9058`) | move `fill` to `i18n`, gate `a11y` |
| `animation.rs:720` `poster` decodes through `decode_mp4_from` (`:614`), which yields egui frames | `worker.rs:15348` | split MP4 decode to neutral RGB frames; `Poster` itself is neutral |
| `audio.rs:82` `supported_speed` | `archive.rs:1152` | move with `SPEEDS` to `model` |
| `app.rs:37` `PAGE` | `worker.rs:77` | move to `model` |
| `app.rs:1295` `Pending::is_view_once_photo_file` | `worker.rs:13009` | move to `util` |
| `backend/picture_edit.rs:24-45` `preview` builds `egui::ColorImage` | `PreparePicturePreview` arm (`worker.rs:9173`) | return `Rgba`, or `cfg(gui)` the pair (Local class) |
| `settings.rs:420` `Settings` holds theme caches and window geometry (`:326`, `:765`, `:769`, `:794-806`) | only `NotificationSound`, `DevicePreferences`, `hex` | `cfg(gui)` on `Settings`, its `Default`, its `impl`, `WallpaperColor::color32` and `AccountSettings::from_legacy` (`:996`); engine types stay ungated |
| `util.rs:191-195` GNOME clock via `fastframe_desktop` | clock format | `cfg(gui)`, `None` headless |
| `util.rs:931-936` `resvg` logo raster | tray and notification icons | `cfg(gui)` |
| `paths.rs:60` `eframe::storage_dir` in the legacy-name migration | migration | `cfg(gui)` (the server has no legacy layout) |

Modules gated whole under `gui` with no engine fallout: `account`,
`animation`, `announcer`, `app`, `app_lock`, `appearance`, `audio`,
`autostart`, `backdrop`, `bidi`, `bounded_image`, `call_audio`,
`call_tones`, `camera`, `clipboard`, `demo`, `emoji`, `image_cache`,
`image_preview`, `ime`, `lottie`, `macos`, `media_pause`, `motion`, `nav`,
`notify`, `opener`, `qr`, `single_instance`, `theme`, `timestretch`,
`transcript`, `ui`, `updates`, `video`, `wallpaper`, `a11y`.

Compiled unchanged: every `archive/*` module, every `backend/worker/*`
module except the three dialogs, `proxy`, `transport`, `privacy`, `i18n`,
`video_rate`, `call_diag`, `group_admin`, `new_group`, `sticker_*`,
`mentions`, `safety`, `diagnostics`.

### 7. Call media (33 sites, the one structural item)

`calls.rs` mixes the phase machine (`:58-445`, `:1616-1975`, `Call` impl
`:1975-3733`) with the device pipeline (`:456-1600`). `Call` owns the
devices:

- `crate::call_audio` (fastframe-audio, sonora): `:458-459`, `:489`, `:497`,
  and `FarEnd::new` plus `AudioInput::spawn`/`AudioOutput::spawn` at
  `:2016`, `:2161`, `:2266`, `:2716`.
- `crate::camera` (linuxvideo, nokhwa): `:432`, `:474`, `:566`, `:1010`,
  `:1075`, `:1215`, `:1272-1275`.
- `crate::video` (YUV to `ColorImage`): `:1363`, `:1497`, `:1517`.
- Field and method reaches into device structs, not an interface:
  `mic.fell_back` and `speaker.fell_back` (`:2584`, `:2592`), `opens`,
  `stalls`, `restarts` counters (`:3296-3305`), `source.fps/stop/skip`
  (`:1018`, `:1023`, `:1032`, `:1269`).
- The worker enumerates devices: `RefreshCallDevices` (`worker.rs:8172`),
  `resolve_devices` (`worker/calls.rs:1513`).

The spike replaced the three modules with about 110 lines of null stand-ins
under `not(gui)` (no cameras, no audio devices, `unavailable` says so) and
the rest compiled. Fix for 2.1: a `calls::media` facade with the real
modules under `gui` and a null implementation otherwise; turn the field
reaches into methods (`fell_back()`, `counters()`); the server routes every
offer through the existing `ring_on_phone_only` path and refuses
`StartCall` until phase 6 replaces the null media with `RemoteMedia`. That
facade is the start of phase 6.1's `CallMedia`.

### 8. Tests (not compiled in the spike)

`worker/blocking.rs:249-269` builds `App::headless`, `demo::populate` and an
`egui::Context`; `worker/calls.rs:1818` builds a `ColorImage`; `markup.rs`
tests and the `calls.rs` tests that use `call_audio::fake` need devices.
Fix: `cfg(all(test, feature = "gui"))` on those tests, or neutral types
where category 1 already provides them.

## Size of the change

Spike diff (throwaway): 14 files, +284 / -75, of which about 110 lines are
the device stand-ins and 30 the Cargo feature lists.

Estimate for phase 2.1 done properly: about 18 upstream files touched,
roughly 400 to 550 changed lines, almost all `cfg` attributes and moved
small functions; plus new code: key-file store (about 80 lines), null call
media (about 120), `Rgba` and its conversion (about 40). Largest single
upstream edits: `Cargo.toml`, `src/lib.rs`, `backend.rs`, `worker.rs`
(22 arms), `calls.rs`, `settings.rs`, `markup.rs`.

## Commits for phase 2.1

Each compiles and passes the default checks on its own.

1. Move engine-needed items out of UI modules, no behaviour change:
   `AttachmentId` and `PAGE` to `model`, `is_view_once_photo_file` to
   `util`, `a11y::fill` to `i18n`, `supported_speed` and `SPEEDS` to
   `model`.
2. Split `markup` parsing from layout (or `cfg(gui)` the layout half).
3. Split `animation`'s MP4 decode so `poster` yields neutral frames.
4. Add `Rgba`; use it in `PicturePreviewReady`, `Event::CallVideo`,
   `VideoTick` and `video::rgb_image`; convert in `app.rs`.
5. Neutral `Waker` alias with a headless implementation.
6. `calls::media` facade: methods instead of field reaches, then the null
   implementation behind `not(gui)`; server rings on the phone only.
7. Key store: `cfg(local)` on the OS keyring, key-file store for `server`.
8. `cfg(gui)` on Local-class commands, events and their worker arms (14
   dialogs, opener 2, wallpaper 2, updates 4 plus 2 events), on `Action`,
   and on the GUI parts of `settings`, `util` and `paths`.
9. `Cargo.toml`: optional dependencies, `required-features` on `zapfast`;
   `src/lib.rs` module gates; test gates (category 8).
10. CI and `takt`: check, clippy and test `--no-default-features --features
    server`; keep the default matrix.

## Secondary: the remote-only client (`gui,remote`, no whatsapp-rust)

Not built in this spike; found by reading. Protocol types reach code the
remote client needs:

- `calls.rs:25-28` imports `Jid`, `CallAction`, `IncomingCall` and voip
  types, while the UI uses `calls::CallUpdate`, `CallPhase`, `GroupCall`,
  `DeviceList`, `DeviceKind`, `next_generation`, `group_calls_enabled`.
  Split a protocol-free `calls/state.rs` from the engine side.
- `video_rate.rs:159`, `:169` use `voip::VideoFecConfig`, but rate control
  is client side (ADR-010): give it its own configuration value.
- `model.rs:1247-1250` take the group name and description limits from
  wacore: copy the numbers, with an engine test that they match.
- `privacy.rs:12` (`from_wire` conversions): `cfg(engine)`.
- `proxy.rs:12-13`, `:439-443` and `transport.rs` implement the protocol's
  transport; the updater also uses the proxy setting, so split the
  setting from the connector.
- `backend.rs:26` and `:1976` (`mod worker`, `Backend::spawn`):
  `cfg(local)`; the remote link replaces what is behind `Backend` (ADR-002).
- `app.rs:2314-2322` (`archive_key_identity`, `forget_archive_key`):
  `cfg(local)`.
- `archive*` has no protocol dependency, so the replica can reuse it.

## Not determined

- macOS and Windows builds (target dependency lists edited, not compiled).
- Tests, binaries and clippy under `server`.
- Whether `sonora`, `rtrb` and `openh264`'s encoder are needed on the
  server once phase 6 decides the media channel (spike 0.5).
- Runtime behaviour of the headless worker (nothing was run).
