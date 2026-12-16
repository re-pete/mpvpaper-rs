use std::collections::{HashMap, HashSet};
use std::ffi::c_void;

use anyhow::Context;

use calloop::LoopSignal;
use calloop::signals::{Signal, Signals};
use calloop_wayland_source::WaylandSource;
use clap::Parser;
use khronos_egl as egl;
use libmpv2::{
    Format, Mpv,
    events::{Event, PropertyData},
    render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputInfo, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
};
use std::sync::Arc;
use wayland_client::{
    Connection, Proxy, QueueHandle,
    backend::{ObjectData, ObjectId},
    globals::registry_queue_init,
    protocol::{wl_output, wl_surface},
};
use wayland_egl::WlEglSurface;
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{
        wp_viewport::{self, WpViewport},
        wp_viewporter::{self, WpViewporter},
    },
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(name = "mpvpaper-rs", about = "Video/image wallpaper using mpv on Wayland")]
struct Args {
    /// Output name to use (e.g. DP-1, HDMI-A-1, ALL)
    #[arg(required_unless_present = "show_outputs")]
    output: Option<String>,

    /// Video, image, or URL to display (omit when using --playlist or --show-outputs)
    #[arg(required_unless_present_any = ["playlist", "show_outputs"])]
    video: Option<String>,

    /// Play an mpv playlist file instead of a single video
    #[arg(long, value_name = "FILE", conflicts_with = "video")]
    playlist: Option<String>,

    /// Forward options to mpv: -o "loop no-audio". Shell-style quoting keeps
    /// spaces in a value (-o 'title="my wallpaper"'); may be repeated
    #[arg(short = 'o', long, value_name = "OPTS", allow_hyphen_values = true)]
    mpv_options: Vec<String>,

    /// Shell layer to draw on
    #[arg(short = 'l', long, value_enum, ignore_case = true, default_value_t = LayerArg::Background)]
    layer: LayerArg,

    /// List available outputs and exit
    #[arg(short = 'd', long)]
    show_outputs: bool,

