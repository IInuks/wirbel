use std::{
    borrow::Cow,
    env,
    ffi::OsString,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        input::InputTime,
        renderer::{
            element::solid::SolidColorBuffer, sync::SyncPoint, utils::with_renderer_surface_state,
        },
    },
    desktop::{
        LayerSurface, PopupGrab, PopupManager, PopupUngrabStrategy, Space, Window,
        WindowSurfaceType, find_popup_root_surface, layer_map_for_output,
        utils::{under_from_surface_tree, with_surfaces_surface_tree},
    },
    input::{
        Seat, SeatState,
        keyboard::{Keycode, LedState},
        pointer::{CursorImageStatus, MotionEvent, RelativeMotionEvent},
    },
    output::Output,
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction, RegistrationToken,
            generic::Generic,
        },
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            Display, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Clock, Logical, Monotonic, Point, Rectangle, SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{
            CompositorClientState, CompositorState, SurfaceData, get_parent, send_surface_state,
            with_states,
        },
        cursor_shape::CursorShapeManagerState,
        dmabuf::DmabufState,
        drm_syncobj::DrmSyncobjState,
        fractional_scale::{FractionalScaleManagerState, with_fractional_scale},
        idle_inhibit::IdleInhibitManagerState,
        idle_notify::IdleNotifierState,
        output::OutputManagerState,
        pointer_constraints::{PointerConstraintsState, with_pointer_constraint},
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        seat::WaylandFocus,
        selection::{
            data_device::DataDeviceState, primary_selection::PrimarySelectionState,
            wlr_data_control::DataControlState,
        },
        session_lock::SessionLockManagerState,
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer, WlrLayerShellState},
            xdg::{
                SurfaceCachedState, ToplevelSurface, XdgShellState, XdgToplevelSurfaceData,
                decoration::XdgDecorationState,
            },
        },
        shm::ShmState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
        xdg_activation::XdgActivationState,
        xwayland_shell::XWaylandShellState,
    },
    xwayland::{X11Surface, X11Wm, XWayland, xwm::WmWindowType},
};

use crate::{
    config::{Action, Config},
    cursor::Cursors,
    focus::KeyboardFocus,
    grabs::Drag,
    handlers::{ForeignToplevelState, ScreencopyState, SessionLock},
    input::Constraint,
    ipc::{Ipc, Position},
    layout::Rect,
    plugin::PluginHost,
    plugin_api::PluginState,
    render::{LayerEntry, LayerPart, LayerTiers},
    safety::{self, Chord},
    stats::Stats,
    workspace::{Frame, FullKind, Monitor, Placement, Workspace},
};

/// The smallest size a user can drag a floating window to.
pub const MIN_FLOATING_SIZE: i32 = 32;
/// Largest share of the output a window takes up when it starts floating.
const FLOATING_SHARE: f64 = 0.75;

/// One edge of a window border.
pub struct BorderEdge {
    pub location: Point<i32, Logical>,
    pub buffer: SolidColorBuffer,
    pub color: [f32; 4],
}

/// Whether a window asks to float by its nature: dialogs and windows of a fixed size.
fn wants_to_float(toplevel: &ToplevelSurface) -> bool {
    let (min, max) = with_states(toplevel.wl_surface(), |states| {
        let mut cached = states.cached_state.get::<SurfaceCachedState>();
        let current = cached.current();
        (current.min_size, current.max_size)
    });
    toplevel.parent().is_some() || (min.w > 0 && min.h > 0 && min == max)
}

/// The same for an X11 window, which has some more ways of saying so.
fn x11_wants_to_float(window: &X11Surface) -> bool {
    let fixed = match (window.min_size(), window.max_size()) {
        (Some(min), Some(max)) => min.w > 0 && min.h > 0 && min == max,
        _ => false,
    };
    let floating_type = matches!(
        window.window_type(),
        Some(
            WmWindowType::Dialog
                | WmWindowType::Menu
                | WmWindowType::Splash
                | WmWindowType::Toolbar
                | WmWindowType::Utility
        )
    );
    fixed || floating_type || window.is_transient_for().is_some() || window.is_modal()
}

/// Whether a window of either kind asks to float by its nature.
pub fn wants_to_float_window(window: &Window) -> bool {
    match (window.toplevel(), window.x11_surface()) {
        (Some(toplevel), _) => wants_to_float(toplevel),
        (None, Some(surface)) => x11_wants_to_float(surface),
        (None, None) => false,
    }
}

/// Whether the client has caught up with the size last asked of it. Until then, the size of what
/// it commits says nothing about what it wants.
fn answered_last_size(toplevel: &ToplevelSurface) -> bool {
    let requested = with_states(toplevel.wl_surface(), |states| {
        let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
        data.lock().unwrap().current_server_state().size
    });
    requested == toplevel.with_committed_state(|state| state.and_then(|state| state.size))
}

/// What lies under a point of the screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Lock,
    Layer(LayerSurface),
    Window(Window),
}

pub struct Wirbel {
    pub start_time: Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, Self>,
    pub loop_signal: LoopSignal,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub decoration_state: XdgDecorationState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub data_control_state: DataControlState,
    pub screencopy: ScreencopyState,
    pub foreign_toplevels: ForeignToplevelState,
    pub cursor_shape_state: CursorShapeManagerState,
    pub viewporter_state: ViewporterState,
    pub fractional_scale_state: FractionalScaleManagerState,
    pub session_lock_state: SessionLockManagerState,
    pub idle_inhibit_state: IdleInhibitManagerState,
    pub idle_notifier_state: IdleNotifierState<Self>,
    pub activation_state: XdgActivationState,
    pub constraints_state: PointerConstraintsState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub presentation_state: PresentationState,
    /// Only where the GPU driver can do it, set up by `offer_syncobj`.
    pub syncobj_state: Option<DrmSyncobjState>,
    pub xwayland_shell_state: XWaylandShellState,
    /// The X11 window manager, once Xwayland is up.
    pub xwm: Option<X11Wm>,
    /// What keeps Xwayland going, see `handlers::xwayland`.
    pub xwayland: XwaylandState,
    pub clock: Clock<Monotonic>,

    pub config: Config,
    /// Where `reload` reads the configuration from.
    pub config_path: Option<PathBuf>,

