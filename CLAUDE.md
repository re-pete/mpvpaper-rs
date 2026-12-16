# mpvpaper-rs — Developer Notes

Single-binary Rust rewrite of mpvpaper (video and image wallpaper player). Everything lives in `src/main.rs`.
See `DESIGN.md` for the full architecture rationale.

## Key crate facts (verified against source)

- **`libmpv2 7` + `render` feature**: `Mpv::with_initializer(|init| ...)` for setup;
  `mpv.create_render_context(vec![...])` for the GL render context.
  `load_config` is on `MpvInitializer` (inside the closure), NOT on `Mpv`.

- **`&'static Mpv` pattern**: `RenderContext<'a>` borrows `&'a Mpv`. To store both in
  `AppState`, use `Box::leak(Box::new(mpv))` → `&'static Mpv` →
  `RenderContext<'static>`. This is intentional; do not try to add a lifetime to AppState.

- **`khronos-egl 6` with `static` feature**: exposes `pub static API: Instance<Static>`.
  `egl::Surface`, `egl::Display`, `egl::Context`, `egl::Config` are all `Copy`.
  `API.make_current(...)` and `API.swap_buffers(...)` are NOT unsafe.
  `API.create_window_surface(...)` IS unsafe (takes a raw pointer).

- **`wayland-client 0.31` with `system` feature**: required for `ObjectId::as_ptr()` to
  obtain the raw `*mut wl_proxy` needed for the EGL display pointer.
  Import `wayland_client::Proxy` to call `.id()` on `WlSurface` / `WlDisplay`.

- **`wayland-egl 0.32`**: `WlEglSurface::new(surface.id(), w, h)` takes `ObjectId`.
  `.ptr() -> *const c_void` for passing to EGL.

- **`smithay-client-toolkit 0.21`**: the per-protocol `delegate_compositor!`/`delegate_output!`/
  `delegate_layer!` macros are gone. One `delegate_dispatch2!(AppState)` adds a blanket
  `Dispatch<I, U>` that forwards to `U: Dispatch2<I, AppState>`, i.e. dispatch is keyed on
  each proxy's *user-data type*. `delegate_registry!` still exists separately.
  Frame callbacks take `FrameCallbackData(surface)` as user data:
  `wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()))`.
  `LayerSurface: PartialEq` (safe to compare with `==`).
  `WaylandSurface` trait must be in scope for `.wl_surface()`.

- **`Mpv::set_wakeup_callback` takes `&mut self`**: set it before the `Box::leak`. It only
  signals "events queued"; drain them with `mpv.wait_event(0.0)` until `None`.
  `wait_event` returns a failed file's `END_FILE` as `Some(Err(..))`, not `Ok(EndFile)`.

- **Fractional scaling uses `wayland-protocols` directly** (`staging` feature for
  `wp::fractional_scale`, `wp::viewporter`); sctk 0.21 wraps neither. In fractional mode
  `buffer_scale` must stay 1: a `buffer_scale` that doesn't divide the buffer size is a
  protocol error. Interfaces with no events (`WpViewporter`, `WpViewport`, the manager) use
  the `NoEvents` user-data type. niri sends `preferred_scale` *before* the first configure.

- **calloop `PingSource`**: `type Ret = ()` — the `insert_source` callback returns `()`
  not `Result<PostAction, _>`.

- **Occlusion detection uses `wayland-protocols-wlr` directly, not sctk**: `smithay-client-toolkit
  0.21` still only wraps `ext_foreign_toplevel_list_v1` (title/app_id/identifier — no state, no
  output association). Fullscreen state and per-output visibility require the older/richer
  `zwlr_foreign_toplevel_manager_v1`, which sctk doesn't wrap. Bound and handled by hand in
  `main.rs` via `Dispatch2` on local user-data types (`ToplevelManagerData`,
  `ToplevelHandleData`), so it goes through the same `delegate_dispatch2!` path as sctk's
  types. Don't add plain `Dispatch<_, ()> for AppState` impls: they currently coexist with the
  blanket impl only because nothing implements `Dispatch2` for `()`. The manager's
  `event_created_child` override hands new handles their user data for the `toplevel` event
  (`EVT_TOPLEVEL_OPCODE`, the only new_id-producing event on that interface).
  Not all compositors implement it — KWin doesn't (`globals.bind(...).ok()` degrades to `None`
  and occlusion detection just never fires; verified live against a KWin session).

## Render flow

1. `configure` (first time) → create `WlEglSurface` + `egl::Surface` → `render_output()`
2. `render_output()` → `make_current` → `rc.render()` → `wl_surface.frame(qh, ...)` →
   `swap_buffers` → set `frame_pending = true`
3. mpv update → `PingSender::ping()` → calloop fires → `rc.update()` → `render_output()`
   (or set `redraw_needed = true` if `frame_pending`)
4. Compositor frame callback → `CompositorHandler::frame` → if `redraw_needed` → `render_output()`

## Display pointer

```rust
let display_ptr = conn.display().id().as_ptr() as *mut c_void;
// Used for both EGL init and RenderParam::WaylandDisplay
```

## EGL proc address for mpv

```rust
fn egl_get_proc_address(_: &(), name: &str) -> *mut c_void {
    egl::API.get_proc_address(name)
        .map(|f| f as *mut c_void)
        .unwrap_or(std::ptr::null_mut())
}
```

A plain `as` cast from the function pointer works; no `transmute` needed.

## Runtime control (signals)

- `SIGUSR1` — toggle manual pause/resume
- `SIGUSR2` — toggle fullscreen occlusion detection
- `SIGTERM` / `SIGINT` — stop and exit

Both toggles funnel through `AppState::update_pause_state()`, which ORs the manual
override with occlusion state so they can't fight each other. Occlusion only pauses
playback when *every* tracked output is covered — relevant for `ALL` mode, where one
mpv instance mirrors across multiple outputs and one covered monitor shouldn't stop
the others.

## MVP scope (not yet implemented)

- `--slideshow`
- `--fork` (daemonise)