    /// Enable verbose output
    #[arg(short = 'v', long)]
    verbose: bool,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum LayerArg {
    Background,
    Bottom,
    Top,
    Overlay,
}

impl From<LayerArg> for Layer {
    fn from(layer: LayerArg) -> Self {
        match layer {
            LayerArg::Background => Layer::Background,
            LayerArg::Bottom => Layer::Bottom,
            LayerArg::Top => Layer::Top,
            LayerArg::Overlay => Layer::Overlay,
        }
    }
}

// ── mpv option forwarding ─────────────────────────────────────────────────────
//
// Options go through an mpv config file rather than `set_option`: mpv's config
// parser understands everything its command line does (`no-audio`, bare flags,
// a leading `--`), while `mpv_set_option` rejects e.g. `no-audio` outright.

/// Turn the `-o` strings into mpv config-file lines.
fn mpv_config_lines(opts: &[String]) -> anyhow::Result<Vec<String>> {
    let mut lines = Vec::new();
    for opt in opts {
        let tokens = shlex::split(opt)
            .with_context(|| format!("unbalanced quotes in mpv options: {opt}"))?;
        for token in tokens {
            let token = token.strip_prefix("--").unwrap_or(&token);
            if token.contains('\n') {
                anyhow::bail!("mpv option contains a newline: {token:?}");
            }
            // `%len%value` is mpv's length-prefixed escape: the value is taken
            // verbatim, so spaces, quotes and '#' can't be misparsed.
            lines.push(match token.split_once('=') {
                Some((key, value)) => format!("{key}=%{}%{value}", value.len()),
                None => token.to_owned(),
            });
        }
    }
    Ok(lines)
}

/// Write the config lines to a fresh private file. `create_new` refuses to
/// follow an existing path (O_EXCL), so a pre-planted symlink can't redirect it.
fn write_mpv_config(lines: &[String]) -> anyhow::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("mpvpaper-rs-{}.conf", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating mpv config {}", path.display()))?;
    for line in lines {
        writeln!(file, "{line}")?;
    }
    Ok(path)
}

// ── EGL ───────────────────────────────────────────────────────────────────────

struct EglState {
    display: egl::Display,
    context: egl::Context,
    config: egl::Config,
}

fn egl_get_proc_address(_: &(), name: &str) -> *mut c_void {
    egl::API
        .get_proc_address(name)
        .map(|f| f as *mut c_void)
        .unwrap_or(std::ptr::null_mut())
}

fn init_egl(display_ptr: *mut c_void) -> anyhow::Result<EglState> {
    let egl_display = unsafe { egl::API.get_display(display_ptr) }
        .context("no EGL display for this Wayland connection")?;

    egl::API.initialize(egl_display).context("initializing EGL")?;
    egl::API.bind_api(egl::OPENGL_API).context("binding the EGL OpenGL API")?;

    let attribs = [
        egl::SURFACE_TYPE,    egl::WINDOW_BIT,
        egl::RENDERABLE_TYPE, egl::OPENGL_BIT,
        egl::RED_SIZE,   8,
        egl::GREEN_SIZE, 8,
        egl::BLUE_SIZE,  8,
        egl::ALPHA_SIZE, 8,
        egl::NONE,
    ];
    let config = egl::API
        .choose_first_config(egl_display, &attribs)
        .context("querying EGL configs")?
        .context("no EGL config with 8-bit RGBA and OpenGL support")?;

    // Try GL versions from newest to oldest
    let gl_versions = [
        (4, 6), (4, 5), (4, 4), (4, 3), (4, 2), (4, 1), (4, 0),
        (3, 3), (3, 2), (3, 1), (3, 0),
    ];
    let context = gl_versions
        .iter()
        .find_map(|&(major, minor)| {
            let ctx_attribs = [
                egl::CONTEXT_MAJOR_VERSION, major,
                egl::CONTEXT_MINOR_VERSION, minor,
                egl::NONE,
            ];
            egl::API.create_context(egl_display, config, None, &ctx_attribs).ok()
        })
        .context("could not create an OpenGL 3.0+ EGL context")?;

    // Make context current with no surface so mpv can load GL functions
    egl::API
        .make_current(egl_display, None, None, Some(context))
        .context("making the EGL context current")?;

    Ok(EglState { display: egl_display, context, config })
}

// ── Per-output state ──────────────────────────────────────────────────────────

struct Output {
    wl_output: wl_output::WlOutput,
    layer: LayerSurface,
    egl_window: Option<WlEglSurface>,
    egl_surface: Option<egl::Surface>,
    /// Logical (surface-local) size from the layer-surface configure.
    size: (u32, u32),
    /// Scale in 120ths (the wp_fractional_scale_v1 unit): 120 = 1x, 150 = 1.25x.
    /// Integer-only compositors give multiples of 120.
    scale_120: u32,
    /// Set when the compositor supports fractional scaling: the buffer is drawn
    /// at `buffer_size()` and the viewport maps it onto `size`.
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    frame_pending: bool,
    redraw_needed: bool,
    /// Kept so `Drop` can destroy `egl_surface` without access to `AppState`.
    egl_display: egl::Display,
}

impl Drop for Output {
    /// Destroy the EGL surface *before* the fields drop: `egl_window` (the
    /// native window it draws into) and `layer` (the wl_surface under that) go
    /// right after this returns, and an EGL surface must not outlive them.
    fn drop(&mut self) {
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        if let Some(fractional_scale) = self.fractional_scale.take() {
            fractional_scale.destroy();
        }
        let Some(surface) = self.egl_surface.take() else { return };
        // A surface that is still current is only marked for deletion, and
        // would keep pointing at the freed native window. Unbind it first,
        // keeping the context current surfaceless (as at startup in init_egl).
        if egl::API.get_current_surface(egl::DRAW) == Some(surface) {
            egl::API
                .make_current(self.egl_display, None, None, egl::API.get_current_context())
                .ok();
        }
        egl::API.destroy_surface(self.egl_display, surface).ok();
    }
}

impl Output {
    fn buffer_size(&self) -> (i32, i32) {
        buffer_size(self.size, self.scale_120)
    }
}

/// Buffer pixels for a logical size at a scale in 120ths, rounded halfway away
/// from zero as wp_fractional_scale_v1 specifies. Exact for integer scales.
fn buffer_size((w, h): (u32, u32), scale_120: u32) -> (i32, i32) {
    let scaled = |v: u32| ((u64::from(v) * u64::from(scale_120) + 60) / 120) as i32;
    (scaled(w), scaled(h))
}

// ── Fullscreen occlusion tracking ────────────────────────────────────────────
//
// zwlr_foreign_toplevel_manager_v1 reports every toplevel window compositor-wide,
// each carrying its own fullscreen flag and the set of outputs it's currently
// visible on. An output counts as occluded if any fullscreen toplevel is on it —
// this is a coarse proxy for "nothing is visible," not true pixel occlusion
// (Wayland exposes no window stacking/geometry/transparency to clients).

struct ToplevelState {
    /// Kept so the handle can be destroyed if the manager is finished.
    handle: ZwlrForeignToplevelHandleV1,
    fullscreen: bool,
    outputs: HashSet<ObjectId>,
}

// ── App state ─────────────────────────────────────────────────────────────────

struct AppState {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    /// None unless the compositor offers both wp_fractional_scale_manager_v1 and
    /// wp_viewporter; outputs then fall back to integer wl_surface buffer scale.
    fractional_scaling: Option<FractionalScaling>,
    /// None if the compositor lacks the protocol or has sent `finished`.
    #[allow(dead_code, reason = "held so the binding is visibly owned; events arrive via Dispatch2")]
    toplevel_manager: Option<ZwlrForeignToplevelManagerV1>,