    /// Mapped windows with their on-screen position. Holds the visible windows only, `monitors`
    /// holds all of them.
    pub space: Space<Window>,
    pub popups: PopupManager,
    pub monitors: Vec<Monitor>,
    /// Index into `monitors`: where new windows open and workspace keys act.
    pub active_monitor: usize,
    /// Toplevels that have not made their initial commit yet, so they are not placed.
    pub unconfigured: Vec<Window>,
    /// Placed windows waiting for their first buffer. They get focus when it arrives.
    pub awaiting_buffer: Vec<Window>,
    /// X11 menus and tooltips: they place themselves, above all windows, and take no focus.
    pub overrides: Vec<Window>,
    pub focused: Option<Window>,
    /// Layer surfaces between their creation or unmap and the commit that maps them.
    pub unmapped_layers: Vec<(LayerSurface, Output)>,
    /// The layer surface that got the keyboard by a click. Goes before `focused`.
    pub layer_focus: Option<LayerSurface>,
    /// The popup grab in progress and the root surface of its popups.
    pub popup_grab: Option<(PopupGrab<Self>, WlSurface)>,
    pub lock: SessionLock,
    /// Surfaces that keep the session from going idle while they are visible.
    pub idle_inhibitors: Vec<WlSurface>,
    /// All visible windows, bottom to top, as of the last `retile`.
    pub frames: Vec<Frame>,
    pub borders: Vec<(Window, Vec<BorderEdge>)>,
    /// Pressed keys that triggered a bind. Their release must not reach a client either.
    pub swallowed_keys: Vec<Keycode>,
    /// Buttons an input filter kept the press of; their release is kept too, filter or not.
    pub swallowed_buttons: Vec<u32>,
    /// The bind of a modifier key, on its way out of the keyboard filter.
    pub modifier_action: Option<Action>,
    /// The timer of a held bind.
    pub bind_repeat: Option<RegistrationToken>,
    pub last_axis_bind: Option<Instant>,
    /// The window drag in progress.
    pub drag: Option<Drag>,
    pub cursor_status: CursorImageStatus,
    /// The theme for named cursors. Stays empty where the host draws them.
    pub cursors: Option<Cursors>,
    /// What the client shows at the pointer during drag and drop.
    pub dnd_icon: Option<WlSurface>,
    /// Where the icon is relative to the pointer. It moves with `wl_surface.offset`.
    pub dnd_offset: Point<i32, Logical>,
    /// Windows that asked for attention and did not get the focus yet.
    pub urgent: Vec<Window>,
    /// The latest press of a key or button: what a popup may take its grab with.
    pub last_press: Serial,
    /// Whether the left button is down, by hand or by `wirbel click`.
    pub left_held: bool,
    /// Where the last absolute device put the pointer, even if a constraint kept it elsewhere.
    pub last_absolute: Option<Point<f64, Logical>>,
    /// The surface `move_pointer` last gave the pointer focus to and the point on it, when no grab
    /// had it: the same again from the same place is nothing new for the client.
    pointer_told: Option<(WlSurface, Point<f64, Logical>)>,
    /// The relative motion of the mouse move being handled, for `move_pointer` to send in the same
    /// frame as the new position. Xwayland posts a frame with relative motion alone on a device of
    /// its own, and Chromium (Steam, Electron) forgets its scroll state on every switch between the
    /// two, which eats wheel steps while the mouse moves.
    pub(crate) pending_relative: Option<RelativeMotionEvent>,
    /// Whether the control socket takes `inject` requests, see `crate::inject`.
    pub test_input: bool,
    /// Buttons and lines of the plugins, see `crate::plugin_input`.
    pub plugin_input: crate::plugin_input::PluginInput,
    pub ipc: Ipc,
    /// The plugins that run, see `crate::plugin`.
    pub plugins: PluginHost,
    /// What they did to the windows, see `crate::plugin_api`.
    pub plugin_state: PluginState,
    /// The extensions built into this compositor and their state, see `crate::extension`.
    pub extensions: crate::extension::Extensions,
    /// What draws an output instead of the scene, see `crate::scene_override`.
    pub scene_override: Option<crate::scene_override::SceneOverrideSlot>,
    /// What draws over an output's picture (the scene or the override), see
    /// `crate::scene_override`.
    pub overlay: Option<crate::scene_override::SceneOverrideSlot>,
    /// Overrides and overlays taken off their output that still have to release their GL objects.
    pub retired_overrides: Vec<crate::scene_override::SceneOverrideSlot>,
    /// What gets the input before binds and clients, see `crate::input_filter`.
    pub input_filter: Option<crate::input_filter::InputFilterSlot>,
    /// What shows windows instead of the layout, see `crate::window_hook`.
    pub window_hook: Option<std::rc::Rc<dyn crate::window_hook::WindowHook>>,
    /// Windows the window hook keeps out of the workspaces, in the order they opened.
    pub held_windows: Vec<Window>,
    /// The windows the window hook showed on each output after the last event loop iteration.
    pub(crate) hook_outputs: Vec<(Window, Output)>,
    /// Set in a shadow, see `crate::vwm::shadow`.
    pub shadow: Option<crate::vwm::shadow::Shadow>,
    /// The invisible windows this compositor started, see `crate::vwm::manager`.
    pub vwm: crate::vwm::manager::Manager,
    /// Gives the output another size and returns it. Set by the headless backend.
    #[allow(clippy::type_complexity)]
    pub resize_output: Option<Box<dyn FnMut((i32, i32)) -> Result<Output, String>>>,
    /// Asks the renderer whether it can use a dmabuf. Set by a backend that offers dmabufs.
    pub import_dmabuf: Box<dyn FnMut(&Dmabuf) -> bool>,

    pub needs_redraw: bool,
    /// Set by `restart`: once the loop stopped, the session starts again.
    pub restart: bool,
    pub stats: Stats,
    /// Asks the backend for a new frame. Set by the backend.
    pub redraw: Box<dyn Fn()>,
    /// Switches to a virtual terminal. Set by a backend that owns one.
    pub change_vt: Option<Box<dyn FnMut(i32)>>,
    /// Tells the GPUs about a newly committed buffer. Set by a backend with more than one.
    pub early_import: Box<dyn FnMut(&WlSurface)>,
    /// Sets the keyboard LEDs. Set by a backend that has real keyboards.
    pub led_update: Box<dyn FnMut(LedState)>,
    /// Sees the same keys as the watcher thread, which is not running in every setup.
    pub chord: Chord,
    /// What the emergency chord does. The binary ends the process here.
    pub emergency: Box<dyn Fn()>,
}

impl Wirbel {
    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
        config: Config,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let dh = display.handle();

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        let (delay, rate) = (config.repeat_delay, config.repeat_rate);
        if let Err(err) = seat.add_keyboard(config.xkb(), delay, rate) {
            tracing::error!(%err, "keymap failed to load, falling back to the xkb default");
            seat.add_keyboard(Default::default(), delay, rate)?;
        }
        seat.add_pointer();

