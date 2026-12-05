<div align="center">

# Extraspace

**Turn an Android tablet into a real second monitor for GNOME — over USB, with touch.**

[![CI](https://github.com/Tymonoman/extraspace/actions/workflows/ci.yml/badge.svg)](https://github.com/Tymonoman/extraspace/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](https://www.rust-lang.org)
[![GNOME](https://img.shields.io/badge/GNOME-46%2B-4A86CF.svg)](https://www.gnome.org)
[![Wayland](https://img.shields.io/badge/Wayland-native-green.svg)](https://wayland.freedesktop.org)

**English** | [简体中文](README.zh.md)

![Extraspace running on an Android tablet](assets/demo.gif)

<sub>Recorded on the tablet itself. That is a GNOME monitor, not a screenshot —
running over a USB cable, at ~1 ms round trip.</sub>

</div>

---

Extraspace makes your Android tablet appear in **Settings → Displays** as a genuine
monitor. Not a screen-share window, not a VNC session — a real output you can drag
windows onto, arrange, and give its own workspaces. Touch the tablet and it drives
the cursor there.

It also sends the tablet's camera back the other way, exposing it to Linux as an
ordinary webcam that Firefox, Zoom, OBS and Cheese pick up automatically.

Everything runs over the **USB cable** by default — no network, no cloud, no
account — with an optional **LAN TCP fallback** (experimental) when you want to
unplug.

```
┌──────────────────────────┐    USB (default)    ┌────────────────────────┐
│  GNOME / Wayland         │   or LAN TCP (opt)  │  Android tablet        │
│                          │◄───────────────────►│                        │
│  ┌────────┐  ┌────────┐  │                     │   ┌────────────────┐   │
│  │  DP-3  │  │ HDMI-1 │  │                     │   │   Meta-0       │   │
│  └────────┘  └────────┘  │                     │   │  "Virtual      │   │
│  ┌────────────────────┐  │                     │   │   remote       │   │
│  │      Meta-0        │──┼────── video ────────┼──►│   monitor"     │   │
│  │  (the tablet)      │◄─┼────── touch ────────┼───│                │   │
│  └────────────────────┘  │◄───── power ───────►│   └────────────────┘   │
│  /dev/video10 ◄──────────┼─────── cam ─────────┼───  camera             │
└──────────────────────────┘                     └────────────────────────┘
```

## Why this exists

Most "tablet as second screen" tools on Linux mirror an existing display, or need
X11, or route video over Wi-Fi with the latency that implies. On GNOME Wayland
specifically, creating a *new* output has historically meant DisplayLink drivers
or the EVDI kernel module.

It turns out mutter can already do it. `org.gnome.Mutter.ScreenCast` has a
`RecordVirtual` method that creates a monitor with no backing hardware, and
`org.gnome.Mutter.RemoteDesktop` can inject touch events whose coordinates are
*relative to that stream* — so input lands on the right monitor with no geometry
maths at all. Extraspace is a well-behaved GNOME app wrapped around those two APIs.

## Status

Everything below has been run end to end on real hardware — GNOME Shell 50.3
driving a Telekom T Tablet (Wingtech, Android 15) over USB.

| Piece | State |
|---|---|
| Virtual monitor creation, teardown | **Working** — native 1:1 panel resolution alongside physical outputs |
| Monitor layout persistence | **Working** — remembers edge placement, offset, rotation and scale |
| Capture → H.264 encode | **Working** — VA-API GPU (`vah264enc` / `vah264lpenc`), `x264enc`, or `openh264enc` |
| USB transport, handshake, APK auto-push | **Working** |
| LAN TCP fallback & UDP auto-discovery | **Experimental** — opt-in fallback when USB is unplugged |
| Tablet-side decode and display | **Working** — zero-reorder `MediaCodec` + SPS VUI rewrite + RFI recovery |
| Touch → cursor on the virtual monitor | **Working** — multi-touch coordinates map exactly (toggleable) |
| Adaptive bitrate control | **Working** — queue 0, RTT ~1 ms, rolling intra refresh |
| Camera → `/dev/video10` | **Working** — 1920×1080 in any V4L2 app (VA-API or software decode) |
| Power & lock sync | **Working** — pauses capture and sleeps/wakes tablet on host lock/suspend |
| System tray & background mode | **Working** — `StatusNotifierItem` tray + `--tray` startup |
| Multi-language UI (i18n) | **Working** — English, 简体中文, 繁體中文, 日本語 (live switching) |
| Keyboard, stylus, audio | Not started — see [Roadmap](#roadmap) |

Measured on that setup: first frame **47 ms** after start, round trip **~1 ms**
over USB, decoder input queue steady at **0**.

This is a v0.1 that has been made to work on real hardware and is actively gaining
polish. Reports from other hardware are the most useful thing you can send.

### Verifying it without a tablet

Everything above the tablet's decoder can be exercised on one machine, which is
also how you develop this if you do not have an Android device to hand.

**The whole host pipeline, against a simulated tablet:**

```console
$ cargo run -p xs-core --example fake_tablet
simulated tablet listening on 27183/27184/27185/27186
  [tablet] sent Hello (2000x1200)
  [host] Creating the display…
  [host] streaming 2000x1200 via VA-API H.264 (hardware)
  adapting bitrate new_kbps=7393
  adapting bitrate new_kbps=8393

--- simulated tablet results ---
  first video frame   152 ms after start
  video frames        57
  keyframes           3
  pings answered      20
  touch events sent   21

  PASS
```

That covers session orchestration, the handshake, virtual monitor creation,
capture, encoding, framing over real sockets, touch injection into the
compositor, and the adaptive controller probing upward on healthy samples. It
does not cover MediaCodec or anything USB-specific.

**Just the capture half, writing a file you can inspect:**

```console
$ cargo run -p xs-video --example capture_test
```

It writes `/tmp/extraspace-capture.h264` — `ffprobe` confirms 2000×1200 H.264,
and `ffmpeg -i … -f null -` decodes every frame without error.

If you try it and something breaks, an issue with `RUST_LOG=debug` output is very
welcome.

## Requirements

- **GNOME 46 or newer on Wayland.** This is not portable to other compositors:
  it depends on mutter-specific D-Bus APIs that KDE, Sway and friends do not have.
  GNOME 50+ additionally pins the virtual monitor mode directly over D-Bus
  (GNOME 46–49 pins it via PipeWire caps negotiation).
- An **Android 11+** tablet (API 30, for `MediaCodec` low-latency decoding; OMX
  decoders without `KEY_LOW_LATENCY` are also supported via zero-reorder SPS VUI
  rewriting).
- A **USB cable** and USB debugging enabled on the tablet (or the same Wi-Fi / LAN
  after initial APK install if you enable experimental TCP fallback).
- Any GPU. Hardware H.264 encoding and webcam decoding via VA-API (`vah264enc`,
  `vah264lpenc`, `vah264dec` from `gst-plugin-va` on AMD and Intel) are used
  automatically when available; otherwise encoding falls back to the CPU (`x264enc`
  or `openh264enc`) and needs roughly one core.

## Getting started

Four steps, once. After that it is plug in the cable and open the app.

### 1. Turn on USB debugging, on the tablet

This is the step everyone forgets, and it is why most first runs fail.

1. **Settings → About tablet** → tap **Build number** seven times.
2. **Settings → System → Developer options** → turn on **USB debugging**.
3. Plug in the USB cable. Accept the *Allow USB debugging?* prompt,
   ticking **Always allow from this computer**.

Skip step 3 and Extraspace will tell you exactly that, by name, rather than
failing with something cryptic.

> A surprising number of USB cables are charge-only and carry no data. If your
> tablet charges but never appears, try a different cable before anything else.

### 2. Set up the computer

```bash
git clone https://github.com/Tymonoman/extraspace
cd extraspace
./scripts/setup.sh
```

This is the only step that needs `sudo`. It installs the GStreamer and GTK
packages, creates `/dev/video10` for the camera so it survives reboots, and
reports whether your tablet is visible. Run `./scripts/setup.sh --check` first if
you would rather see what it intends to do — that needs no privileges at all.

### 3. Get the companion app onto the tablet

Download `extraspace.apk` from the
[latest release](https://github.com/Tymonoman/extraspace/releases), then point
Extraspace at it once:

```bash
EXTRASPACE_APK=~/Downloads/extraspace.apk cargo run --release
```

It installs the app over USB for you — you never touch the tablet. From then on
the host checks the installed version on every connect and upgrades it silently,
so the two halves cannot drift apart, and you can drop the variable:

```bash
cargo build --release
./target/release/extraspace
```

### 4. Add it to your applications

Optional, but you probably want it:

```bash
./scripts/install.sh
```

Installs the binary, icon and desktop entry under `~/.local`, so Extraspace
appears in your app grid and runs from anywhere as `extraspace`. No root needed
— unlike `setup.sh`, this touches nothing system-wide. Undo it with
`./scripts/install.sh --uninstall`.

### 5. Use it

Open Extraspace and turn on **Extra Display**. The tablet switches to your
desktop within about a second, and a new monitor appears in
**Settings → Displays** that you can drag into position like any other.

## Usage

Extraspace splits controls across two tabs — **Display** (live stream controls and
telemetry) and **Settings** (always accessible, even before a tablet is plugged in,
or via `Ctrl+,`).

### Display tab

| Setting | What it does |
|---|---|
| **Extra Display** | Starts or stops streaming to the tablet. |
| **Mode** | *Extend* adds a new virtual monitor. *Mirror* copies an existing output. |
| **Scale** | Logical scale (`1×`, `1.25×`, `1.5×`, `1.75×`, `2×`). See below. |
| **Tablet Camera** | Feeds the tablet camera into `/dev/video10`. |
| **Statistics** | Live transport (`USB` or `TCP`), resolution, bitrate, FPS, RTT latency and active encoder. |

The camera appears as **“Extraspace Tablet Camera”** in Firefox, Zoom, OBS,
Cheese and anything else that reads a webcam. It only shows up in those lists
while Extraspace is actually running, so it does not clutter your camera picker
the rest of the time.

### Settings tab

| Setting | What it does |
|---|---|
| **Remember Virtual Monitor Position** | Saves where you placed and rotated the virtual monitor in GNOME **Settings → Displays** (relative to its neighbouring physical screen) and restores it automatically on every reconnect. |
| **Tablet Touch Input** | Toggles multi-touch forwarding from the tablet to the desktop. Turn off to use the tablet purely as a passive reference display. |
| **Tablet Auto-Sleep** | Pauses capture and puts the tablet to sleep when the computer locks or suspends, then wakes it automatically when you unlock. |
| **Enable TCP Video Transport (Experimental)** | Off by default. Keeps USB as the primary transport, learns the tablet's LAN IP over USB or UDP auto-discovery (with an optional manual IP override), and automatically falls back to LAN TCP (`27183–27186`) when USB is unplugged. |
| **Language** | Instant UI & tray language switching without restarting: *Follow System*, *English*, *简体中文*, *繁體中文*, *日本語* (matching translations are included in the Android app). |
| **Stay in System Tray** | Keeps streaming in the background when closing the window if a `StatusNotifierWatcher` tray host is present. Left-click the tray icon to show/hide the window; middle-click (or use the tray menu) to connect/disconnect. Pass `--tray` (or `--minimized`) to start hidden in the tray at login. |

### About scale

By default (`1×`), Extraspace creates the virtual monitor at the exact pixel
resolution reported by your tablet's panel. If text feels too small on a compact
high-DPI screen, choosing a higher scale (`1.25×`, `1.5×`, `1.75×`, `2×`) creates
a smaller virtual monitor and lets the tablet upscale it:

| Scale | Monitor created (on 2000×1200) | Result |
|---|---|---|
| **1×** (default) | 2000 × 1200 | Native 1:1 panel resolution, pin-sharp |
| 1.25× | 1600 × 960 | Slightly larger UI, crisp |
| 1.5× | 1332 × 800 | Larger UI, slightly softer |
| 1.75× | 1142 × 686 | Large UI |
| 2× | 1000 × 600 | Large text, noticeably soft |

Higher scale also costs less bandwidth, because there are fewer pixels to encode.

## How it works

The interesting part is the sequence, which is not obvious from mutter's interface
XML and took some experimentation to get right:

1. `RemoteDesktop.CreateSession()` → read its `SessionId`.
2. `ScreenCast.CreateSession({"remote-desktop-session-id": id})`. **Linking the two
   sessions is what makes injected input land on the virtual monitor.**
3. `ScreenCast.Session.RecordVirtual({ modes, is-platform, cursor-mode })`.
   - `is-platform: true` makes it a real monitor rather than a shared surface.
   - `modes` pins it to an exact resolution so PipeWire cannot renegotiate it.
4. Subscribe to `PipeWireStreamAdded` **before** starting, or the signal is missed.
5. `RemoteDesktop.Session.Start()` — *not* `ScreenCast.Session.Start()`, which
   mutter rejects for a linked session with *"Must be started from remote desktop
   session"*. Teardown is symmetric.

From there it runs a zero-reorder GStreamer pipeline — GPU-accelerated via VA-API
when available:

```
pipewiresrc → videorate → vapostproc (VAMemory NV12) → vah264enc → h264parse → appsink → USB / TCP
```

or on the CPU when VA-API is absent:

```
pipewiresrc → videorate → videoconvert → videoscale → x264enc / openh264enc → h264parse → appsink → USB / TCP
```

Keyframes have their H.264 SPS VUI rewritten in flight (`max_num_reorder_frames = 0`,
`max_dec_frame_buffering = 1`) so Android's `MediaCodec` outputs decoded frames
immediately without reorder buffering — even on OMX decoders that lack
`KEY_LOW_LATENCY`. Rolling intra refresh and client-side **Reference Frame
Invalidation (RFI)** recover from dropped or overwritten frames within a single
round trip instead of relying on frequent full-screen IDR spikes.

Four separate sockets (`control`, `video`, `camera`, `power`) keep bulk video from
head-of-line blocking multi-touch events (`NotifyTouchDown/Motion/Up`) or lock/sleep
coordination (`systemd-logind` + `org.gnome.ScreenSaver`). Because mutter assigns a
fresh serial to every `RecordVirtual` monitor, Extraspace also watches
`org.gnome.Mutter.DisplayConfig` and re-applies your saved edge attachment and
rotation automatically whenever the virtual monitor comes back.

### Notes from building it

Things that cost time, recorded so they cost you less:

- **`vulkanh264enc` silently ignores its bitrate setting.** It advertises CBR and
  accepts the property, but produces byte-identical output at 5, 15 and 40 Mbit/s.
  Unusable for adaptive streaming. Extraspace does not offer it, preferring
  `gst-plugin-va` (`vah264enc` / `vah264lpenc`) where CBR/VBR is actually honoured.
- **Fedora strips NVENC out of GStreamer's `nvcodec` plugin.** Only the CUDA
  utility elements register; `nvh264enc` does not exist, and `plugins-freeworld`
  does not add it. `x264enc` at `veryfast` manages ~168 fps at 2000×1200 on a
  mid-range CPU, which is 2.8× more than needed, so this matters less than it sounds.
- **`vah264enc`, `vah264lpenc` and `x264enc` take kbit/s, while `openh264enc` takes bit/s.**
  A 1000× error waiting to happen; the conversion lives in exactly one function.
- **USB 2.0 is not the bottleneck.** Raw 2000×1200@60 would need ~550 MB/s, far
  beyond the ~30 MB/s a High Speed link gives you. Encoded H.264 at 15 Mbit/s is
  under 2 MB/s — roughly 15× headroom.
- **`adb forward` accepts connections to nothing.** adb accepts the *local* TCP
  connection whether or not anything is listening on the device, then closes it
  once the remote open fails. So `connect()` succeeds on the first attempt even
  when the companion app has not started, and the failure appears milliseconds
  later as an unexplained EOF mid-handshake. Retrying on connection-refused never
  helps, because connection-refused never happens. The only reliable readiness
  signal is bytes.
- **Half-closing one direction kills the whole channel.** Tokio's
  `OwnedWriteHalf` calls `shutdown(Write)` when dropped, and adb's forwarder tears
  down the entire unix socket to the device when either direction closes. Splitting
  a read-only stream and dropping the unused write half is therefore fatal — the
  peer's next write gets EPIPE. Streams used one way are not split at all here.
- **Draining MediaCodec only when input arrives loses the last frame.** Because
  mutter sends only on damage, an idle desktop delivers nothing for seconds at a
  time; if output is drained inside the input path, the final frame stays decoded
  but unrendered until something else changes. A dedicated drain thread fixed both
  that and the queue-depth telemetry, which had been reporting a stuck 6–8 and
  driving the bitrate to the floor for entire sessions.
- **"60 fps" is a ceiling, not a rate.** Mutter only emits a frame when something
  on the monitor actually changes, so a still desktop measures around **11 fps**
  and well under 1 Mbit/s. That is exactly what you want — an idle screen should
  be nearly free — but it quietly breaks anything that reasons in frame counts.
  Encoders express their GOP in frames, so a tablet that attaches to an idle desktop
  could otherwise wait many seconds for the next periodic keyframe. Extraspace
  forces an IDR immediately on attach and whenever the tablet sends an RFI request,
  keeping steady-state streaming free of periodic keyframe spikes.

## Troubleshooting

**"No tablet found"** — check `adb devices`. If it is empty, the cable may be
charge-only; many are. If it says `unauthorized`, accept the prompt on the tablet.
If you enabled experimental TCP fallback, keep Extraspace open on the tablet on
the same Wi-Fi (or enter the IP shown on the tablet's waiting screen in **Settings**).

**"Something went wrong: no usable H.264 encoder"** — run
`./scripts/setup.sh`, or install `gstreamer1-plugins-bad-free` (`vah264enc`),
`gstreamer1-plugins-ugly` (`x264enc`), or `gstreamer1-plugin-openh264`.

**The virtual camera does not appear** — run `./scripts/setup.sh` to create
`/dev/video10`. Note that `exclusive_caps=1` deliberately hides it from
applications while nothing is feeding it, so it only shows up once streaming starts.

**The tablet shows a black screen** — check `adb logcat -s extraspace`. A protocol
mismatch is reported explicitly on both sides.

## Roadmap

- [x] VA-API GPU encoding (`vah264enc` / `vah264lpenc`) and webcam decoding (`vah264dec`)
- [x] Virtual monitor layout & rotation persistence across reconnects
- [x] Bidirectional host/tablet lock & suspend power sync
- [x] System tray background mode & multi-language UI (EN / 简体中文 / 繁體中文 / 日本語)
- [x] Experimental Wi-Fi / LAN TCP fallback with UDP auto-discovery
- [ ] Keyboard passthrough (`NotifyKeyboardKeycode` — the plumbing is already there)
- [ ] Stylus with pressure, for tablets with an active pen
- [ ] Audio to the tablet speakers
- [ ] Tablet microphone as a PipeWire source
- [ ] Camera controls: tap-to-focus, torch, zoom
- [ ] Follow tablet rotation live

## Development

```bash
cargo test                                          # unit tests, no hardware needed
cargo run -p xs-mutter --example virtual_monitor    # create a monitor for 5 seconds
RUST_LOG=debug cargo run                            # verbose
cd android && ./gradlew assembleRelease             # build the companion app
```

| Crate | Responsibility |
|---|---|
| `xs-proto` | Wire protocol (`control`, `video`, `camera`, `power`), shared with the Kotlin side |
| `xs-mutter` | Virtual monitor, `DisplayConfig` layout persistence, and input injection over D-Bus |
| `xs-video` | PipeWire capture → VA-API / software H.264 with zero-reorder SPS VUI rewrite |
| `xs-transport` | USB (`adb`) & experimental LAN TCP transport, UDP discovery, framed sockets |
| `xs-camera` | H.264 → `/dev/video10` (VA-API or software decode) |
| `xs-core` | Session orchestration, adaptive bitrate, RFI recovery, power/lock sync |
| `xs-ui` | GTK4 / libadwaita front end, `StatusNotifierItem` system tray, live i18n |

`xs-mutter` is the only crate that touches mutter's private D-Bus APIs, so if a
future GNOME release changes them, the damage is contained to one crate.

## Contributing

Issues and pull requests welcome. The most useful thing right now is testing on
other tablets and other GNOME versions — please include your GNOME version,
distribution, and tablet model.

## License

[GPL-3.0-or-later](LICENSE).

Note that the primary software encoder, x264, is itself GPL-licensed, so a
distributed binary would carry GPL obligations regardless. Licensing the project
this way keeps the situation unambiguous.