    outputs: Vec<Output>,
    monitor: String,
    surface_layer: Layer,
    show_outputs: bool,
    verbose: bool,

    toplevels: HashMap<ObjectId, ToplevelState>,
    occlusion_enabled: bool,
    user_paused: bool,
    /// Last pause value sent to mpv (None until the first update), so mpv is
    /// only told, and the change only logged, when it actually flips.
    applied_pause: Option<bool>,

    egl: EglState,
    mpv: &'static Mpv,
    render_ctx: Option<RenderContext<'static>>,

    qh: QueueHandle<AppState>,
    /// Stops the calloop event loop; main() then tears down GL state and exits.
    loop_signal: LoopSignal,
    /// Set once mpv has started a file, so the idle state it starts in isn't
    /// mistaken for "playback finished".
    playback_started: bool,
    /// A file failed to play; makes the process exit non-zero.
    playback_failed: bool,
}

impl AppState {
    fn render_output(&mut self, qh: &QueueHandle<AppState>, idx: usize) {
        let Some(egl_surface) = self.outputs[idx].egl_surface else { return };
        let (pw, ph) = self.outputs[idx].buffer_size();
        let egl_display = self.egl.display;
        let egl_ctx = self.egl.context;

        // Clone wl_surface before the render_ctx borrow to avoid conflicts
        let wl_surface = self.outputs[idx].layer.wl_surface().clone();

        egl::API
            .make_current(egl_display, Some(egl_surface), Some(egl_surface), Some(egl_ctx))
            .expect("make_current failed");

        if let Some(rc) = &self.render_ctx {
            if rc.render::<()>(0, pw, ph, true).is_err() {
                return;
            }
        } else {
            return;
        }

        // Request frame callback so the compositor tells us when to draw next
        wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()));
        self.outputs[idx].frame_pending = true;

        egl::API.swap_buffers(egl_display, egl_surface).expect("swap_buffers failed");
        self.outputs[idx].redraw_needed = false;
    }

    /// Apply the output's current logical size and scale: resize the EGL window,
    /// point the viewport (if any) at the logical size, and redraw. Both changes
    /// are double-buffered and land together on the commit in swap_buffers.
    fn apply_output_size(&mut self, qh: &QueueHandle<AppState>, idx: usize) {
        let output = &self.outputs[idx];
        // Before the first configure there is no size yet (preferred_scale can
        // arrive first), and a 0x0 viewport destination is a protocol error. The
        // first configure picks up the stored scale when it creates everything.
        if output.egl_surface.is_none() {
            return;
        }
        let (pw, ph) = output.buffer_size();
        if let Some(egl_window) = &output.egl_window {
            egl_window.resize(pw, ph, 0, 0);
        }
        if let Some(viewport) = &output.viewport {
            let (w, h) = output.size;
            viewport.set_destination(w as i32, h as i32);
        }
        if self.outputs[idx].frame_pending {
            self.outputs[idx].redraw_needed = true;
        } else {
            self.render_output(qh, idx);
        }
    }

    /// New preferred scale (in 120ths) for the output owning `surface`.
    fn set_surface_scale(
        &mut self,
        qh: &QueueHandle<AppState>,
        surface: &wl_surface::WlSurface,
        scale_120: u32,
    ) {
        let Some(idx) = self.outputs.iter().position(|o| o.layer.wl_surface() == surface) else {
            return;
        };
        if self.outputs[idx].scale_120 == scale_120 {
            return;
        }
        self.outputs[idx].scale_120 = scale_120;
        // Without a viewport the compositor derives the surface size from the
        // buffer via buffer_scale, which must then match the integer scale.
        if self.outputs[idx].viewport.is_none() {
            surface.set_buffer_scale((scale_120 / 120) as i32);
        }
        if self.verbose {
            let scale = f64::from(scale_120) / 120.0;
            match self.outputs[idx].size {
                (0, 0) => eprintln!("[mpvpaper] scale -> {scale} (before first configure)"),
                _ => {
                    let (pw, ph) = self.outputs[idx].buffer_size();
                    eprintln!("[mpvpaper] scale -> {scale} (buffer {pw}x{ph})");
                }
            }
        }
        self.apply_output_size(qh, idx);
    }

    /// Recompute pause state from manual override + occlusion, and apply it to mpv.
    ///
    /// Occlusion only applies when *every* tracked output is covered by a fullscreen
    /// toplevel — a single mpv instance can be mirrored across multiple outputs
    /// (`ALL`), so one covered monitor shouldn't stop playback on the others.
    ///
    /// Only calls into mpv when the result differs from what was last applied, so
    /// a pause toggled by hand over mpv's IPC isn't overwritten by every unrelated
    /// window event.
    fn update_pause_state(&mut self) {
        let occluded = self.occlusion_enabled
            && !self.outputs.is_empty()
            && self.outputs.iter().all(|o| {
                let id = o.wl_output.id();
                self.toplevels.values().any(|t| t.fullscreen && t.outputs.contains(&id))
            });
        let should_pause = self.user_paused || occluded;
        if self.applied_pause == Some(should_pause) {
            return;
        }
        self.applied_pause = Some(should_pause);
        let _ = self.mpv.set_property("pause", should_pause);
        if self.verbose {
            eprintln!(
                "[mpvpaper] pause={should_pause} (manual={} occluded={occluded})",
                self.user_paused
            );
        }
    }

    fn output_info_matches(&self, info: &OutputInfo) -> bool {
        let monitor = self.monitor.as_str();
        if monitor.eq_ignore_ascii_case("all") || monitor == "*" {
            return true;
        }
        let name_match = info.name.as_deref() == Some(monitor);
        let desc_match = info.description.as_deref().is_some_and(|d| d.contains(monitor));
        name_match || desc_match
    }

    fn maybe_create_output(&mut self, qh: &QueueHandle<AppState>, output: wl_output::WlOutput) {
        if self.show_outputs {
            return;
        }
        let Some(info) = self.output_state.info(&output) else { return };
        if !self.output_info_matches(&info) {
            return;
        }

        let name = info.name.as_deref().unwrap_or("?");
        if self.verbose {
            eprintln!("[mpvpaper] Selected output: {name}");
        }

        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            self.surface_layer,
            Some("mpvpaper"),
            Some(&output),
        );
        layer.set_anchor(
            Anchor::TOP | Anchor::RIGHT | Anchor::BOTTOM | Anchor::LEFT,
        );
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);

        // With fractional scaling, the compositor sends preferred_scale for this
        // surface (possibly only after the first configure); until then, start
        // from the output's integer scale. Any buffer size is valid behind a
        // viewport, so a provisional guess is harmless.
        let (viewport, fractional_scale) = match &self.fractional_scaling {
            Some(fs) => {
                let surface = layer.wl_surface();
                let viewport = fs.viewporter.get_viewport(surface, qh, NoEvents);
                let fractional = fs.manager.get_fractional_scale(
                    surface,
                    qh,
                    FractionalScaleData { surface: surface.clone() },
                );
                (Some(viewport), Some(fractional))
            }
            None => (None, None),
        };
        layer.commit();

        self.outputs.push(Output {
            wl_output: output,
            layer,
            egl_window: None,
            egl_surface: None,
            size: (0, 0),
            scale_120: info.scale_factor.max(1) as u32 * 120,
            viewport,
            fractional_scale,
            frame_pending: false,
            redraw_needed: false,
            egl_display: self.egl.display,
        });
    }
}