        let socket_name = Self::listen(display, event_loop)?;
        crate::vwm::manager::set_own_display(&socket_name.to_string_lossy());
        let ipc = Ipc::new(event_loop.handle(), &socket_name);
        let clock = Clock::<Monotonic>::new();
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);

        Ok(Self {
            start_time: Instant::now(),
            socket_name,
            loop_handle: event_loop.handle(),
            loop_signal: event_loop.get_signal(),

            compositor_state: CompositorState::new::<Self>(&dh),
            xdg_shell_state: XdgShellState::new::<Self>(&dh),
            layer_shell_state: WlrLayerShellState::new::<Self>(&dh),
            decoration_state: XdgDecorationState::new::<Self>(&dh),
            shm_state: ShmState::new::<Self>(&dh, vec![]),
            dmabuf_state: DmabufState::new(),
            output_manager_state: OutputManagerState::new_with_xdg_output::<Self>(&dh),
            seat_state,
            seat,
            data_device_state: DataDeviceState::new::<Self>(&dh),
            data_control_state: DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                |_| true,
            ),
            primary_selection_state,
            screencopy: ScreencopyState::new(&dh),
            foreign_toplevels: ForeignToplevelState::new(&dh),
            cursor_shape_state: CursorShapeManagerState::new::<Self>(&dh),
            viewporter_state: ViewporterState::new::<Self>(&dh),
            fractional_scale_state: FractionalScaleManagerState::new::<Self>(&dh),
            session_lock_state: SessionLockManagerState::new::<Self, _>(&dh, |_| true),
            idle_inhibit_state: IdleInhibitManagerState::new::<Self>(&dh),
            idle_notifier_state: IdleNotifierState::new(&dh, event_loop.handle()),
            activation_state: XdgActivationState::new::<Self>(&dh),
            constraints_state: PointerConstraintsState::new::<Self>(&dh),
            relative_pointer_state: RelativePointerManagerState::new::<Self>(&dh),
            presentation_state: PresentationState::new::<Self>(&dh, clock.id() as u32),
            syncobj_state: None,
            xwayland_shell_state: XWaylandShellState::new::<Self>(&dh),
            xwm: None,
            xwayland: XwaylandState::default(),
            clock,

            config,
            config_path: None,

            space: Space::default(),
            popups: PopupManager::default(),
            monitors: Vec::new(),
            active_monitor: 0,
            unconfigured: Vec::new(),
            awaiting_buffer: Vec::new(),
            overrides: Vec::new(),
            focused: None,
            unmapped_layers: Vec::new(),
            layer_focus: None,
            popup_grab: None,
            lock: SessionLock::default(),
            idle_inhibitors: Vec::new(),
            frames: Vec::new(),
            borders: Vec::new(),
            swallowed_keys: Vec::new(),
            swallowed_buttons: Vec::new(),
            modifier_action: None,
            bind_repeat: None,
            last_axis_bind: None,
            drag: None,
            cursor_status: CursorImageStatus::default_named(),
            cursors: None,
            dnd_icon: None,
            dnd_offset: Point::default(),
            urgent: Vec::new(),
            last_press: Serial::from(0),
            left_held: false,
            last_absolute: None,
            pointer_told: None,
            pending_relative: None,
            test_input: false,
            plugin_input: Default::default(),
            ipc,
            plugins: PluginHost::default(),
            plugin_state: PluginState::default(),
            extensions: Default::default(),
            scene_override: None,
            overlay: None,
            retired_overrides: Vec::new(),
            input_filter: None,
            window_hook: None,
            held_windows: Vec::new(),
            hook_outputs: Vec::new(),
            shadow: None,
            vwm: Default::default(),
            resize_output: None,
            import_dmabuf: Box::new(|_| false),

            needs_redraw: true,
            restart: false,
            stats: Stats::default(),
            redraw: Box::new(|| {}),
            change_vt: None,
            early_import: Box::new(|_| {}),
            led_update: Box::new(|_| {}),
            chord: Chord::default(),
            emergency: Box::new(|| tracing::error!("emergency chord pressed")),
            display_handle: dh,
        })
    }

    /// Opens the Wayland socket and hooks client traffic into the event loop.
    fn listen(
        display: Display<Self>,
        event_loop: &mut EventLoop<'static, Self>,
    ) -> Result<OsString, Box<dyn std::error::Error>> {
        let socket = ListeningSocketSource::new_auto()?;
        let name = socket.socket_name().to_os_string();
        if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
            let mut path = PathBuf::from(runtime).join(&name).into_os_string();
            safety::remove_at_exit(path.as_ref());
            path.push(".lock");
            safety::remove_at_exit(path.as_ref());
        }
        let handle = event_loop.handle();

        handle.insert_source(socket, |stream, _, state| {
            let client = Arc::new(ClientState::default());
            if let Err(err) = state.display_handle.insert_client(stream, client) {
                tracing::warn!(%err, "failed to add client");
            }
        })?;
        handle.insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state| {
                // Safety: the display is only dropped together with this event source.
                if let Err(err) = unsafe { display.get_mut().dispatch_clients(state) } {
                    tracing::error!(%err, "failed to dispatch clients");
                    state.loop_signal.stop();
                }
                Ok(PostAction::Continue)
            },
        )?;
        Ok(name)
    }

    /// Housekeeping after every event loop iteration.
    pub fn after_dispatch(&mut self) {
        let start = self.stats.start();
        self.space.refresh();
        self.refresh_hook_outputs();
        self.popups.cleanup();
        self.reap_popup_grab();
        self.settle_x11_windows();
        self.lock_refresh();
        self.update_idle_inhibit();
        self.refresh_foreign_toplevels();
        self.publish_workspaces();
        self.plugin_housekeeping();
        if std::mem::take(&mut self.needs_redraw) {
            (self.redraw)();
        }
        if let Err(err) = self.display_handle.flush_clients() {
            tracing::warn!(%err, "failed to flush clients");
        }
        self.stats.tidied(start);
    }

    /// With `--stats`: tells the stats when the GPU is through with a frame.
    pub fn time_gpu(&self, fence: &SyncPoint) {
        let Some(start) = self.stats.start() else {
            return;
        };
        let Some(fd) = fence.export() else {
            return;
        };
        let source = Generic::new(fd, Interest::READ, Mode::OneShot);
        let inserted = self.loop_handle.insert_source(source, move |_, _, state| {
            state.stats.gpu_done(start);
            Ok(PostAction::Remove)
        });
        if let Err(err) = inserted {
            tracing::debug!(%err, "cannot wait for this fence");
        }
    }

    /// A window wants attention. The bar shows it on the workspace, until the window has the focus.
    pub fn mark_urgent(&mut self, window: &Window) {
        if self.focused.as_ref() != Some(window) && !self.urgent.contains(window) {
            self.urgent.push(window.clone());
        }
    }

    /// Runs a shell command as a client of this compositor.
    pub fn spawn(&self, command: &str) {
        self.start(command, false);
    }

    /// A program of the autostart. It gets a process group of its own, which ends with the session:
    /// not all of them notice that the display went away, and some are a loop in a script.
    pub fn autostart(&self, command: &str) {
        self.start(command, true);
    }

    /// A shell command set up as `spawn` runs it (environment, folder, no input), not started
    /// yet: for a caller that wants to watch the child itself (its output, how it ends).
    pub fn client_command(&self, command: &str) -> Command {
        let mut child = Command::new("sh");
        child
            .args(["-c", command])
            .env("WAYLAND_DISPLAY", &self.socket_name)
            .env_remove(safety::SESSION_ENV)
            .stdin(Stdio::null());
        crate::vwm::shadow::restore_drivers(&mut child);
        // So that `wirbel plug` in a terminal edits the config this compositor reads.
        if let Some(config) = &self.config_path {
            child.env("WIRBEL_CONFIG", config);
        }
        // Programs start at home, not in whatever folder wirbel itself was started from.
        if let Some(home) = env::var_os("HOME").filter(|h| Path::new(h).is_dir()) {
            child.current_dir(home);
        }
        // Without Xwayland, a client must not end up on the host's X server.
        match self.xwayland.display {
            Some(display) => child.env("DISPLAY", format!(":{display}")),
            None => child.env_remove("DISPLAY"),
        };
        child
    }

    fn start(&self, command: &str, autostart: bool) {
        let mut child = self.client_command(command);
        if autostart {
            child.process_group(0);
        }
        let child = child.spawn();
        match child {
            Ok(mut child) => {
                let group = child.id() as libc::pid_t;
                if autostart {
                    safety::end_at_exit(group);
                }
                // Reap it when it exits, the compositor has no use for the status.
                std::thread::spawn(move || {
                    let _ = child.wait();
                    if autostart {
                        safety::group_left(group);
                    }
                });
            }
            Err(err) => tracing::warn!(%err, command, "failed to spawn"),
        }
    }

    /// Reads the configuration again. Anything wrong with it keeps the running configuration.
    pub fn reload_config(&mut self) {
        let Some(path) = self.config_path.clone() else {
            tracing::warn!("no configuration file to reload");
            return;
        };
        let config = match Config::load(&path) {
            Ok((config, errors)) if errors.is_empty() => config,
            Ok((_, errors)) => {
                for error in errors {
                    tracing::error!(path = %path.display(), %error, "configuration not reloaded");
                }
                return;
            }
            Err(err) => {
                tracing::error!(path = %path.display(), %err, "configuration not reloaded");
                return;
            }
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if !config.same_keymap(&self.config)
            && let Err(err) = keyboard.set_xkb_config(self, config.xkb())
        {
            tracing::error!(%err, "configuration not reloaded: bad keymap");
            return;
        }
        keyboard.change_repeat_info(config.repeat_rate, config.repeat_delay);
        self.config = config;
        self.reload_extensions();
        self.retile();
        self.sync_plugins();
        tracing::info!("configuration reloaded");
    }

    /// Adds an output at the position the backend gave it. The first output after the last one
    /// went away takes over its windows.
    pub fn add_output(&mut self, output: &Output) {
        self.space.map_output(output, output.current_location());
        match self.monitors.iter().position(|monitor| !monitor.connected) {
            Some(index) => {
                self.monitors[index].output = output.clone();
                self.monitors[index].connected = true;
                self.clamp_floating(index);
            }
            None => self.monitors.push(Monitor::new(output.clone())),
        }
        self.retile();
    }

    /// Removes an output. Its workspaces merge into those of the same number on another output.
    pub fn remove_output(&mut self, output: &Output) {
        let Some(index) = self.monitor_of_output(output) else {
            return;
        };
        let location = self
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location());
        let pointer_lost =
            location.is_some_and(|location| self.monitor_at(location) == Some(index));
        // A render override has nothing to draw on any more: its owner gets to fall back.
        if let Some(slot) = &self.scene_override
            && slot.output() == output
        {
            slot.fail("its output was removed");
        }
        if let Some(slot) = &self.overlay
            && slot.output() == output
        {
            slot.fail("its output was removed");
        }
        self.close_layers(output);
        self.lock_remove_output(output);
        self.screencopy.output_removed(output);
        self.space.unmap_output(output);
        let target = self
            .monitors
            .iter()
            .position(|monitor| monitor.connected && monitor.output != *output);
        let Some(target) = target else {
            self.monitors[index].connected = false;
            self.retile();
            return;
        };

        let removed = self.monitors.remove(index);
        let target = target - usize::from(target > index);
        self.active_monitor = if self.active_monitor == index {
            target
        } else {
            self.active_monitor - usize::from(self.active_monitor > index)
        };
        let area = self.monitor_area(target);
        for (number, mut workspace) in removed.workspaces.into_iter().enumerate() {
            for window in workspace.windows() {
                let Some(placement) = workspace.take(&window) else {
                    continue;
                };
                let placement = match (placement, area) {
                    (Placement::Floating(rect), Some(area)) => {
                        Placement::Floating(rect.clamped_into(area))
                    }
                    (placement, _) => placement,
                };
                self.monitors[target].workspaces[number].put(window, placement);
            }
        }
        self.retile();

        let visible = self
            .focused
            .as_ref()
            .is_some_and(|window| self.is_visible(window));
        if !visible {
            let candidate = self.active_workspace().and_then(Workspace::focus_candidate);
            self.set_focus(candidate);
        }
        if pointer_lost && let Some(area) = self.monitor_area(self.active_monitor) {
            let (x, y) = area.center();
            self.move_pointer((f64::from(x), f64::from(y)).into(), InputTime::now());
        }
    }

    /// To be called by the backend after the size or the scale of `output` changed.
    pub fn output_resized(&mut self, output: &Output) {
        self.screencopy.output_changed(output);
        layer_map_for_output(output).arrange();
        self.lock_configure_output(output);
        if let Some(index) = self.monitor_of_output(output) {
            self.clamp_floating(index);
        }
        self.retile();
    }

    /// Brings the floating windows of a monitor back into its area, after that changed.
    fn clamp_floating(&mut self, index: usize) {
        let Some(area) = self.monitor_area(index) else {
            return;
        };
        for workspace in &mut self.monitors[index].workspaces {
            for entry in &mut workspace.floating {
                entry.rect = entry.rect.clamped_into(area);
                entry.anchor = (None, None);
            }
        }
    }

    pub fn monitor_of_output(&self, output: &Output) -> Option<usize> {
        self.monitors
            .iter()
            .position(|monitor| monitor.output == *output)
    }

    /// The rectangle of a connected monitor.
    pub fn monitor_area(&self, index: usize) -> Option<Rect> {
        let monitor = self
            .monitors
            .get(index)
            .filter(|monitor| monitor.connected)?;
        let area = self.space.output_geometry(&monitor.output)?;
        Some(Rect::new(area.loc.x, area.loc.y, area.size.w, area.size.h))
    }

    /// The part of a connected monitor that panels leave free.
    pub fn work_area(&self, index: usize) -> Option<Rect> {
        let area = self.monitor_area(index)?;
        let zone = layer_map_for_output(&self.monitors[index].output).non_exclusive_zone();
        if zone.size.w <= 0 || zone.size.h <= 0 {
            return Some(area);
        }
        Some(Rect::new(
            area.x + zone.loc.x,
            area.y + zone.loc.y,
            zone.size.w,
            zone.size.h,
        ))
    }

    pub fn monitor_at(&self, location: Point<f64, Logical>) -> Option<usize> {
        (0..self.monitors.len()).find(|index| {
            self.monitor_area(*index)
                .is_some_and(|area| area.contains(location.x, location.y))
        })
    }

    pub fn active_workspace(&self) -> Option<&Workspace> {
        self.monitors
            .get(self.active_monitor)
            .map(Monitor::workspace)
    }

    /// The monitor and workspace of `window`.
    pub fn locate(&self, window: &Window) -> Option<(usize, usize)> {
        self.monitors.iter().enumerate().find_map(|(m, monitor)| {
            let workspaces = monitor.workspaces.iter();
            let w = workspaces.into_iter().position(|ws| ws.contains(window))?;
            Some((m, w))
        })
    }

    pub fn workspace_of_mut(&mut self, window: &Window) -> Option<&mut Workspace> {
        let (m, w) = self.locate(window)?;
        Some(&mut self.monitors[m].workspaces[w])
    }

    pub fn find_window(&self, surface: &WlSurface) -> Option<Window> {
        self.monitors
            .iter()
            .flat_map(|monitor| &monitor.workspaces)
            .flat_map(Workspace::windows)
            .chain(self.held_windows.iter().cloned())
            .find(|window| window.wl_surface().as_deref() == Some(surface))
    }

    /// The window of an X11 surface, managed or not.
    pub fn find_x11(&self, surface: &X11Surface) -> Option<Window> {
        self.monitors
            .iter()
            .flat_map(|monitor| &monitor.workspaces)
            .flat_map(Workspace::windows)
            .chain(self.held_windows.iter().cloned())
            .chain(self.overrides.iter().cloned())
            .find(|window| window.x11_surface() == Some(surface))
    }

    /// Whether `window` is on the shown workspace of a connected monitor. A window hidden behind
    /// a fullscreen window counts, it still may get the focus.
    pub fn is_visible(&self, window: &Window) -> bool {
        self.locate(window).is_some_and(|(m, w)| {
            let monitor = &self.monitors[m];
            monitor.connected && monitor.active == w
        })
    }

    /// Places a window that made its initial commit. Returns false if there is no output yet.
    pub fn place_new_window(&mut self, window: Window) -> bool {
        let Some(toplevel) = window.toplevel().cloned() else {
            return true;
        };
        let requested = toplevel.with_pending_state(|state| {
            if state.states.contains(xdg_toplevel::State::Fullscreen) {
                Some(FullKind::Fullscreen)
            } else if state.states.contains(xdg_toplevel::State::Maximized) {
                Some(FullKind::Maximized)
            } else {
                None
            }
        });
        let placement = if wants_to_float(&toplevel) {
            Placement::Floating(Rect::new(0, 0, 0, 0))
        } else {
            Placement::Tiled
        };
        let wanted = toplevel.with_pending_state(|state| state.fullscreen_output.clone());
        let monitor = wanted
            .as_ref()
            .and_then(Output::from_resource)
            .and_then(|output| self.monitor_of_output(&output));
        if let Some(monitor) = monitor {
            self.active_monitor = monitor;
        }
        self.place(window, placement, requested)
    }

    /// `place_new_window` for a window of the X server. Its size is known from the start, and one
    /// that names a place for itself gets it.
    pub fn place_x11_window(&mut self, window: Window) -> bool {
        let Some(surface) = window.x11_surface().cloned() else {
            return true;
        };
        let requested = if surface.is_fullscreen() {
            Some(FullKind::Fullscreen)
        } else if surface.is_maximized() {
            Some(FullKind::Maximized)
        } else {
            None
        };
        let placement = if x11_wants_to_float(&surface) {
            let wanted = surface.last_configure();
            let placed = wanted.loc != Point::default() && wanted.size.w > 0 && wanted.size.h > 0;
            Placement::Floating(if placed {
                Rect::new(wanted.loc.x, wanted.loc.y, wanted.size.w, wanted.size.h)
            } else {
                Rect::new(0, 0, 0, 0)
            })
        } else {
            Placement::Tiled
        };
        self.place(window, placement, requested)
    }

    fn place(&mut self, window: Window, placement: Placement, requested: Option<FullKind>) -> bool {
        if self.hold_new_window(&window) {
            return true;
        }
        let Some(monitor) = self.monitors.get_mut(self.active_monitor) else {
            return false;
        };
        let workspace = monitor.workspace_mut();
        // In a shadow one window fills the output, what comes after it floats on top.
        let placement = match placement {
            Placement::Tiled if self.shadow.is_some() && !workspace.windows().is_empty() => {
                Placement::Floating(Rect::new(0, 0, 0, 0))
            }
            placement => placement,
        };
        workspace.put(window.clone(), placement);
        // Whoever covers the workspace would hide the newcomer.
        workspace.full = requested.map(|kind| (window.clone(), kind));
        self.awaiting_buffer.push(window);
        self.retile();
        true
    }

    /// Follows the size a floating window gave itself, and places it once it has one.
    pub fn floating_commit(&mut self, window: &Window) {
        // While it covers its workspace, its size is not the one to come back to.
        if self.full_kind(window).is_some() {
            return;
        }
        let (Some((m, w)), geometry) = (self.locate(window), window.geometry().size) else {
            return;
        };
        let area = self.work_area(m);
        let settled = match window.x11_surface() {
            // X has no way of saying that a commit answers a configure, only the size tells.
            Some(surface) => surface.bbox().size == surface.last_configure().size,
            None => window.toplevel().is_some_and(answered_last_size),
        };
        let dragged = self
            .drag
            .as_ref()
            .is_some_and(|drag| drag.window == *window);
        let Some(entry) = self.monitors[m].workspaces[w].floating_entry_mut(window) else {
            return;
        };
        if geometry.w > 0 && geometry.h > 0 && (settled || entry.rect.w == 0) {
            if entry.rect.w == 0
                && let Some(area) = area
            {
                let (x, y) = area.center();
                entry.rect = Rect::new(x - geometry.w / 2, y - geometry.h / 2, 0, 0);
            }
            let content = entry.content();
            entry.rect = content;
            if !dragged {
                entry.anchor = (None, None);
            }
        }
        let content = entry.content();
        let moved = self
            .frames
            .iter()
            .find(|frame| frame.window == *window)
            .is_some_and(|frame| frame.inner != content);
        if moved {
            self.retile();
        }
    }

    /// Brings the screen in line with the workspaces: shows and hides windows, moves them to
    /// their place in stacking order, and tells clients about their size and state.
    pub fn retile(&mut self) {
        let mut frames = Vec::new();
        for index in 0..self.monitors.len() {
            let work = self.work_area(index);
            self.monitors[index].work_area = work;
            if let (Some(area), Some(work)) = (self.monitor_area(index), work) {
                let workspace = self.monitors[index].workspace();
                frames.extend(workspace.frames(area, work, &self.config));
            }
        }

        let hidden: Vec<Window> = self
            .space
            .elements()
            .filter(|window| !frames.iter().any(|frame| frame.window == **window))
            .filter(|window| !self.overrides.contains(window))
            .cloned()
            .collect();
        for window in &hidden {
            self.space.unmap_elem(window);
            self.dismiss_window_popups(window);
            if let Some(surface) = window.x11_surface()
                && let Err(err) = surface.set_hidden(true)
            {
                tracing::debug!(%err, "failed to tell an X11 window that it is hidden");
            }
        }

        for frame in &frames {
            if let Some(toplevel) = frame.window.toplevel() {
                let full = frame.request.full;
                let output = self
                    .locate(&frame.window)
                    .map(|(m, _)| &self.monitors[m].output);
                let wl_output =
                    output
                        .zip(toplevel.wl_surface().client())
                        .and_then(|(output, client)| {
                            (full == Some(FullKind::Fullscreen))
                                .then(|| output.client_outputs(&client).next())
                                .flatten()
                        });
                toplevel.with_pending_state(|state| {
                    state.size = frame.request.size.map(Into::into);
                    state.fullscreen_output = wl_output;
                    match full {
                        Some(FullKind::Fullscreen) => {
                            state.states.set(xdg_toplevel::State::Fullscreen);
                            state.states.unset(xdg_toplevel::State::Maximized);
                        }
                        Some(FullKind::Maximized) => {
                            state.states.set(xdg_toplevel::State::Maximized);
                            state.states.unset(xdg_toplevel::State::Fullscreen);
                        }
                        None => {
                            state.states.unset(xdg_toplevel::State::Fullscreen);
                            state.states.unset(xdg_toplevel::State::Maximized);
                        }
                    }
                });
                toplevel.send_pending_configure();
            }
            if let Some(surface) = frame.window.x11_surface() {
                configure_x11(surface, frame);
            }
            // Mapping again also moves the window to the top, which yields the frame order.
            self.space
                .map_element(frame.window.clone(), (frame.inner.x, frame.inner.y), false);
        }
        for window in &self.overrides {
            if let Some(surface) = window.x11_surface() {
                self.space
                    .map_element(window.clone(), surface.last_configure().loc, false);
            }
        }

        if let Some(xwm) = self.xwm.as_mut() {
            let stack = frames.iter().rev();
            let order = stack.filter_map(|frame| frame.window.x11_surface());
            if let Err(err) = xwm.update_stacking_order_upwards(order) {
                tracing::warn!(%err, "failed to update the X11 stacking order");
            }
        }

        self.frames = frames;
        self.update_borders();
        self.update_surface_scales();
        self.refresh_pointer_focus();
    }

    /// Tells visible surfaces the scale and transform of their output, as far as they changed.
    pub(crate) fn update_surface_scales(&self) {
        let mut roots: Vec<(WlSurface, Output)> = Vec::new();
        for frame in &self.frames {
            if let (Some(root), Some((m, _))) =
                (frame.window.wl_surface(), self.locate(&frame.window))
            {
                roots.push((root.into_owned(), self.monitors[m].output.clone()));
            }
        }
        for monitor in self.monitors.iter().filter(|monitor| monitor.connected) {
            let map = layer_map_for_output(&monitor.output);
            let layers = map.layers().map(LayerSurface::wl_surface);
            roots.extend(layers.map(|layer| (layer.clone(), monitor.output.clone())));
        }
        roots.extend(self.lock.surfaces());

        for (root, output) in roots {
            let popups = PopupManager::popups_for_surface(&root);
            let popups = popups.map(|(popup, _)| popup.wl_surface().clone());
            for tree in popups.chain([root.clone()]) {
                with_surfaces_surface_tree(&tree, |surface, states| {
                    apply_output_scale(surface, states, &output);
                });
            }
        }
    }

    /// The output a surface is shown on, or else the one it is likely to appear on.
    pub fn output_of_surface(&self, surface: &WlSurface) -> Option<Output> {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if let Some(popup) = self.popups.find_popup(&root)
            && let Ok(parent) = find_popup_root_surface(&popup)
        {
            root = parent;
        }
        let window = self.find_window(&root);
        window
            .and_then(|window| self.locate(&window))
            .map(|(m, _)| self.monitors[m].output.clone())
            .or_else(|| self.find_layer(&root).map(|(_, output)| output))
            .or_else(|| self.lock.output_of(&root))
            .or_else(|| {
                let monitor = self.monitors.get(self.active_monitor)?;
                Some(monitor.output.clone())
            })
    }

    pub(crate) fn update_borders(&mut self) {
        self.borders.clear();
        for frame in self.frames.iter().filter(|frame| frame.has_border) {
            let own = self
                .plugin_state
                .effect(&frame.window)
                .and_then(|effect| effect.border);
            let color = if let Some(color) = own {
                color
            } else if self.focused.as_ref() == Some(&frame.window) {
                self.config.focus_color
            } else {
                self.config.border_color
            };
            let edges = border_edges(frame.outer, self.config.border_width, color);
            self.borders.push((frame.window.clone(), edges.collect()));
        }
        self.needs_redraw = true;
    }

    /// Gives `window` the keyboard and raises it. `None` clears the focus.
    pub fn set_focus(&mut self, window: Option<Window>) {
        if window.is_some() {
            self.layer_focus = None;
        }
        self.focus_window(window, true);
        self.update_keyboard_focus();
    }

    /// Who should have the keyboard: the lock screen rules everything, then nobody while an input
    /// filter holds the input, then a layer surface that claims the keyboard, then one that was
    /// clicked, then the focused window.
    pub(crate) fn keyboard_target(&self) -> Option<KeyboardFocus> {
        if self.lock.is_active() {
            let surface = self
                .lock
                .surface_for_input(self.monitors.get(self.active_monitor));
            return surface.map(KeyboardFocus::Surface);
        }
        if let Some(filter) = self.input_filter() {
            if filter.holds_input() {
                return None;
            }
            if filter.routes_input() {
                // What is drawn over the filter's picture comes first, as it would in 2D.
                return self
                    .override_layer_keyboard()
                    .or_else(|| filter.route_keyboard(self));
            }
        }
        let active = self.monitors.get(self.active_monitor).into_iter();
        let monitors = active.chain(&self.monitors);
        for monitor in monitors {
            let map = layer_map_for_output(&monitor.output);
            for layer in [Layer::Overlay, Layer::Top] {
                let exclusive = map.layers_on(layer).rev().find(|surface| {
                    surface.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
                        && has_buffer(surface.wl_surface())
                });
                if let Some(surface) = exclusive {
                    return Some(surface.wl_surface().clone().into());
                }
            }
        }
        let layer = self.layer_focus.as_ref().filter(|layer| {
            self.find_layer(layer.wl_surface()).is_some()
                && layer.can_receive_keyboard_focus()
                && has_buffer(layer.wl_surface())
        });
        let layer = layer.map(|layer| layer.wl_surface().clone().into());
        layer.or_else(|| KeyboardFocus::of_window(self.focused.as_ref()?))
    }

    /// Brings the keyboard in line with `keyboard_target`. Whatever changes the answer calls this.
    pub fn update_keyboard_focus(&mut self) {
        let target = self.keyboard_target();
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.current_focus() != target
        {
            keyboard.set_focus(self, target, SERIAL_COUNTER.next_serial());
        }
        self.update_pointer_constraint();
    }

    /// Withdraws the popups of a window or layer surface the user can no longer see.
    pub fn dismiss_popups(&mut self, surface: &WlSurface) {
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|(_, root)| root == surface)
        {
            self.end_popup_grab();
        }
        for (popup, _) in PopupManager::popups_for_surface(surface) {
            // Fails only for a surface that is gone along with its popups.
            let _ = PopupManager::dismiss_popup(surface, &popup);
        }
    }

    fn dismiss_window_popups(&mut self, window: &Window) {
        if let Some(toplevel) = window.toplevel() {
            self.dismiss_popups(toplevel.wl_surface());
        }
    }

    /// Ends the popup grab and withdraws its popups.
    pub fn end_popup_grab(&mut self) {
        let Some((mut grab, _)) = self.popup_grab.take() else {
            return;
        };
        grab.ungrab(PopupUngrabStrategy::All);
        let serials = [Some(grab.serial()), grab.previous_serial()];
        let serials = serials.into_iter().flatten();
        if let Some(pointer) = self.seat.get_pointer()
            && serials.clone().any(|serial| pointer.has_grab(serial))
        {
            let serial = SERIAL_COUNTER.next_serial();
            pointer.unset_grab(self, serial, InputTime::now());
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && serials.clone().any(|serial| keyboard.has_grab(serial))
        {
            keyboard.unset_grab(self);
        }
        self.update_keyboard_focus();
        self.update_pointer_focus();
    }

    /// Notices a grab that came to an end without us, because its popups went away.
    fn reap_popup_grab(&mut self) {
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|(grab, _)| grab.has_ended())
        {
            self.end_popup_grab();
        }
    }

    /// Only a surface the user can see holds off idling.
    fn update_idle_inhibit(&mut self) {
        self.idle_inhibitors.retain(Resource::is_alive);
        let inhibited = self.idle_inhibitors.iter().any(|surface| {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            self.is_shown(&root)
        });
        self.idle_notifier_state.set_is_inhibited(inhibited);
    }

    /// Whether the root surface `root` is on screen right now.
    fn is_shown(&self, root: &WlSurface) -> bool {
        if self.lock.is_active() {
            return self.lock.output_of(root).is_some();
        }
        self.find_layer(root).is_some()
            || self
                .find_window(root)
                .is_some_and(|window| self.frames.iter().any(|frame| frame.window == window))
    }

    /// Like `set_focus`, with stacking left alone if `raise` is false. A window on a hidden
    /// workspace only becomes the one to focus there. Focusing another window ends the fullscreen
    /// of its workspace, because it would stay hidden otherwise.
    pub fn focus_window(&mut self, window: Option<Window>, raise: bool) {
        let mut restack = false;
        if let Some(window) = &window {
            let Some((m, w)) = self.locate(window) else {
                return;
            };
            let visible = self.is_visible(window);
            let workspace = &mut self.monitors[m].workspaces[w];
            workspace.focused = Some(window.clone());
            if !visible {
                return;
            }
            self.urgent.retain(|other| other != window);
            let workspace = &mut self.monitors[m].workspaces[w];
            if workspace
                .full
                .as_ref()
                .is_some_and(|(full, _)| full != window)
            {
                workspace.full = None;
                restack = true;
            }
            restack |= raise && workspace.raise(window);
            self.active_monitor = m;
            if raise
                && let (Some(xwm), Some(surface)) = (self.xwm.as_mut(), window.x11_surface())
                && let Err(err) = xwm.raise_window(surface)
            {
                tracing::warn!(%err, "failed to raise an X11 window");
            }
        }

        if self.focused == window {
            if restack {
                self.retile();
            }
            return;
        }
        if let Some(old) = self.focused.take() {
            old.set_activated(false);
            if let Some(toplevel) = old.toplevel() {
                toplevel.send_pending_configure();
            }
        }
        if let Some(window) = &window {
            window.set_activated(true);
            if let Some(toplevel) = window.toplevel() {
                toplevel.send_pending_configure();
            }
        }
        self.focused = window;
        self.end_popup_grab();
        self.update_keyboard_focus();
        if restack {
            self.retile();
        } else {
            self.update_borders();
        }
    }

    /// Forgets a window that is gone, or unmapped itself, and moves focus to its neighbour.
    pub fn remove_window(&mut self, window: &Window) {
        // A parked one that hides itself is no longer parked: it comes back as a new window.
        if self
            .vwm
            .borrow
            .as_ref()
            .is_some_and(|borrow| borrow.window == *window)
        {
            self.vwm_end_borrow();
        }
        self.vwm.parked.retain(|parked| parked.window != *window);
        let held = self.held_windows.len();
        self.held_windows.retain(|other| other != window);
        let known = held != self.held_windows.len() || self.locate(window).is_some();
        self.dismiss_window_popups(window);
        self.awaiting_buffer.retain(|other| other != window);
        self.urgent.retain(|other| other != window);
        let next = self.workspace_of_mut(window).and_then(|workspace| {
            workspace.take(window);
            workspace.focus_candidate()
        });
        self.space.unmap_elem(window);
        if self.focused.as_ref() == Some(window) {
            self.focus_window(next, true);
            self.update_keyboard_focus();
        }
        self.retile();
        self.shadow_promote();
        if known {
            self.window_event(window, crate::window_hook::WindowEvent::Unmapped);
        }
    }

    /// In a shadow whose filling window went away, the oldest floating one takes its place:
    /// a start window that made room for the real one.
    fn shadow_promote(&mut self) {
        if self.shadow.is_none() {
            return;
        }
        let Some(monitor) = self.monitors.get(self.active_monitor) else {
            return;
        };
        let workspace = monitor.workspace();
        if !workspace.tiled.items().is_empty() {
            return;
        }
        if let Some(window) = workspace.floating.first().map(|entry| entry.window.clone()) {
            self.toggle_floating(&window);
        }
    }

    /// Enters or leaves floating. A window that starts floating sits in the middle of its output
    /// at the size it had, but no larger than most of the output.
    pub fn toggle_floating(&mut self, window: &Window) {
        let Some((m, w)) = self.locate(window) else {
            return;
        };
        let size = window.geometry().size;
        let area = self.work_area(m);
        let workspace = &mut self.monitors[m].workspaces[w];
        match workspace.take(window) {
            Some(Placement::Floating(_)) => workspace.put(window.clone(), Placement::Tiled),
            Some(Placement::Tiled) => {
                let rect = area.map_or(Rect::new(0, 0, size.w, size.h), |area| {
                    let limit = |length: i32| (f64::from(length) * FLOATING_SHARE) as i32;
                    let w = size
                        .w
                        .clamp(MIN_FLOATING_SIZE, limit(area.w).max(MIN_FLOATING_SIZE));
                    let h = size
                        .h
                        .clamp(MIN_FLOATING_SIZE, limit(area.h).max(MIN_FLOATING_SIZE));
                    let (x, y) = area.center();
                    Rect::new(x - w / 2, y - h / 2, w, h)
                });
                workspace.put(window.clone(), Placement::Floating(rect));
            }
            None => return,
        }
        workspace.focused = Some(window.clone());
        self.retile();
    }

    /// Makes `window` cover its workspace, or ends that if `kind` is `None`.
    pub fn set_full(&mut self, window: &Window, kind: Option<FullKind>) {
        let Some(workspace) = self.workspace_of_mut(window) else {
            return;
        };
        match kind {
            Some(kind) => workspace.full = Some((window.clone(), kind)),
            None if workspace
                .full
                .as_ref()
                .is_some_and(|(full, _)| full == window) =>
            {
                workspace.full = None;
            }
            None => return,
        }
        self.retile();
        if kind.is_some() {
            self.set_focus(Some(window.clone()));
        }
    }

    pub fn full_kind(&self, window: &Window) -> Option<FullKind> {
        let (m, w) = self.locate(window)?;
        let workspace = &self.monitors[m].workspaces[w];
        workspace
            .full
            .as_ref()
            .filter(|(full, _)| full == window)
            .map(|(_, kind)| *kind)
    }

    pub fn window_at(&self, position: Point<f64, Logical>) -> Option<Window> {
        match self.under(position)?.0 {
            Target::Window(window) => Some(window),
            _ => None,
        }
    }

    pub fn surface_under(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.under(position)
            .map(|(_, surface, location)| (surface, location))
    }

    /// The layer surface drawn over a render override at `position` (`override_layers`), its
    /// surface there and where that surface begins.
    pub fn override_layer_under(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(LayerSurface, WlSurface, Point<f64, Logical>)> {
        let output = self.scene_override.as_ref()?.output();
        let area = self.space.output_geometry(output)?;
        if !area.to_f64().contains(position) {
            return None;
        }
        layer_under(&self.override_layers(output), position)
    }

    /// The layer surface drawn over a render override that should have the keyboard: one that
    /// claims it, else the one that was clicked.
    fn override_layer_keyboard(&self) -> Option<KeyboardFocus> {
        let output = self.scene_override.as_ref()?.output();
        let entries = self.override_layers(output);
        let shown = |layer: &LayerSurface| has_buffer(layer.wl_surface());
        let exclusive = entries.iter().map(|entry| &entry.layer).find(|layer| {
            layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                && shown(layer)
        });
        let clicked = || {
            let layer = self.layer_focus.as_ref()?;
            let listed = entries.iter().any(|entry| entry.layer == *layer);
            (listed && layer.can_receive_keyboard_focus() && shown(layer)).then_some(layer)
        };
        let layer = exclusive.or_else(clicked)?;
        Some(layer.wl_surface().clone().into())
    }

    /// Whether a layer surface drawn over a render override claims the keyboard.
    pub fn override_layer_exclusive(&self) -> bool {
        let Some(slot) = self.scene_override.as_ref() else {
            return false;
        };
        self.override_layers(slot.output()).iter().any(|entry| {
            entry.layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                && has_buffer(entry.layer.wl_surface())
        })
    }

    /// The topmost thing at `position`, with its surface and where that surface begins. A locked
    /// session has nothing but lock surfaces.
    pub fn under(
        &self,
        position: Point<f64, Logical>,
    ) -> Option<(Target, WlSurface, Point<f64, Logical>)> {
        let monitor = self.monitor_at(position);
        if self.lock.is_active() {
            let area = self.monitor_area(monitor?)?;
            let root = self.lock.surface_on(&self.monitors[monitor?].output)?;
            let origin = Point::<i32, Logical>::from((area.x, area.y));
            let relative = position - origin.to_f64();
            let (surface, offset) =
                under_from_surface_tree(&root, relative, (0, 0), WindowSurfaceType::ALL)?;
            return Some((Target::Lock, surface, (offset + origin).to_f64()));
        }

        let LayerTiers { above, below } =
            monitor.map_or_else(LayerTiers::default, |index| self.layer_tiers(index));
        let on_layer = |entries: &[LayerEntry]| {
            layer_under(entries, position)
                .map(|(layer, surface, location)| (Target::Layer(layer), surface, location))
        };
        on_layer(&above)
            .or_else(|| {
                self.space.elements().rev().find_map(|window| {
                    let location = self.space.element_location(window)? - window.geometry().loc;
                    let relative = position - location.to_f64();
                    // What is cut off in the picture is not there for the pointer either.
                    let kind = match self.overflow_clip(window, location) {
                        Some(clip) if !clip.to_f64().contains(position) => {
                            WindowSurfaceType::POPUP | WindowSurfaceType::SUBSURFACE
                        }
                        _ => WindowSurfaceType::ALL,
                    };
                    let (surface, offset) = window.surface_under(relative, kind)?;
                    let location = (offset + location).to_f64();
                    Some((Target::Window(window.clone()), surface, location))
                })
            })
            .or_else(|| on_layer(&below))
    }

    /// The nearest point to `location` on any output. Without outputs, `location` itself.
    pub fn clamp_to_outputs(&self, location: Point<f64, Logical>) -> Point<f64, Logical> {
        let areas = (0..self.monitors.len()).filter_map(|index| self.monitor_area(index));
        if areas
            .clone()
            .any(|area| area.contains(location.x, location.y))
        {
            return location;
        }
        let distance = |(x, y): &(f64, f64)| (x - location.x).powi(2) + (y - location.y).powi(2);
        areas
            .map(|area| area.closest_point(location.x, location.y))
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .map_or(location, Into::into)
    }

    /// The one place that moves the pointer, whatever the reason. Anything else that changes its
    /// position has to come through here, or `wirbel pos` misses it. Returns where it ended up.
    pub fn move_pointer(
        &mut self,
        location: Point<f64, Logical>,
        time: InputTime,
    ) -> Point<f64, Logical> {
        let location = self.clamp_to_outputs(location);
        let Some(pointer) = self.seat.get_pointer() else {
            return location;
        };
        let under = self.pointer_target(location);
        // A locked pointer stays on its surface, even if that surface moved under it since.
        let locked = matches!(self.active_constraint(), Some(Constraint::Locked));
        if locked && under.as_ref().map(|(surface, _)| surface) == pointer.current_focus().as_ref()
        {
            return pointer.current_location();
        }
        // Some clients take every motion as news, even to where they were told the pointer is
        // already (an X11 game reading raw motion through Xwayland jumps).
        let grabbed = pointer.is_grabbed();
        let told = under
            .as_ref()
            .map(|(surface, origin)| (surface.clone(), location - *origin));
        let focused =
            under.as_ref().map(|(surface, _)| surface) == pointer.current_focus().as_ref();
        // The protocol sends 1/256 of a pixel: less than that from what the client was told is
        // nothing (a drift adds up and is sent once it is more).
        let same = match (&told, &self.pointer_told) {
            (Some((surface, at)), Some((before, was))) => {
                const UNIT: f64 = 1.0 / 256.0;
                surface == before && (at.x - was.x).abs() < UNIT && (at.y - was.y).abs() < UNIT
            }
            (None, None) => true,
            _ => false,
        };
        if !grabbed && focused && same && location == pointer.current_location() {
            // The output under it may have changed all the same.
            let position = self.pointer_position();
            self.ipc.publish(&position);
            self.update_pointer_constraint();
            return location;
        }
        self.pointer_told = if grabbed { None } else { told };
        let serial = SERIAL_COUNTER.next_serial();
        let event = MotionEvent {
            location,
            serial,
            time,
        };
        let entering = under
            .as_ref()
            .filter(|(surface, _)| pointer.current_focus().as_ref() != Some(surface))
            .filter(|(surface, _)| {
                let client = surface.client().map(|client| client.id());
                client.is_some() && client == self.xwayland.client
            })
            .cloned();
        pointer.motion(self, under.clone(), &event);
        // The mouse move that brought the pointer here, in the same frame (see `pending_relative`).
        if let Some(relative) = self.pending_relative.take() {
            pointer.relative_motion(self, under, &relative);
        } else if let Some(focus) = entering {
            // Xwayland makes a pointer entering an X11 window without relative motion in the same
            // frame into raw motion by the absolute position, which games reading raw motion take
            // for a move by that much (when coming back to a game that caught the pointer). With a
            // relative motion of nothing it gives them none.
            let still = RelativeMotionEvent {
                delta: Point::default(),
                delta_unaccel: Point::default(),
                time,
            };
            pointer.relative_motion(self, Some(focus), &still);
        }
        pointer.frame(self);
        self.needs_redraw = true;
        let position = self.pointer_position();
        self.ipc.publish(&position);
        self.update_pointer_constraint();
        location
    }

    /// A constraint holds while the pointer is inside its region and its window has the keyboard:
    /// a window the user is not working with does not get to catch the pointer.
    pub fn update_pointer_constraint(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(surface) = pointer.current_focus() else {
            return;
        };
        let root_of = |mut surface: WlSurface| {
            while let Some(parent) = get_parent(&surface) {
                surface = parent;
            }
            surface
        };
        let focused = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| focus.wl_surface().map(Cow::into_owned))
            .map(root_of);
        let wanted = focused == Some(root_of(surface.clone()));
        let location = pointer.current_location();
        let origin = self.pointer_target(location).map(|under| under.1);
        with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            let inside = origin.is_some_and(|origin| {
                let local = (location - origin).to_i32_floor();
                constraint
                    .region()
                    .is_none_or(|region| region.contains(local))
            });
            if wanted && inside {
                constraint.activate();
            } else if constraint.is_active() && !wanted {
                constraint.deactivate();
            }
        });
    }

    /// Where the pointer is, as `wirbel pos` shows it.
    pub fn pointer_position(&self) -> Position {
        let location = self
            .seat
            .get_pointer()
            .map_or_else(Point::default, |pointer| pointer.current_location());
        Position {
            x: location.x,
            y: location.y,
            output: self
                .monitor_at(location)
                .map(|index| self.monitors[index].output.name()),
        }
    }

    /// Moves the pointer to where it shows `point` of `surface`, if it is over that surface now.
    pub fn warp_pointer_onto(&mut self, surface: &WlSurface, point: Point<f64, Logical>) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if let Some(location) = self.pointer_showing(surface, point, pointer.current_location()) {
            self.warp_pointer(location);
        }
    }

    /// Where the pointer shows `point` of `surface`, starting from `start`, which has to be over
    /// that surface. Where a filter routes the pointer, the point on a surface need not be a fixed
    /// offset from the pointer (the surface may be shown scaled or turned), so this homes in on it
    /// and ends at the nearest place still on the surface.
    pub fn pointer_showing(
        &self,
        surface: &WlSurface,
        point: Point<f64, Logical>,
        start: Point<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        let local_at = |location: Point<f64, Logical>| {
            self.pointer_target(location)
                .filter(|(under, _)| under == surface)
                .map(|(_, origin)| location - origin)
        };
        let (mut location, mut local) = (start, local_at(start)?);
        // Surface pixels per pointer pixel along each axis, learnt from each step.
        let mut scale = (1.0, 1.0);
        for _ in 0..8 {
            let error = point - local;
            if error.x.abs() < 0.01 && error.y.abs() < 0.01 {
                break;
            }
            // A step that leaves the surface is cut in half until it stays on it.
            let mut step = Point::from((error.x / scale.0, error.y / scale.1));
            let mut found = None;
            for _ in 0..8 {
                if let Some(next_local) = local_at(location + step) {
                    found = Some((location + step, next_local));
                    break;
                }
                step = step.downscale(2.0);
            }
            let Some((next, next_local)) = found else {
                break;
            };
            let (moved, changed) = (next - location, next_local - local);
            if moved.x.abs() > 1e-6 && changed.x / moved.x > 1e-3 {
                scale.0 = changed.x / moved.x;
            }
            if moved.y.abs() > 1e-6 && changed.y / moved.y > 1e-3 {
                scale.1 = changed.y / moved.y;
            }
            (location, local) = (next, next_local);
        }
        Some(location)
    }

    /// Moves the pointer on the compositor's own behalf. A grab keeps it where it is.
    pub fn warp_pointer(&mut self, location: Point<f64, Logical>) {
        let grabbed = self
            .seat
            .get_pointer()
            .is_none_or(|pointer| pointer.is_grabbed());
        if !grabbed {
            self.move_pointer(location, InputTime::now());
        }
    }

    /// Re-evaluates what is under the pointer, for when windows or outputs changed around it.
    pub fn refresh_pointer_focus(&mut self) {
        if let Some(pointer) = self.seat.get_pointer() {
            self.move_pointer(pointer.current_location(), InputTime::now());
        }
    }

    /// Like `refresh_pointer_focus`, but stays silent if the pointer is still on the same surface.
    pub fn update_pointer_focus(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let under = self.pointer_target(pointer.current_location());
        if under.map(|(surface, _)| surface) != pointer.current_focus() {
            self.refresh_pointer_focus();
        }
    }

    pub fn time(&self) -> Duration {
        self.start_time.elapsed()
    }
}

