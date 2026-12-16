# mpvpaper-rs Design

Rust rewrite of [mpvpaper](https://github.com/GhostNaN/mpvpaper), a Wayland video and image wallpaper player.

## Motivation

The C version has unsynchronised shared state across pthreads (`is_paused`, `frame_ready`,
`stop_render_loop` are plain ints accessed from multiple threads without atomics), which
causes race conditions. Several GitHub issues report memory leaks. Rust's type system prevents
these classes of bugs.

## Architecture

**One process per monitor** — same as the C version. Launch multiple instances to play different
media on different outputs. A single instance still accepts `ALL` to mirror across every output.

### Stack

| Concern | Crate |
|---------|-------|
| Wayland client | `wayland-client 0.31` (with `system` feature for C libwayland backend) |
| Layer shell | `smithay-client-toolkit 0.21` (`LayerShell`, `LayerShellHandler`; `delegate_dispatch2!`) |
| Event loop | `calloop 0.14` + `calloop-wayland-source 0.4` |
| EGL window | `wayland-egl 0.32` |
| EGL context | `khronos-egl 6` (with `static` feature → `egl::API` global, `Surface: Copy`) |
| mpv render | `libmpv2 7` (with `render` feature) |
| CLI | `clap 4` |

### Key design decisions

**`Box::leak` for `&'static Mpv`**
`RenderContext<'a>` borrows `&'a Mpv` and can't be stored alongside its owner in the same
struct. Leaking the `Mpv` allocation gives a `&'static Mpv`, so `RenderContext<'static>`
can live in `AppState`. Acceptable for a long-running wallpaper process.

**calloop ping instead of eventfd**
mpv's wakeup callback uses `calloop::ping::make_ping()` rather than raw `libc::eventfd`.
The `PingSender` is `Send + Clone` and integrates cleanly into the calloop event loop.

**Frame-paced rendering**
After each `swap_buffers`, a `wl_surface.frame()` callback is registered. The next render
only happens when the compositor signals readiness (via `CompositorHandler::frame`), or
when mpv signals a new frame via the ping source. This avoids busy-looping and respects
compositor vsync.

**EGL `Surface: Copy`**
`khronos_egl::Surface` is `Copy`, so it can be extracted from `self` before a mutable
borrow, sidestepping borrow-checker conflicts in `render_output`.

**Fractional scaling via `wp_fractional_scale_v1` + `wp_viewporter`**
On a 1.25x or 1.5x output the integer `wl_surface` scale is 2, so drawing at it means
rendering up to ~2.6x the pixels the panel has and letting the compositor downscale.
When the compositor offers both protocols (sctk wraps neither; bound by hand via
`Dispatch2`), each surface gets a viewport and a fractional-scale object: the buffer is
drawn at `buffer_size(logical, scale_120)` (rounded half away from zero, per the
protocol), `buffer_scale` stays 1, and the viewport destination is the logical size.
Otherwise the old integer path is used (`set_buffer_scale(n)`, buffer = logical × n), and
the integer `scale_factor_changed` callback is ignored whenever fractional is active.
`preferred_scale` can arrive before the first configure; size-dependent work waits for
it (a 0x0 viewport destination is a protocol error).

**Fullscreen occlusion via `zwlr_foreign_toplevel_manager_v1`**
sctk only wraps the newer `ext_foreign_toplevel_list_v1` (no state, no per-output
visibility), so the wlr protocol is bound and dispatched by hand from
`wayland-protocols-wlr`. Each toplevel reports its fullscreen state and which outputs
it's visible on; an output is treated as occluded if any fullscreen toplevel is on it.
This is a coarse proxy, not true pixel occlusion — Wayland exposes no window stacking,
geometry, or transparency to clients, so a transparent fullscreen window still counts
as occluding. Some compositors (KWin) don't implement this protocol at all; the bind
fails gracefully and occlusion detection simply never fires.

## Data model

```
AppState
├── registry_state:    RegistryState      (sctk global registry)
├── output_state:       OutputState        (tracks wl_output globals)
├── compositor:         CompositorState    (wl_compositor)
├── layer_shell:        LayerShell         (zwlr_layer_shell_v1)
├── fractional_scaling: Option<FractionalScaling>  (viewporter + fractional-scale manager;
│                                                   None → integer buffer scale fallback)
├── toplevel_manager:    Option<ZwlrForeignToplevelManagerV1>  (None if unsupported)
├── outputs:            Vec<Output>        (one per matched monitor)
├── toplevels:           HashMap<ObjectId, ToplevelState>      (handle + fullscreen + outputs)
├── occlusion_enabled:  bool               (toggled by SIGUSR2)
├── user_paused:        bool               (toggled by SIGUSR1)
├── applied_pause:      Option<bool>       (last value sent to mpv; skip no-op updates)
├── egl:                EglState           (display, context, config — all Copy)
├── mpv:                &'static Mpv       (kept alive; render_ctx borrows it)
├── render_ctx:          Option<RenderContext<'static>>
├── loop_signal:        LoopSignal         (every exit path stops the loop through this)
├── playback_started:   bool               (idle before the first StartFile isn't "done")
└── playback_failed:    bool               (non-zero exit status)

Output
├── wl_output:      WlOutput
├── layer:          LayerSurface       (zwlr_layer_surface_v1)
├── egl_window:     Option<WlEglSurface>
├── egl_surface:    Option<egl::Surface>
├── size:           (u32, u32)         (logical pixels, from configure)
├── scale_120:      u32                (scale in 120ths: 120 = 1x, 150 = 1.25x)
├── viewport:       Option<WpViewport> (fractional mode: maps the buffer onto `size`)
├── fractional_scale: Option<WpFractionalScaleV1>  (sends preferred_scale)
├── frame_pending:  bool               (waiting for compositor frame callback)
└── redraw_needed:  bool               (mpv produced a frame while we were waiting)

ToplevelState
├── handle:     ZwlrForeignToplevelHandleV1  (destroyed if the manager finishes)
├── fullscreen: bool
└── outputs:    HashSet<ObjectId>      (wl_output ids this toplevel is visible on)
```

## Event flow

```
Wayland compositor
  └─ configure (size)   →  create EGL window+surface, first render
  └─ frame callback     →  CompositorHandler::frame → render if redraw_needed

mpv thread
  └─ render update cb   →  PingSender::ping()          (new frame to draw)
  └─ wakeup callback    →  second PingSender::ping()   (core events queued)

calloop event loop
  └─ PingSource fires   →  render_ctx.update(), then render all outputs
                           (or set redraw_needed if frame_pending)
  └─ mpv event ping     →  drain mpv.wait_event(0.0); stop the loop on Shutdown, or
                           when idle-active turns true after a StartFile (playback over)
  └─ Signals fires      →  SIGTERM/SIGINT stop the loop; SIGUSR1/SIGUSR2 flip
                           user_paused / occlusion_enabled → update_pause_state()

Shutdown: everything that ends the process goes through LoopSignal::stop(). After
the loop returns, main() drops the render context (EGL context still current), then
the outputs (Output::drop destroys each EGL surface), and exits non-zero if a file
failed to play.

zwlr_foreign_toplevel_manager_v1
  └─ toplevel state/output_enter/output_leave
                        →  update toplevels map only
  └─ manager finished   →  drop the manager, destroy every handle, clear the map,
                           update_pause_state() (detection is off from then on)
  └─ toplevel done/closed
                        →  update_pause_state() (pauses mpv only when every tracked
                           output is occluded; calls mpv only when the value flips)
```

## MVP scope

Included:
- Play a video, image, or URL on a named output or `ALL`
- `-o "mpv options"` forwarding via a private temp config file (shell-style quoting, repeatable)
- `-l layer` (background / bottom / top / overlay)
- `-v` verbose
- `-d` list available outputs
- Per-output fullscreen occlusion auto-pause
- `SIGUSR1`/`SIGUSR2`/`SIGTERM`/`SIGINT` runtime control (see README)

Excluded (possible future work):
- `--slideshow`
- `--fork`

## Building

```bash
cargo build --release
./target/release/mpvpaper-rs --help
./target/release/mpvpaper-rs -d                       # list outputs
./target/release/mpvpaper-rs DP-2 video.mp4
./target/release/mpvpaper-rs -o "loop" ALL video.mp4
```