// ── sctk trait impls ──────────────────────────────────────────────────────────

impl CompositorHandler for AppState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        // sctk still reports the integer scale; with fractional scaling active
        // the preferred_scale event is authoritative and this would fight it.
        let fractional = self
            .outputs
            .iter()
            .any(|o| o.layer.wl_surface() == surface && o.fractional_scale.is_some());
        if !fractional {
            self.set_surface_scale(qh, surface, new_factor.max(1) as u32 * 120);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        for i in 0..self.outputs.len() {
            if self.outputs[i].layer.wl_surface() == surface {
                self.outputs[i].frame_pending = false;
                if self.outputs[i].redraw_needed {
                    self.render_output(qh, i);
                }
                break;
            }
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for AppState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.maybe_create_output(qh, output);
        self.update_pause_state();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.outputs.retain(|o| o.wl_output != output);
        self.update_pause_state();
    }
}

impl LayerShellHandler for AppState {
    fn closed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
    ) {
        self.outputs.retain(|o| &o.layer != layer);
        if self.outputs.is_empty() {
            self.loop_signal.stop();
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(idx) = self.outputs.iter().position(|o| &o.layer == layer) else {
            return;
        };

        let w = configure.new_size.0.max(1);
        let h = configure.new_size.1.max(1);
        self.outputs[idx].size = (w, h);

        if self.outputs[idx].egl_window.is_none() {
            // First configure: create EGL window + surface
            let wl_surface = layer.wl_surface();
            let (pw, ph) = self.outputs[idx].buffer_size();

            if self.verbose {
                let scale = f64::from(self.outputs[idx].scale_120) / 120.0;
                eprintln!("[mpvpaper] configure new_size=({w},{h}) scale={scale} buffer={pw}x{ph}");
            }

            // Tell the compositor how buffer pixels map onto the logical size.
            // Without this it assumes 1:1 and clips an oversized buffer (e.g. a
            // 2x buffer on a 1.25x output shows only the top-left of the video).
            // With a viewport, buffer_scale must stay 1 (a buffer_scale that
            // doesn't divide the buffer size is a protocol error).
            match &self.outputs[idx].viewport {
                Some(viewport) => viewport.set_destination(w as i32, h as i32),
                None => wl_surface.set_buffer_scale((self.outputs[idx].scale_120 / 120) as i32),
            }

            let egl_window = WlEglSurface::new(wl_surface.id(), pw, ph)
                .expect("Failed to create WlEglSurface");

            let egl_surface = unsafe {
                egl::API
                    .create_window_surface(
                        self.egl.display,
                        self.egl.config,
                        egl_window.ptr() as egl::NativeWindowType,
                        None,
                    )
                    .expect("Failed to create EGL surface")
            };

            egl::API
                .make_current(
                    self.egl.display,
                    Some(egl_surface),
                    Some(egl_surface),
                    Some(self.egl.context),
                )
                .expect("make_current failed");
            // Disable vsync blocking — we pace via the frame callback instead
            egl::API.swap_interval(self.egl.display, 0).ok();

            self.outputs[idx].egl_window = Some(egl_window);
            self.outputs[idx].egl_surface = Some(egl_surface);

            self.render_output(qh, idx);
        } else {
            self.apply_output_size(qh, idx);
        }
    }
}