/// Tells an X11 window about its frame, as far as anything changed. A floating window has the last
/// word on its size, like all clients, so what it is told may differ from what it shows so far.
fn configure_x11(surface: &X11Surface, frame: &Frame) {
    let (w, h) = frame.request.size.unwrap_or((frame.inner.w, frame.inner.h));
    let extents = surface.frame_extents();
    let rect = Rectangle::new(
        (frame.inner.x - extents.left, frame.inner.y - extents.top).into(),
        (
            w + extents.left + extents.right,
            h + extents.top + extents.bottom,
        )
            .into(),
    );
    let full = frame.request.full == Some(FullKind::Fullscreen);
    let maximized = frame.request.full == Some(FullKind::Maximized);
    let result = (|| {
        if surface.is_hidden() {
            surface.set_hidden(false)?;
        }
        if surface.is_fullscreen() != full {
            surface.set_fullscreen(full)?;
        }
        if surface.is_maximized() != maximized {
            surface.set_maximized(maximized)?;
        }
        Ok::<_, smithay::reexports::x11rb::errors::ConnectionError>(())
    })();
    if let Err(err) = result {
        tracing::debug!(%err, "failed to update an X11 window");
    }
    if surface.last_configure() != rect
        && let Err(err) = surface.configure(rect)
    {
        tracing::debug!(?err, "failed to configure an X11 window");
    }
}

