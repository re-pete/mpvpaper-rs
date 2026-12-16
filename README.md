# mpvpaper-rs

[![CI](https://github.com/re-pete/mpvpaper-rs/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/re-pete/mpvpaper-rs/actions/workflows/ci.yml)

Rust rewrite of [mpvpaper](https://github.com/GhostNaN/mpvpaper) — a video and image wallpaper player for Wayland
compositors that implement wlr-layer-shell (Sway, Hyprland, niri, KWin, etc.; not GNOME). Uses mpv for playback, EGL for rendering, and
`zwlr_layer_shell_v1` for the wallpaper layer surface.

See [DESIGN.md](DESIGN.md) for architecture decisions.

## Dependencies

- `libmpv` (runtime)
- `libEGL` (runtime)
- `libwayland-client` (runtime)
- Rust toolchain (build)

## Build

```bash
cargo build --release
```

The binary lands at `target/release/mpvpaper-rs`.

## Usage

```
mpvpaper-rs [OPTIONS] <OUTPUT> <MEDIA>
```

**Arguments:**

| Argument | Description |
|----------|-------------|
| `<OUTPUT>` | Wayland output name (`DP-2`, `HDMI-A-1`, `ALL`) |
| `<MEDIA>` | Video, image, or URL (omit when using `--playlist`) |

**Options:**

| Flag | Description |
|------|-------------|
| `--playlist <FILE>` | Play an mpv playlist file instead of `<MEDIA>` |
| `-o, --mpv-options <OPTS>` | Options forwarded to mpv, space-separated (`-o "loop no-audio"`). Quote values with spaces shell-style: `-o 'title="my wallpaper"'`. Repeatable |
| `-l, --layer <LAYER>` | Shell layer: `background` (default), `bottom`, `top`, `overlay` |
| `-d, --show-outputs` | List available outputs and exit |
| `-v, --verbose` | Print selected output name on startup |
| `-h, --help` | Show help |

## Runtime control

The process auto-pauses when every output it's rendering to is covered by a fullscreen
window (detected via `zwlr_foreign_toplevel_manager_v1`; compositors that don't implement
that protocol, e.g. KWin, simply never trigger it). It also responds to signals:

| Signal | Effect |
|--------|--------|
| `SIGUSR1` | Toggle manual pause/resume |
| `SIGUSR2` | Toggle fullscreen occlusion detection on/off |
| `SIGTERM` / `SIGINT` | Stop and exit |

It exits on its own when playback finishes (e.g. a video without `-o loop`) or when mpv
quits; the exit status is non-zero if the media failed to play.
Images stay up indefinitely (`image-display-duration=inf`); for a playlist of images
that advances, pass e.g. `-o image-display-duration=300`.

```bash
kill -USR1 $(pgrep -f "mpvpaper-rs DP-2")   # pause/resume
kill -USR2 $(pgrep -f "mpvpaper-rs DP-2")   # toggle occlusion detection
```

## Examples

```bash
# Play on a specific output
mpvpaper-rs DP-2 /path/to/video.mp4

# Mirror on all outputs
mpvpaper-rs ALL /path/to/video.mp4

# Loop with no audio
mpvpaper-rs -o "loop no-audio" DP-2 /path/to/video.mp4

# IPC socket for external control (e.g. toggle pause)
mpvpaper-rs -o "input-ipc-server=/tmp/mpv-socket" DP-1 /path/to/video.mp4
echo 'cycle pause' | socat - /tmp/mpv-socket

# List available outputs
mpvpaper-rs -d

# Multiple independent monitors — launch two instances
mpvpaper-rs DP-1 video1.mp4 &
mpvpaper-rs HDMI-A-1 video2.mp4 &
```