impl ProvidesRegistryState for AppState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

// sctk 0.21: one blanket `Dispatch` impl that forwards every interface to the
// `Dispatch2` impl of its user-data type (sctk's own types, and ours below).
delegate_dispatch2!(AppState);
delegate_registry!(AppState);

// ── Fractional scaling (wp_fractional_scale_v1 + wp_viewporter) ──────────────
// Not wrapped by smithay-client-toolkit; handled via Dispatch2 like the
// foreign-toplevel protocol below.

struct FractionalScaling {
    viewporter: WpViewporter,
    manager: WpFractionalScaleManagerV1,
}

/// User data for objects whose interfaces define no events.
struct NoEvents;

impl Dispatch2<WpViewporter, AppState> for NoEvents {
    fn event(&self, _: &mut AppState, _: &WpViewporter, _: wp_viewporter::Event, _: &Connection, _: &QueueHandle<AppState>) {}
}

impl Dispatch2<WpViewport, AppState> for NoEvents {
    fn event(&self, _: &mut AppState, _: &WpViewport, _: wp_viewport::Event, _: &Connection, _: &QueueHandle<AppState>) {}
}

impl Dispatch2<WpFractionalScaleManagerV1, AppState> for NoEvents {
    fn event(
        &self,
        _: &mut AppState,
        _: &WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        _: &Connection,
        _: &QueueHandle<AppState>,
    ) {
    }
}

/// User data for a surface's wp_fractional_scale_v1: which surface it's for.
struct FractionalScaleData {
    surface: wl_surface::WlSurface,
}

impl Dispatch2<WpFractionalScaleV1, AppState> for FractionalScaleData {
    fn event(
        &self,
        state: &mut AppState,
        _proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _conn: &Connection,
        qh: &QueueHandle<AppState>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.set_surface_scale(qh, &self.surface, scale.max(1));
        }
    }
}

// ── zwlr_foreign_toplevel_management (occlusion detection) ────────────────────
// Not wrapped by smithay-client-toolkit, so handled by hand against the raw
// bindings from wayland-protocols-wlr. Like sctk's own types, each proxy's
// user data implements `Dispatch2`, and `delegate_dispatch2!` routes to it.

/// User data for the manager proxy.
struct ToplevelManagerData;
/// User data for each toplevel handle the manager announces.
struct ToplevelHandleData;

impl Dispatch2<ZwlrForeignToplevelManagerV1, AppState> for ToplevelManagerData {
    fn event(
        &self,
        state: &mut AppState,
        _proxy: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _conn: &Connection,
        _qh: &QueueHandle<AppState>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                let entry = ToplevelState {
                    handle: toplevel.clone(),
                    fullscreen: false,
                    outputs: HashSet::new(),
                };
                state.toplevels.insert(toplevel.id(), entry);
            }
            // Destructor event: the compositor has withdrawn the protocol (the
            // manager object is already gone). Free the handles and forget their
            // state, so a pause caused by a fullscreen window can't outlive it.
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                if state.verbose {
                    eprintln!("[mpvpaper] compositor finished foreign-toplevel; occlusion detection off");
                }
                state.toplevel_manager = None;
                for (_, toplevel) in state.toplevels.drain() {
                    toplevel.handle.destroy();
                }
                state.update_pause_state();
            }
            _ => {}
        }
    }

    /// The `toplevel` event (opcode 0, the interface's only new_id event)
    /// creates a handle; give it its user data.
    fn event_created_child(opcode: u16, qh: &QueueHandle<AppState>) -> Arc<dyn ObjectData> {
        match opcode {
            zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => {
                qh.make_data::<ZwlrForeignToplevelHandleV1, _>(ToplevelHandleData)
            }
            _ => panic!("unexpected child-creating opcode {opcode} on zwlr_foreign_toplevel_manager_v1"),
        }
    }
}