/// Whether a surface has content to show.
pub(crate) fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

/// Sends the scale and transform of `output` to `surface`, as far as they changed.
pub fn apply_output_scale(surface: &WlSurface, states: &SurfaceData, output: &Output) {
    let scale = output.current_scale();
    send_surface_state(
        surface,
        states,
        scale.integer_scale(),
        output.current_transform(),
    );
    with_fractional_scale(states, |fractional| {
        fractional.set_preferred_scale(scale.fractional_scale());
    });
}

pub(crate) fn border_edges(
    tile: Rect,
    width: i32,
    color: [f32; 4],
) -> impl Iterator<Item = BorderEdge> {
    let Rect { x, y, w, h } = tile;
    let side = width.min(w).min(h);
    [
        (x, y, w, side),
        (x, y + h - side, w, side),
        (x, y + side, side, h - 2 * side),
        (x + w - side, y + side, side, h - 2 * side),
    ]
    .into_iter()
    .filter(|(_, _, w, h)| *w > 0 && *h > 0)
    .map(move |(x, y, w, h)| BorderEdge {
        location: (x, y).into(),
        buffer: SolidColorBuffer::new((w, h), color),
        color,
    })
}

/// What it takes to keep an X server running.
#[derive(Debug, Default)]
pub struct XwaylandState {
    /// The display number. Known from the start: clients may connect before the server is up, and
    /// wait for it.
    pub display: Option<u32>,
    /// Dropping this ends the server.
    pub server: Option<XWayland>,
    /// When it was started, to give up on a server that keeps dying.
    pub starts: Vec<Instant>,
    /// Its connection as a Wayland client, once it is ready.
    pub client: Option<smithay::reexports::wayland_server::backend::ClientId>,
    /// The wirbel binary, to wait for the first X11 program in place of the server. Set by
    /// `crate::app`; without one the server starts at once.
    pub waiter: Option<PathBuf>,
    /// Whether the server of now began as a waiter.
    pub waiting: bool,
    /// The types of what Wayland programs hold in the clipboard and the primary selection, for a
    /// server that starts later.
    pub clipboard: Option<Vec<String>>,
    pub primary: Option<Vec<String>>,
}

/// Per-client data.
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// The first of `entries` (front to back) with a surface at `position`, that surface and where
/// it begins.
fn layer_under(
    entries: &[LayerEntry],
    position: Point<f64, Logical>,
) -> Option<(LayerSurface, WlSurface, Point<f64, Logical>)> {
    entries.iter().find_map(|entry| {
        let relative = position - entry.location.to_f64();
        let kind = match entry.part {
            LayerPart::Whole => WindowSurfaceType::ALL,
            LayerPart::Surface => WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE,
            LayerPart::Popups => WindowSurfaceType::POPUP | WindowSurfaceType::SUBSURFACE,
        };
        let (surface, offset) = entry.layer.surface_under(relative, kind)?;
        let location = (offset + entry.location).to_f64();
        Some((entry.layer.clone(), surface, location))
    })
}