impl Dispatch2<ZwlrForeignToplevelHandleV1, AppState> for ToplevelHandleData {
    fn event(
        &self,
        state: &mut AppState,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _conn: &Connection,
        _qh: &QueueHandle<AppState>,
    ) {
        let id = proxy.id();
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { output } => {
                if let Some(t) = state.toplevels.get_mut(&id) {
                    t.outputs.insert(output.id());
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { output } => {
                if let Some(t) = state.toplevels.get_mut(&id) {
                    t.outputs.remove(&output.id());
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: raw } => {
                // `state` is a wl_array of native-endian u32 State values
                let fullscreen = raw.as_chunks::<4>().0.iter().any(|&c| {
                    u32::from_ne_bytes(c) == zwlr_foreign_toplevel_handle_v1::State::Fullscreen as u32
                });
                if let Some(t) = state.toplevels.get_mut(&id) {
                    t.fullscreen = fullscreen;
                }
            }
            // output_enter/output_leave/state arrive as a batch ended by `done`;
            // acting on each one alone could briefly see a half-applied change
            // (e.g. fullscreen on the old output) and flip pause twice.
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                state.update_pause_state();
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.remove(&id);
                proxy.destroy();
                state.update_pause_state();
            }
            _ => {}
        }
    }
}

// ── main ─────────────────────────────────────────────────────────────────────

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // ── Wayland connection ────────────────────────────────────────────────────
    let conn = Connection::connect_to_env()
        .context("connecting to the Wayland compositor (is WAYLAND_DISPLAY set?)")?;
    let (globals, event_queue) = registry_queue_init(&conn)
        .context("listing Wayland globals")?;
    let qh: QueueHandle<AppState> = event_queue.handle();

    // ── Bind Wayland globals ──────────────────────────────────────────────────
    let compositor = CompositorState::bind(&globals, &qh)
        .context("compositor does not provide wl_compositor")?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .context("compositor does not support wlr-layer-shell (needed to draw a wallpaper; GNOME lacks it)")?;
    let output_state = OutputState::new(&globals, &qh);
    let registry_state = RegistryState::new(&globals);
    let fractional_scaling = match (
        globals.bind::<WpViewporter, AppState, _>(&qh, 1..=1, NoEvents),
        globals.bind::<WpFractionalScaleManagerV1, AppState, _>(&qh, 1..=1, NoEvents),
    ) {
        (Ok(viewporter), Ok(manager)) => Some(FractionalScaling { viewporter, manager }),
        _ => None,
    };
    if args.verbose {
        let mode = if fractional_scaling.is_some() { "fractional" } else { "integer only" };
        eprintln!("[mpvpaper] scaling: {mode}");
    }
    let toplevel_manager = globals
        .bind::<ZwlrForeignToplevelManagerV1, AppState, _>(&qh, 1..=3, ToplevelManagerData)
        .ok();
    if toplevel_manager.is_none() && args.verbose {
        eprintln!(
            "[mpvpaper] zwlr_foreign_toplevel_management not available; occlusion detection disabled"
        );
    }

    // ── EGL ───────────────────────────────────────────────────────────────────
    // Wayland display pointer is needed for EGL and for the mpv render context
    let display_ptr = conn.display().id().as_ptr() as *mut c_void;
    let egl = init_egl(display_ptr)?;

    // ── Signal handling ───────────────────────────────────────────────────────
    // Block these signals NOW, before libmpv spawns its worker threads. Threads
    // inherit the signal mask of their parent, so libmpv's threads will also have
    // them blocked — preventing libmpv's own signal handlers from firing. The
    // signals are consumed by calloop's signalfd instead.
    //   SIGTERM/SIGINT → stop/kill (2c)
    //   SIGUSR1        → toggle manual pause/resume (2a)
    //   SIGUSR2        → toggle occlusion detection (2b)
    let sig_source = Signals::new(&[
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGUSR1,
        Signal::SIGUSR2,
    ])
    .context("blocking signals for the event loop")?;

    // ── mpv ───────────────────────────────────────────────────────────────────
    // Box::leak gives us &'static Mpv so RenderContext<'static> can live in AppState
    let mpv_config = match mpv_config_lines(&args.mpv_options)? {
        lines if lines.is_empty() => None,
        lines => Some(write_mpv_config(&lines)?),
    };
    let mpv_result = Mpv::with_initializer(|init| {
        init.set_option("input-default-bindings", "yes")?;
        init.set_option("input-terminal", "yes")?;
        init.set_option("terminal", "yes")?;
        init.set_option("config", "yes")?;
        init.set_option("background-color", "#00000000")?;
        init.set_option("vo", "libmpv")?;
        // Offload video decode to the GPU when a usable hwdec backend
        // exists; mpv silently falls back to software decode otherwise.
        // Set before the user's -o options below so `hwdec=no` can override.
        init.set_option("hwdec", "auto")?;
        // A still image is "played" for image-display-duration (default 5s),
        // after which mpv goes idle and we exit. A wallpaper image should stay.
        init.set_option("image-display-duration", "inf")?;
        if let Some(path) = &mpv_config {
            init.load_config(&path.to_string_lossy())?;
        }
        Ok(())
    });
    // Remove the config file whether or not mpv accepted it
    if let Some(path) = &mpv_config {
        std::fs::remove_file(path).ok();
    }
    let mut mpv = mpv_result.context("failed to create mpv instance (check -o options)")?;

    // mpv core events (file started/ended, idle, shutdown) wake the event loop
    // through a second ping; `set_wakeup_callback` needs `&mut`, so before the leak.
    let (mpv_event_sender, mpv_event_source) = calloop::ping::make_ping()?;
    mpv.set_wakeup_callback(move || mpv_event_sender.ping());
    // Playback is over once mpv goes idle after having played something: the
    // file ended without `loop`, or every playlist entry failed.
    mpv.observe_property("idle-active", Format::Flag, 0)?;
    let mpv: &'static Mpv = Box::leak(Box::new(mpv));

    // Create the OpenGL render context
    let render_ctx: RenderContext<'static> = mpv
        .create_render_context(vec![
            RenderParam::WaylandDisplay(display_ptr as *const c_void),
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address: egl_get_proc_address,
                ctx: (),
            }),
        ])
        .context("creating the mpv OpenGL render context")?;

    let mut event_loop: calloop::EventLoop<AppState> = calloop::EventLoop::try_new()?;

    // ── Build app state ───────────────────────────────────────────────────────
    let mut state = AppState {
        registry_state,
        output_state,
        compositor,
        layer_shell,
        fractional_scaling,
        toplevel_manager,
        outputs: Vec::new(),
        monitor: args.output.clone().unwrap_or_default(),
        surface_layer: args.layer.into(),
        show_outputs: args.show_outputs,
        verbose: args.verbose,
        toplevels: HashMap::new(),
        occlusion_enabled: true,
        user_paused: false,
        applied_pause: None,
        egl,
        mpv,
        render_ctx: None, // set below after ping setup
        qh: qh.clone(),
        loop_signal: event_loop.get_signal(),
        playback_started: false,
        playback_failed: false,
    };

    // Two roundtrips: discover globals, then collect output info / create surfaces
    // (OutputHandler::new_output is called here for each output)
    let mut eq = event_queue;
    eq.roundtrip(&mut state)?;
    eq.roundtrip(&mut state)?;

    // ── --show-outputs ────────────────────────────────────────────────────────
    if args.show_outputs {
        for output in state.output_state.outputs() {
            if let Some(info) = state.output_state.info(&output) {
                println!(
                    "Output: {}  Identifier: {}",
                    info.name.as_deref().unwrap_or("?"),
                    info.description.as_deref().unwrap_or("?"),
                );
            }
        }
        return Ok(());
    }

    if state.outputs.is_empty() {
        anyhow::bail!(
            "no output matches '{}' (list them with --show-outputs)",
            state.monitor
        );
    }

    // ── calloop event loop ────────────────────────────────────────────────────
    let loop_handle = event_loop.handle();

    // Wire up mpv render-update → ping → calloop
    let (ping_sender, ping_source) = calloop::ping::make_ping()?;
    let ping_sender2 = ping_sender.clone();
    let mut render_ctx = render_ctx;
    render_ctx.set_update_callback(move || ping_sender2.ping());
    state.render_ctx = Some(render_ctx);

    loop_handle
        .insert_source(ping_source, |_, _, state| {
            if let Some(rc) = &state.render_ctx {
                let _ = rc.update();
            }
            let qh = state.qh.clone();
            for i in 0..state.outputs.len() {
                if state.outputs[i].egl_surface.is_none() {
                    continue;
                }
                if !state.outputs[i].frame_pending {
                    state.render_output(&qh, i);
                } else {
                    state.outputs[i].redraw_needed = true;
                }
            }
        })
        .map_err(|e| e.error)
        .context("adding the ping source to the event loop")?;

    loop_handle
        .insert_source(mpv_event_source, |_, _, state| {
            // One wakeup can cover several events: drain the queue.
            while let Some(event) = state.mpv.wait_event(0.0) {
                match event {
                    Ok(Event::StartFile) => state.playback_started = true,
                    Ok(Event::PropertyChange {
                        name: "idle-active",
                        change: PropertyData::Flag(true),
                        ..
                    }) if state.playback_started => {
                        if state.verbose {
                            eprintln!("[mpvpaper] mpv is idle (playback finished), exiting");
                        }
                        state.loop_signal.stop();
                    }
                    Ok(Event::Shutdown) => {
                        if state.verbose {
                            eprintln!("[mpvpaper] mpv shut down, exiting");
                        }
                        state.loop_signal.stop();
                    }
                    // wait_event reports a failed file as an error event; mpv
                    // has already printed the readable reason to the terminal.
                    Err(e) => {
                        if state.verbose {
                            eprintln!("[mpvpaper] mpv error event: {e:?}");
                        }
                        state.playback_failed = true;
                    }
                    Ok(_) => {}
                }
            }
        })
        .map_err(|e| e.error)
        .context("adding the mpv event source to the event loop")?;

    loop_handle
        .insert_source(sig_source, |event, _, state| match event.signal() {
            Signal::SIGTERM | Signal::SIGINT => state.loop_signal.stop(),
            Signal::SIGUSR1 => {
                state.user_paused = !state.user_paused;
                if state.verbose {
                    eprintln!("[mpvpaper] SIGUSR1: manual pause -> {}", state.user_paused);
                }
                state.update_pause_state();
            }
            Signal::SIGUSR2 => {
                state.occlusion_enabled = !state.occlusion_enabled;
                if state.verbose {
                    eprintln!(
                        "[mpvpaper] SIGUSR2: occlusion detection -> {}",
                        state.occlusion_enabled
                    );
                }
                state.update_pause_state();
            }
            _ => {}
        })
        .map_err(|e| e.error)
        .context("adding the signal source to the event loop")?;

    WaylandSource::new(conn, eq)
        .insert(loop_handle)
        .map_err(|e| e.error)?;

    // Load media
    // clap guarantees exactly one of these is set once --show-outputs is ruled out
    match (&args.playlist, &args.video) {
        (Some(playlist), _) => mpv.command("loadlist", &[playlist, "replace"])?,
        (None, Some(video)) => mpv.command("loadfile", &[video, "replace"])?,
        (None, None) => unreachable!("clap requires a video or --playlist"),
    }

    // Run until a signal, the compositor closing every surface, or mpv
    // finishing/shutting down stops the loop.
    event_loop.run(None, &mut state, |_| {})?;

    // ── Teardown ──────────────────────────────────────────────────────────────
    // The render context frees GL objects, so it goes first, while the EGL
    // context is still current (surfaceless). Outputs then destroy their EGL
    // surfaces in Output::drop. mpv itself stays leaked; the process exits next.
    egl::API
        .make_current(state.egl.display, None, None, Some(state.egl.context))
        .ok();
    drop(state.render_ctx.take());
    state.outputs.clear();

    if state.playback_failed {
        anyhow::bail!("mpv failed to play the media");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{buffer_size, mpv_config_lines};

    #[test]
    fn buffer_size_integer_scales_are_exact() {
        assert_eq!(buffer_size((2560, 1440), 120), (2560, 1440));
        assert_eq!(buffer_size((1280, 720), 240), (2560, 1440));
    }

    #[test]
    fn buffer_size_fractional_scales() {
        // 2880x1800 panel at 1.25x -> 2304x1440 logical
        assert_eq!(buffer_size((2304, 1440), 150), (2880, 1800));
        // 1.5x: the protocol's own example, 100x50 -> 150x75
        assert_eq!(buffer_size((100, 50), 180), (150, 75));
    }

    #[test]
    fn buffer_size_rounds_half_away_from_zero() {
        // 3 * 1.5 = 4.5 -> 5 ; 1 * 1.25 = 1.25 -> 1 ; 3 * 1.25 = 3.75 -> 4
        assert_eq!(buffer_size((3, 1), 180), (5, 2));
        assert_eq!(buffer_size((1, 3), 150), (1, 4));
    }

    fn lines(opts: &[&str]) -> Vec<String> {
        let opts: Vec<String> = opts.iter().map(|s| s.to_string()).collect();
        mpv_config_lines(&opts).unwrap()
    }

    #[test]
    fn splits_space_separated_options() {
        assert_eq!(lines(&["loop no-audio"]), ["loop", "no-audio"]);
    }

    #[test]
    fn strips_leading_dashes() {
        assert_eq!(lines(&["--loop --volume=50"]), ["loop", "volume=%2%50"]);
    }

    #[test]
    fn quoted_value_keeps_spaces_and_specials() {
        assert_eq!(lines(&[r#"title="my # wall""#]), ["title=%9%my # wall"]);
    }

    #[test]
    fn repeated_flags_accumulate() {
        assert_eq!(lines(&["loop", "title=a b"]), ["loop", "title=%1%a", "b"]);
    }

    #[test]
    fn rejects_unbalanced_quotes() {
        assert!(mpv_config_lines(&["title=\"oops".to_string()]).is_err());
    }

    #[test]
    fn empty_input_yields_no_lines() {
        assert!(lines(&[]).is_empty());
    }
}
