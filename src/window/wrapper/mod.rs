//! Owns the window state for each neovim route on the winit thread. A route can
//! receive redraws before it has a window. This wrapper keeps its renderer and
//! handler in a `RouteCore`, then moves them into a window route. Session
//! switches can occur in either phase.

use std::cell::RefCell;
use std::fmt;
use std::mem::take;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Context;
use approx::AbsDiffEq;
use log::trace;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use rustc_hash::FxHashMap;
use winit::dpi;
use winit::dpi::PhysicalSize;
use winit::event::Ime;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::Cursor;
use winit::window::Fullscreen;
use winit::window::Theme;
use winit::window::UserAttentionType;
use winit::window::Window;
use winit::window::WindowId;

use super::EventPayload;
use super::EventTarget;
use super::KeyboardManager;
use super::MessageSelectionEvent;
use super::MouseManager;
use super::OverlayEvent;
use super::ProgressBarUpdate;
use super::RouteId;
use super::UserEvent;
use super::WindowCommand;
use super::WindowSettings;
use super::WindowSettingsChanged;
use super::WindowSize;
use crate::CmdLineSettings;
use crate::bridge::NeovimHandler;
use crate::bridge::NeovimRuntime;
use crate::bridge::OpenArgs;
use crate::bridge::OpenMode;
use crate::bridge::ParallelCommand;
use crate::bridge::SerialCommand;
use crate::bridge::SessionTarget;
use crate::bridge::SessionTransition;
use crate::bridge::StartupMessage;
use crate::bridge::TransitionFailure;
use crate::bridge::send_ui;
use crate::bridge::set_active_route_handler;
use crate::bridge::unregister_route_handler;
use crate::clipboard::ClipboardHandle;
use crate::cmd_line::GeometryArgs;
use crate::cmd_line::MouseCursorIcon;
use crate::profiling::tracy_frame;
use crate::profiling::tracy_gpu_collect;
use crate::profiling::tracy_gpu_zone;
use crate::profiling::tracy_plot;
use crate::profiling::tracy_zone;
use crate::renderer::DrawCommand;
use crate::renderer::DrawCommandResult;
use crate::renderer::MessageSelection;
use crate::renderer::Renderer;
use crate::renderer::RendererSettingsChanged;
use crate::renderer::SkiaRenderer;
use crate::renderer::StartupMessageFlush;
use crate::renderer::VSync;
use crate::renderer::create_skia_renderer;
use crate::running_tracker::RunningTracker;
use crate::settings::Config;
use crate::settings::DEFAULT_GRID_SIZE;
use crate::settings::MIN_GRID_SIZE;
use crate::settings::RendererHotReloadConfigs;
use crate::settings::Settings;
use crate::settings::SettingsChanged;
use crate::settings::WindowHotReloadConfigs;
use crate::settings::clamped_grid_size;
use crate::settings::font::FontSettings;
use crate::settings::load_last_window_settings;
use crate::units::GridRect;
use crate::units::GridScale;
use crate::units::GridSize;
use crate::units::PixelPos;
use crate::units::PixelRect;
use crate::units::PixelSize;
use crate::window::ShouldRender;
use crate::window::ThemeSettings;
use crate::window::create_window;
use crate::window::determine_grid_size;
use crate::window::determine_window_size;

#[cfg_attr(target_os = "macos", path = "macos/mod.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "windows", path = "windows/mod.rs")]
mod platform;

const GRID_TOLERANCE: f32 = 1e-3;

impl StartupMessageFlush {
    fn into_command(self, messages: Vec<StartupMessage>) -> Option<ParallelCommand> {
        match self {
            Self::Replay if messages.is_empty() => None,
            Self::Replay => Some(ParallelCommand::ReplayStartupMessages { messages }),
            Self::RestoreMessageUi => Some(ParallelCommand::FlushStartupMessages { messages }),
        }
    }
}

fn flush_startup_messages_if_ready(result: &mut DrawCommandResult, neovim_handler: &NeovimHandler) {
    let Some(flush) = result.startup_message_flush else {
        return;
    };

    let messages = take(&mut result.startup_messages);
    if let Some(command) = flush.into_command(messages) {
        send_ui(command, neovim_handler);
    }
}

fn round_or_op<Op: FnOnce(f32) -> f32>(v: f32, op: Op) -> f32 {
    let rounded = v.round();
    if v.abs_diff_eq(&rounded, GRID_TOLERANCE) { rounded } else { op(v) }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WindowPadding {
    pub top: u32,
    pub left: u32,
    pub right: u32,
    pub bottom: u32,
}

impl WindowPadding {
    fn content_size(&self, size: PixelSize<u32>) -> PixelSize<u32> {
        PixelSize::new(
            size.width.saturating_sub(self.left).saturating_sub(self.right),
            size.height.saturating_sub(self.top).saturating_sub(self.bottom),
        )
    }
}

#[derive(PartialEq, PartialOrd)]
enum UIState {
    Initing, // Running init.vim/lua
    WaitingForWindowCreate,
    FirstFrame,
    Showing, // No pending resizes
}

enum GeometryTarget {
    Maximized,
    Size(PhysicalSize<u32>),
    Grid(GridSize<u32>),
    None,
}

/// Where the window is, or was before it went fullscreen.
#[derive(Clone, Copy, Debug)]
pub struct WindowGeometry {
    pub maximized: bool,
    pub position: Option<dpi::PhysicalPosition<i32>>,
    pub pixel_size: dpi::PhysicalSize<u32>,
    pub grid_size: Option<GridSize<u32>>,
}

impl WindowGeometry {
    fn new(window: &Window, maximized: bool, grid_size: Option<GridSize<u32>>) -> Self {
        Self {
            maximized,
            position: window.outer_position().ok(),
            pixel_size: window.inner_size(),
            grid_size,
        }
    }
}

#[derive(Default)]
pub struct ShortcutHandling {
    overlay_consumed: bool,
    keyboard_consumed: bool,
}

pub struct RouteWindow {
    pub skia_renderer: Rc<RefCell<Box<dyn SkiaRenderer>>>,
    pub winit_window: Rc<Window>,
    pub neovim_handler: NeovimHandler,
    pub mouse_manager: Rc<RefCell<Box<MouseManager>>>,
    pub renderer: Rc<RefCell<Box<Renderer>>>,
    #[cfg(target_os = "macos")]
    pub macos_feature: Option<Rc<RefCell<Box<platform::feature::MacosWindowFeature>>>>,
    pub title: String,
    #[cfg(target_os = "macos")]
    document: platform::DocumentState,
    pub last_applied_window_size: dpi::PhysicalSize<u32>,
    pub last_synced_grid_size: Option<GridSize<u32>>,
}

impl RouteWindow {
    fn is_fullscreen(&self) -> bool {
        // `fullscreen` covers neither simple fullscreen nor tabs opened in a fullscreen window.
        #[cfg(target_os = "macos")]
        if winit::platform::macos::WindowExtMacOS::simple_fullscreen(&*self.winit_window)
            || self.with_macos_feature(|feature| feature.is_native_fullscreen_enabled())
                == Some(true)
        {
            return true;
        }
        self.winit_window.fullscreen().is_some()
    }
}

impl fmt::Debug for RouteWindow {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("RouteWindow")
            .field("skia_renderer", &"...")
            .field("winit_window", &self.winit_window)
            .field("neovim_handler", &self.neovim_handler)
            .finish()
    }
}

pub struct Route {
    pub route_id: RouteId,
    pub window: RouteWindow,
    cwd: Option<PathBuf>,
    pub pending_initial_window_size: Option<WindowSize>,
    state: RouteState,
    #[cfg(target_os = "macos")]
    launch_config: platform::RouteLaunchConfig,
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Route").field("window", &self.window).field("state", &"...").finish()
    }
}

struct RouteState {
    font_changed_last_frame: bool,
    saved_inner_size: dpi::PhysicalSize<u32>,
    saved_grid_size: Option<GridSize<u32>>,
    requested_columns: Option<u32>,
    requested_lines: Option<u32>,
    window_padding: WindowPadding,
    is_minimized: bool,
    geometry_changed: bool,
    geometry_before_fullscreen: Option<WindowGeometry>,
    ime_enabled: bool,
    ime_area: (dpi::PhysicalPosition<u32>, dpi::PhysicalSize<u32>),
    inferred_theme: Option<Theme>,
    vsync: Option<VSync>,
}

impl RouteState {
    fn new() -> Self {
        Self {
            font_changed_last_frame: false,
            saved_inner_size: Default::default(),
            saved_grid_size: None,
            requested_columns: None,
            requested_lines: None,
            window_padding: WindowPadding { left: 0, right: 0, top: 0, bottom: 0 },
            is_minimized: false,
            geometry_changed: false,
            geometry_before_fullscreen: None,
            ime_enabled: false,
            ime_area: Default::default(),
            inferred_theme: None,
            vsync: None,
        }
    }
}

/// A route waiting for its first winit window. `request_window_creation`
/// inserts this core after UI attachment so initial redraws have a renderer.
/// A draw batch requesting display records that fact in `should_show_observed`
/// and schedules window creation while the UI is initializing. Later,
/// `try_create_window` moves its handler and renderer into a `Route`.
struct RouteCore {
    route_id: RouteId,
    renderer: Rc<RefCell<Box<Renderer>>>,
    neovim_handler: NeovimHandler,
    cwd: Option<PathBuf>,
    title: String,
    #[cfg(target_os = "macos")]
    document: platform::DocumentState,
    mouse_enabled: bool,
    pending_initial_window_size: Option<WindowSize>,
    last_synced_grid_size: Option<GridSize<u32>>,
    inferred_theme: Option<Theme>,
    should_show_observed: bool,
    font_changed_last_frame: bool,
}

/// A request held until the previous session for the route reports exit. The
/// grid size is captured when the wrapper stages the UI event and used for the
/// new attachment. The ID pairs a restart with any later abort report.
struct TransitionRequest {
    request_id: u64,
    transition: SessionTransition,
    grid_size: GridSize<u32>,
}

/// At most one pending switch per route, including routes without a window. A
/// newer event replaces the request for that route. A matching aborted restart
/// is removed. Otherwise the exit handler takes the request once before
/// deciding whether to keep or remove that route.
#[derive(Default)]
struct PendingTransitions(FxHashMap<RouteId, TransitionRequest>);

impl PendingTransitions {
    fn insert(&mut self, route_id: RouteId, request: TransitionRequest) {
        self.0.insert(route_id, request);
    }

    fn cancel_aborted_restart(&mut self, route_id: RouteId, request_id: u64) {
        if self.0.get(&route_id).is_some_and(|request| {
            request.request_id == request_id
                && matches!(request.transition, SessionTransition::Restart(_))
        }) {
            self.0.remove(&route_id);
        }
    }

    fn take(&mut self, route_id: RouteId) -> Option<TransitionRequest> { self.0.remove(&route_id) }
}

/// Main-thread owner of route cores, windows and pending session switches.
/// `Application` creates it and dispatches redraw, transition, and exit events
/// here. A server switch keeps the route identity and its renderer until the
/// old session reports exit, even if the window has not been created yet.
pub struct WinitWindowWrapper {
    // Don't rearrange this, unless you have a good reason to do so
    // The destruction order has to be correct
    pub routes: FxHashMap<WindowId, Route>,
    route_cores: FxHashMap<RouteId, RouteCore>,
    /// The initial route whose draw batch requested display. `try_create_window`
    /// takes the ID. `None` means no initial window is waiting to be created.
    pending_window_creation_route: Option<RouteId>,
    pub runtime: Option<NeovimRuntime>,
    pub runtime_tracker: RunningTracker,
    pending_transition: PendingTransitions,
    keyboard_manager: KeyboardManager,
    ui_state: UIState,

    settings: Arc<Settings>,
    clipboard: ClipboardHandle,
    startup_error: Option<String>,

    #[cfg(target_os = "macos")]
    window_navigation: platform::WindowNavigationState,
}

impl WinitWindowWrapper {
    pub fn new(
        _initial_font_settings: Option<FontSettings>,
        settings: Arc<Settings>,
        runtime_tracker: RunningTracker,
        clipboard_handle: ClipboardHandle,
    ) -> Self {
        let (runtime, startup_error) = match NeovimRuntime::new(clipboard_handle.clone()) {
            Ok(rt) => (Some(rt), None),
            Err(e) => {
                let msg = format!("Failed to create neovim runtime: {e:?}");
                log::error!("{msg}");
                (None, Some(msg))
            }
        };

        Self {
            routes: Default::default(),
            route_cores: FxHashMap::default(),
            pending_window_creation_route: None,
            runtime,
            runtime_tracker,
            pending_transition: PendingTransitions::default(),
            keyboard_manager: KeyboardManager::new(settings.clone()),
            ui_state: UIState::Initing,
            settings: settings.clone(),
            clipboard: clipboard_handle,
            startup_error,
            #[cfg(target_os = "macos")]
            window_navigation: platform::WindowNavigationState::new(settings.as_ref()),
        }
    }

    fn report_startup_error(&self, proxy: &EventLoopProxy<EventPayload>, message: String) {
        self.runtime_tracker.quit_with_code(1, &message);
        let _ = proxy.send_event(EventPayload::all(UserEvent::NeovimLaunchError { message }));
    }

    pub fn request_window_creation(&mut self, proxy: &EventLoopProxy<EventPayload>) {
        if !self.routes.is_empty() || !self.route_cores.is_empty() {
            return;
        }

        if let Some(error) = self.startup_error.take() {
            self.report_startup_error(proxy, error);
            return;
        }

        let persisted_window_settings = load_last_window_settings().ok();
        let desired_window_size =
            determine_window_size(persisted_window_settings.as_ref(), &self.settings.clone());
        let desired_grid_size =
            determine_grid_size(&desired_window_size, persisted_window_settings);
        let pending_initial_window_size = match desired_window_size.clone() {
            WindowSize::Grid(_) | WindowSize::NeovimGrid => Some(desired_window_size),
            WindowSize::Maximized | WindowSize::Size(_) => None,
        };
        let config = Config::init();
        let renderer = Rc::new(RefCell::new(Box::new(Renderer::new(
            1.0,
            config.clone(),
            self.settings.clone(),
        ))));

        let route_id = RouteId::next();
        let runtime = self.runtime.as_mut().expect("Neovim runtime has not been initialized");

        let neovim_handler = match runtime.launch(
            route_id,
            proxy.clone(),
            desired_grid_size,
            self.runtime_tracker.clone(),
            self.settings.clone(),
            &config,
            None,
            OpenMode::Startup,
        ) {
            Ok(handler) => handler,
            Err(err) => {
                let msg = format!("Failed to launch neovim runtime: {err:?}");
                log::error!("{msg}");
                self.report_startup_error(proxy, msg);
                return;
            }
        };

        self.route_cores.insert(
            route_id,
            RouteCore {
                route_id,
                renderer,
                neovim_handler,
                cwd: None,
                title: String::from("Neovide"),
                #[cfg(target_os = "macos")]
                document: platform::DocumentState::default(),
                mouse_enabled: true,
                pending_initial_window_size,
                last_synced_grid_size: None,
                inferred_theme: None,
                should_show_observed: false,
                font_changed_last_frame: false,
            },
        );
    }

    pub fn has_pending_window_creation(&self) -> bool {
        self.pending_window_creation_route.is_some()
    }

    pub fn is_empty(&self) -> bool { self.routes.is_empty() && self.route_cores.is_empty() }

    pub fn exit(&mut self) {
        for route in self.routes.values_mut() {
            route.state.vsync = None;
        }
    }

    pub fn set_fullscreen(&mut self, window_id: WindowId, fullscreen: bool) {
        self.update_geometry_before_fullscreen(window_id);
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let window = route.window.winit_window.clone();
        if fullscreen {
            let handle = window.current_monitor();
            window.set_fullscreen(Some(Fullscreen::Borderless(handle)));
        } else {
            window.set_fullscreen(None);
        }
    }

    pub fn minimize_window(&mut self) {
        let Some(route) = self.focused_route() else {
            return;
        };
        let window = route.window.winit_window.clone();
        window.set_minimized(true);
    }

    pub fn set_ime(&mut self, window_id: WindowId, ime_enabled: bool) {
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let window = route.window.winit_window.clone();
        window.set_ime_allowed(ime_enabled);
    }

    pub fn handle_window_command(&mut self, target: EventTarget, command: WindowCommand) {
        tracy_zone!("handle_window_commands", 0);
        if let EventTarget::Route(route_id) = target
            && self.window_id_for_route(route_id).is_none()
        {
            self.handle_route_core_window_command(route_id, command);
            return;
        }

        let Some(target_window_id) = self.resolve_target_window_id(target) else {
            return;
        };

        match command {
            WindowCommand::TitleChanged(new_title) => {
                self.handle_title_changed(target_window_id, new_title)
            }
            WindowCommand::SetMouseEnabled(mouse_enabled) => {
                if let Some(route) = self.routes.get(&target_window_id) {
                    let mut mouse_manager = route.window.mouse_manager.borrow_mut();
                    mouse_manager.enabled = mouse_enabled;
                }
            }
            WindowCommand::ListAvailableFonts => self.send_font_names(target_window_id),
            WindowCommand::FocusWindow => {
                if let Some(route) = &self.routes.get(&target_window_id) {
                    let window = &route.window.winit_window;
                    match window.window_handle().map(|handle| handle.as_raw()) {
                        Ok(RawWindowHandle::Wayland(_)) => {
                            // focus_window does nothing on wayland
                            // request activation and let the compositor decide whether to focus us
                            window.request_user_attention(Some(UserAttentionType::Informational));
                        }
                        _ => window.focus_window(),
                    }
                }

                #[cfg(target_os = "macos")]
                if let Some(feature) = self.macos_feature_for_window(target_window_id) {
                    feature.borrow().activate_application();
                }
            }
            #[cfg(target_os = "macos")]
            WindowCommand::DocumentStateChanged { path, modified } => {
                if let Some(route) = self.routes.get_mut(&target_window_id) {
                    route.window.document = platform::DocumentState { path, modified };
                }
                self.apply_document_state(target_window_id);
            }
            #[cfg(target_os = "macos")]
            WindowCommand::TouchpadPressure { col, row, entity, guifont, kind } => {
                self.handle_touchpad_pressure_command(
                    target_window_id,
                    col,
                    row,
                    entity,
                    guifont,
                    kind,
                );
            }
            #[cfg(target_os = "macos")]
            WindowCommand::HighlightMatchingPair { grid, row, column, text } => {
                self.handle_highlight_matching_pair_command(
                    target_window_id,
                    grid,
                    row,
                    column,
                    text,
                );
            }
            WindowCommand::Minimize => {
                self.minimize_window();
                if let Some(route) = self.routes.get_mut(&target_window_id) {
                    route.state.is_minimized = true;
                }
            }
            WindowCommand::ThemeChanged(new_theme) => {
                if let Some(route) = self.routes.get_mut(&target_window_id)
                    && route.state.inferred_theme != new_theme
                {
                    route.state.inferred_theme = new_theme;
                    let WindowSettings { theme, .. } = self.settings.get::<WindowSettings>();
                    if matches!(theme, ThemeSettings::BgColor) {
                        self.apply_theme_for_window(target_window_id);
                    }
                }
            }
            #[cfg(windows)]
            WindowCommand::RegisterRightClick => platform::register_right_click(),
            #[cfg(windows)]
            WindowCommand::UnregisterRightClick => platform::unregister_right_click(),
        }
    }

    fn handle_route_core_window_command(&mut self, route_id: RouteId, command: WindowCommand) {
        let Some(route_core) = self.route_cores.get_mut(&route_id) else {
            return;
        };

        match command {
            WindowCommand::TitleChanged(new_title) => {
                route_core.title = new_title;
            }
            #[cfg(target_os = "macos")]
            WindowCommand::DocumentStateChanged { path, modified } => {
                route_core.document = platform::DocumentState { path, modified };
            }
            WindowCommand::SetMouseEnabled(mouse_enabled) => {
                route_core.mouse_enabled = mouse_enabled;
            }
            WindowCommand::ThemeChanged(new_theme) => {
                route_core.inferred_theme = new_theme;
            }
            WindowCommand::ListAvailableFonts => {
                let renderer = route_core.renderer.borrow();
                let font_names = renderer.font_names();
                send_ui(
                    ParallelCommand::DisplayAvailableFonts(font_names),
                    &route_core.neovim_handler,
                );
            }
            _ => {}
        }
    }

    pub fn handle_window_settings_changed(
        &mut self,
        target: EventTarget,
        changed_setting: WindowSettingsChanged,
    ) {
        tracy_zone!("handle_window_settings_changed");
        let window_ids = self.window_ids_for_target(target);
        match changed_setting {
            WindowSettingsChanged::ObservedColumns(columns) => {
                log::info!("columns changed");
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get_mut(window_id) {
                        route.state.requested_columns =
                            columns.and_then(|v| match u32::try_from(v) {
                                Ok(value) => Some(value),
                                Err(_) => {
                                    log::warn!("Invalid columns value {v}, ignoring");
                                    None
                                }
                            });
                    }
                }
            }
            WindowSettingsChanged::ObservedLines(lines) => {
                log::info!("lines changed");
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get_mut(window_id) {
                        route.state.requested_lines = lines.and_then(|v| match u32::try_from(v) {
                            Ok(value) => Some(value),
                            Err(_) => {
                                log::warn!("Invalid lines value {v}, ignoring");
                                None
                            }
                        });
                    }
                }
            }
            WindowSettingsChanged::Fullscreen(fullscreen) => {
                for window_id in window_ids.iter() {
                    self.set_fullscreen(*window_id, fullscreen);
                }
            }
            WindowSettingsChanged::InputIme(ime_enabled) => {
                for window_id in window_ids.iter() {
                    self.set_ime(*window_id, ime_enabled);
                }
            }
            WindowSettingsChanged::ScaleFactor(user_scale_factor) => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get_mut(window_id) {
                        let mut renderer = route.window.renderer.borrow_mut();
                        renderer.handle_user_scale_factor_change(user_scale_factor.into());
                        route.state.font_changed_last_frame = true;
                    }
                }
            }
            WindowSettingsChanged::WindowBlurred(blur) => {
                let WindowSettings { opacity, .. } = self.settings.get::<WindowSettings>();
                let transparent = opacity < 1.0;
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get(window_id) {
                        let window = route.window.winit_window.clone();
                        window.set_blur(blur && transparent);
                    }
                }
            }
            WindowSettingsChanged::MessageAreaDragSelection(enabled) if !enabled => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get(window_id) {
                        route.window.mouse_manager.borrow_mut().clear_message_selection();
                        route.window.renderer.borrow_mut().set_message_selection(None);
                    }
                }
            }
            WindowSettingsChanged::Opacity(..) | WindowSettingsChanged::NormalOpacity(..) => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get(window_id) {
                        let mut renderer = route.window.renderer.borrow_mut();
                        renderer.prepare_lines(true);
                    }
                }
            }
            WindowSettingsChanged::Theme(..) => {
                for window_id in window_ids.iter() {
                    self.apply_theme_for_window(*window_id);
                }
            }
            _ => {}
        }
        self.handle_platform_window_settings_changed(&window_ids, changed_setting);
    }

    fn handle_render_settings_changed(
        &mut self,
        target: EventTarget,
        changed_setting: RendererSettingsChanged,
    ) {
        let window_ids = self.window_ids_for_target(target);
        match changed_setting {
            RendererSettingsChanged::TextGamma(..)
            | RendererSettingsChanged::TextContrast(..)
            | RendererSettingsChanged::PixelGeometry(..) => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.routes.get_mut(window_id) {
                        let mut skia_renderer = route.window.skia_renderer.borrow_mut();
                        skia_renderer.resize();
                        route.state.font_changed_last_frame = true;
                    }
                }
            }
            _ => {}
        }
    }

    pub fn handle_title_changed(&mut self, window_id: WindowId, new_title: String) {
        if let Some(route) = self.routes.get_mut(&window_id) {
            let window = route.window.winit_window.clone();
            route.window.title = new_title.clone();
            window.set_title(&new_title);
        }
    }

    fn get_theme_for(&self, inferred_theme: Option<Theme>) -> Option<Theme> {
        let WindowSettings { theme, .. } = self.settings.get::<WindowSettings>();
        match theme {
            ThemeSettings::Auto => None,
            ThemeSettings::Light => Some(Theme::Light),
            ThemeSettings::Dark => Some(Theme::Dark),
            ThemeSettings::BgColor => inferred_theme,
        }
    }

    fn apply_theme_for_window(&self, window_id: WindowId) {
        if let Some(route) = self.routes.get(&window_id) {
            let window = route.window.winit_window.clone();
            let theme = self.get_theme_for(route.state.inferred_theme);
            window.set_theme(theme);
        }
    }

    pub fn send_font_names(&self, window_id: WindowId) {
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let renderer = route.window.renderer.borrow();
        let neovim_handler = &route.window.neovim_handler;
        let font_names = renderer.font_names();
        send_ui(ParallelCommand::DisplayAvailableFonts(font_names), neovim_handler);
    }

    pub fn handle_quit(&mut self, window_id: WindowId) {
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let neovim_handler = &route.window.neovim_handler;
        send_ui(ParallelCommand::Quit, neovim_handler);
    }

    pub fn handle_focus_lost(&mut self, window_id: WindowId) {
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let neovim_handler = &route.window.neovim_handler;
        send_ui(ParallelCommand::FocusLost, neovim_handler);
    }

    pub fn handle_focus_gained(&mut self, window_id: WindowId) {
        {
            let Some(route) = self.routes.get(&window_id) else {
                return;
            };

            #[cfg(target_os = "macos")]
            route.window.with_macos_feature(|feature| feature.refresh_inline_system_tabs());

            set_active_route_handler(route.route_id);
            let neovim_handler = &route.window.neovim_handler;
            send_ui(ParallelCommand::FocusGained, neovim_handler);
            // Got focus back after being minimized previously
            if route.state.is_minimized {
                // Sending <NOP> after suspend triggers the `VimResume` AutoCmd
                send_ui(SerialCommand::Keyboard("<NOP>".into()), neovim_handler);

                if let Some(route) = self.routes.get_mut(&window_id) {
                    route.state.is_minimized = false;
                }
            }
        }

        #[cfg(target_os = "macos")]
        self.handle_focus_gain_for_shortcuts(window_id);
    }

    fn preprocess_window_input(
        &mut self,
        window_id: WindowId,
        event: &WindowEvent,
    ) -> Option<OverlayEvent> {
        let shortcut_handling = self.handle_platform_shortcuts(window_id, event);
        if shortcut_handling.overlay_consumed {
            return Some(OverlayEvent::Unchanged);
        }

        let route = self.routes.get_mut(&window_id)?;
        let neovim_handler = &route.window.neovim_handler;

        let mouse_result = {
            let mut mouse_manager = route.window.mouse_manager.borrow_mut();
            let window = route.window.winit_window.clone();
            let renderer = route.window.renderer.borrow();
            mouse_manager.handle_event(
                event,
                &self.keyboard_manager,
                &renderer,
                &window,
                neovim_handler,
            )
        };

        if !shortcut_handling.keyboard_consumed {
            self.keyboard_manager.handle_event(event, neovim_handler);
        }

        {
            let mut renderer = route.window.renderer.borrow_mut();
            renderer.handle_event(event);
        }

        Some(mouse_result.overlay_event)
    }

    pub fn handle_window_event(&mut self, window_id: WindowId, event: WindowEvent) -> bool {
        // Events can still arrive after the associated window has been torn down.
        let Some(overlay_event) = self.preprocess_window_input(window_id, &event) else {
            return false;
        };

        // Message selection via mouse drag is a *client* overlay rendered by Neovide, not a
        // Neovim draw command. It can change on mouse move/release without new draw commands,
        // so force a redraw whenever the message selection state changes.
        let message_selection_needs_render = match overlay_event {
            OverlayEvent::Unchanged => false,
            OverlayEvent::MessageSelection(action) => {
                self.apply_message_selection_event(window_id, action)
            }
        };

        let mut should_render = true;
        let mut pending_focus_event: Option<bool> = None;
        #[cfg(target_os = "macos")]
        let mut resized = false;

        {
            let Some(route) = self.routes.get_mut(&window_id) else {
                return false;
            };
            let neovim_handler = &route.window.neovim_handler;

            match event {
                WindowEvent::CloseRequested => {
                    tracy_zone!("CloseRequested");
                    self.handle_quit(window_id);
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    tracy_zone!("ScaleFactorChanged");
                    self.handle_scale_factor_update(window_id, scale_factor);
                }
                WindowEvent::Resized { .. } => {
                    route.state.geometry_changed = true;
                    let mut skia_renderer = route.window.skia_renderer.borrow_mut();
                    skia_renderer.resize();
                    #[cfg(target_os = "macos")]
                    {
                        resized = true;
                        if let Some(macos_feature) = &mut route.window.macos_feature {
                            macos_feature.borrow_mut().handle_size_changed();
                        }
                    }
                }
                WindowEvent::DroppedFile(path) => {
                    tracy_zone!("DroppedFile");
                    let file_path = match path.into_os_string().into_string() {
                        Ok(path) => path,
                        Err(path) => {
                            log::warn!(
                                "Dropped file path is not valid UTF-8; skipping to avoid path corruption: {:?}",
                                path
                            );
                            return false;
                        }
                    };
                    send_ui(
                        ParallelCommand::FileDrop { path: file_path, tabs: None },
                        neovim_handler,
                    );
                }
                WindowEvent::Focused(focus) => {
                    tracy_zone!("Focused");
                    pending_focus_event = Some(focus);
                }
                WindowEvent::Moved(_) => {
                    tracy_zone!("Moved");
                    route.state.geometry_changed = true;
                    let window = route.window.winit_window.clone();
                    if let Some(vsync) = route.state.vsync.as_mut() {
                        vsync.update(&window);
                    }
                }
                WindowEvent::ThemeChanged(_) => {
                    tracy_zone!("ThemeChanged");
                    #[cfg(target_os = "macos")]
                    route.window.with_macos_feature(|feature| {
                        feature.refresh_scrollbar_appearance();
                        feature.refresh_inline_system_tabs();
                    });
                }
                #[cfg(target_os = "macos")]
                WindowEvent::TouchpadPressure { stage, .. } => {
                    tracy_zone!("TouchpadPressure");
                    route.window.handle_touchpad_pressure(stage);
                }
                WindowEvent::Ime(Ime::Enabled) => {
                    log::info!("Ime enabled");
                    route.state.ime_enabled = true;
                    self.update_ime_position(window_id, true);
                }
                WindowEvent::Ime(Ime::Disabled) => {
                    log::info!("Ime disabled");
                    route.state.ime_enabled = false;
                }
                _ => {
                    tracy_zone!("Unknown WindowEvent");
                    should_render = false;
                }
            }
        }

        #[cfg(target_os = "macos")]
        if resized {
            self.update_scrollbar_layout_from_window(window_id);
            self.sync_native_tabs_resize(window_id);
        }

        should_render |= message_selection_needs_render;

        if let Some(focus) = pending_focus_event {
            if focus {
                self.handle_focus_gained(window_id);
            } else {
                self.handle_focus_lost(window_id);
            }
        }

        self.ui_state >= UIState::FirstFrame && should_render
    }

    fn apply_message_selection_event(
        &mut self,
        window_id: WindowId,
        action: MessageSelectionEvent,
    ) -> bool {
        let Some(route) = self.routes.get(&window_id) else {
            return false;
        };

        match action {
            MessageSelectionEvent::Outside => false,
            MessageSelectionEvent::Clear => {
                route.window.renderer.borrow_mut().set_message_selection(None);
                true
            }
            MessageSelectionEvent::Update(selection) => {
                route.window.renderer.borrow_mut().set_message_selection(Some(selection));
                true
            }
            MessageSelectionEvent::Finish(selection) => {
                self.copy_message_selection(window_id, selection);
                route.window.renderer.borrow_mut().set_message_selection(None);
                true
            }
        }
    }

    fn copy_message_selection(&self, window_id: WindowId, selection: MessageSelection) {
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let renderer = route.window.renderer.borrow();
        let Some(window) = renderer.rendered_windows.get(&selection.grid_id) else {
            return;
        };

        let height = window.grid_size.height;
        let width = window.grid_size.width;
        if height == 0 || width == 0 {
            return;
        }

        let max_row = height - 1;
        let max_col = width - 1;
        let start_row = selection.start.y.min(max_row);
        let end_row = selection.end.y.min(max_row);
        let (row_start, row_end) =
            if start_row <= end_row { (start_row, end_row) } else { (end_row, start_row) };

        let start_col = selection.start.x.min(max_col);
        let end_col = selection.end.x.min(max_col);
        let (col_start, col_end) =
            if start_col <= end_col { (start_col, end_col) } else { (end_col, start_col) };

        let mut lines = Vec::new();
        for row in row_start..=row_end {
            let row_start_col = if row == row_start { col_start } else { 0 };
            let row_end_col = if row == row_end { col_end } else { max_col };
            if let Some(line) = window.line_text_range(row, row_start_col, row_end_col) {
                lines.push(line);
            }
        }

        if lines.is_empty() || lines.iter().all(|line| line.is_empty()) {
            return;
        }

        let text = lines.join("\n");

        if let Some(clipboard) = self.clipboard.upgrade()
            && let Ok(mut clipboard) = clipboard.lock()
        {
            #[cfg(target_os = "linux")]
            let _ = clipboard.set_contents(text.clone(), "*");
            let _ = clipboard.set_contents(text, "+");
        }
    }

    pub fn handle_user_event(&mut self, event: EventPayload) {
        let EventPayload { payload, target } = event;
        let needs_window = matches!(payload, UserEvent::SettingsChanged(_));

        if needs_window && !self.has_routes_for_target(target) {
            return;
        }

        match payload {
            UserEvent::DrawCommandBatch(batch) => match target {
                EventTarget::Window(window_id) => self.handle_draw_commands(window_id, batch),
                EventTarget::Route(route_id) => {
                    self.handle_draw_commands_for_route(route_id, batch)
                }
                _ => log::warn!("DrawCommandBatch event missing window/route target"),
            },
            UserEvent::WindowCommand(e) => {
                self.handle_window_command(target, e);
            }
            UserEvent::SettingsChanged(SettingsChanged::Window(e)) => {
                self.handle_window_settings_changed(target, e);
            }
            UserEvent::SettingsChanged(SettingsChanged::Renderer(e)) => {
                self.handle_render_settings_changed(target, e);
            }
            #[cfg(target_os = "macos")]
            UserEvent::MacShortcut(command) => {
                self.handle_mac_shortcut(command);
            }
            UserEvent::ShowProgressBar { update } => {
                self.handle_progress_bar(target, update);
            }
            _ => {}
        }
    }

    pub fn clear_renderer(&mut self, window_id: WindowId) {
        if let Some(route) = self.routes.get(&window_id) {
            let mut renderer = route.window.renderer.borrow_mut();
            renderer.clear();
            #[cfg(target_os = "macos")]
            route.window.with_macos_feature_mut(|feature| {
                feature.apply_scrollbar_snapshot(&renderer);
            });
        }
    }

    pub fn draw_frame(&mut self, window_id: WindowId, dt: f32) {
        tracy_zone!("draw_frame");

        let content_rect = self.get_content_pixel_rect_from_window(window_id);
        let Some(route) = self.routes.get_mut(&window_id) else {
            return;
        };
        let window = route.window.winit_window.clone();
        let Some(vsync) = route.state.vsync.as_mut() else {
            return;
        };

        {
            let mut renderer = route.window.renderer.borrow_mut();
            let mut skia_renderer = route.window.skia_renderer.borrow_mut();
            renderer.draw_frame(skia_renderer.canvas(), &content_rect, dt);

            if let Err(error) = skia_renderer.flush() {
                log::error!("Failed to flush frame: {error}");
                return;
            }

            {
                tracy_gpu_zone!("wait for vsync");
                vsync.wait_for_vsync();
            }

            skia_renderer.swap_buffers();
        }
        if self.ui_state == UIState::FirstFrame {
            window.set_visible(true);
            self.ui_state = UIState::Showing;
        }

        #[cfg(target_os = "macos")]
        route.window.with_macos_feature_mut(|feature| {
            let renderer = route.window.renderer.borrow();
            feature.update_scrollbar_from_renderer(&renderer, dt);
        });
        tracy_frame();
        tracy_gpu_collect();
    }

    pub fn refresh_rate_for_window(&self, window_id: WindowId, settings: &Settings) -> Option<f32> {
        let route = self.routes.get(&window_id)?;
        let vsync = route.state.vsync.as_ref()?;
        Some(vsync.get_refresh_rate(&route.window.winit_window, settings))
    }

    pub fn request_redraw_for_window(&mut self, window_id: WindowId) -> Option<bool> {
        let route = self.routes.get_mut(&window_id)?;
        let vsync = route.state.vsync.as_mut()?;
        if vsync.uses_winit_throttling() {
            vsync.request_redraw(&route.window.winit_window);
            Some(true)
        } else {
            Some(false)
        }
    }

    pub fn animate_frame(&mut self, window_id: WindowId, dt: f32) -> bool {
        tracy_zone!("animate_frame", 0);
        let route = match self.routes.get(&window_id) {
            Some(route) => route,
            None => return false,
        };
        let mut renderer = route.window.renderer.borrow_mut();

        let grid_scale = renderer.grid_renderer.grid_scale;

        let res = renderer.animate_frame(
            &self.get_grid_rect_from_window(window_id, grid_scale, GridSize::default()),
            dt,
        );
        tracy_plot!("animate_frame", res as u8 as f64);
        renderer.prepare_lines(false);
        #[allow(clippy::let_and_return)]
        res
    }

    pub fn try_create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: &EventLoopProxy<EventPayload>,
        cwd: Option<&Path>,
        args: Option<OpenArgs>,
    ) {
        let creating_initial_window = self.routes.is_empty();
        let route_id = if creating_initial_window {
            if self.ui_state != UIState::WaitingForWindowCreate {
                return;
            }

            let Some(route_id) = self.pending_window_creation_route.take() else {
                return;
            };

            route_id
        } else {
            RouteId::next()
        };

        tracy_zone!("try_create_window");

        let persisted_window_settings = load_last_window_settings().ok();
        let mut desired_window_size =
            determine_window_size(persisted_window_settings.as_ref(), &self.settings.clone());
        let mut desired_grid_size =
            determine_grid_size(&desired_window_size, persisted_window_settings);

        #[cfg(target_os = "macos")]
        let mut host_window_position: Option<winit::dpi::PhysicalPosition<i32>> = None;
        #[cfg(target_os = "macos")]
        let mut host_tab: Option<platform::HostTab> = None;

        let mut host_geometry_before_fullscreen = None;
        if !self.routes.is_empty()
            && let Some(host_id) = self.get_focused_route()
            && let Some(host_route) = self.routes.get(&host_id)
        {
            if host_route.window.is_fullscreen() {
                host_geometry_before_fullscreen = host_route.state.geometry_before_fullscreen;
            }
            desired_window_size = WindowSize::Size(host_route.window.last_applied_window_size);
            desired_grid_size = host_route.window.last_synced_grid_size.or_else(|| {
                let renderer = host_route.window.renderer.borrow();
                Some(renderer.get_grid_size())
            });
            #[cfg(target_os = "macos")]
            {
                host_window_position = host_route.window.winit_window.outer_position().ok();
                host_tab = self
                    .macos_feature_for_window(host_id)
                    .and_then(|feature| feature.borrow().host_tab_for_new_window());
            }
        }
        let initial_inferred_theme = if creating_initial_window {
            self.route_cores.get(&route_id).and_then(|route_core| route_core.inferred_theme)
        } else {
            None
        };
        let theme = self.get_theme_for(initial_inferred_theme);
        let maximized = matches!(desired_window_size, WindowSize::Maximized);
        let window_config = create_window(event_loop, maximized, "Neovide", &self.settings, theme);
        let window = Rc::new(window_config.window.clone());
        let mut route_title = String::from("Neovide");
        #[cfg(target_os = "macos")]
        let mut route_document = platform::DocumentState::default();
        let mut route_last_synced_grid_size = None;
        let mut route_inferred_theme = None;
        let mut route_mouse_enabled = true;
        let mut should_apply_initial_window_size = false;
        let mut route_font_changed_last_frame = false;

        let WindowSettings {
            input_ime,
            opacity,
            normal_opacity,
            window_blurred,
            fullscreen,
            #[cfg(target_os = "macos")]
            input_macos_option_key_is_meta,
            #[cfg(target_os = "macos")]
            macos_simple_fullscreen,

            #[cfg(target_os = "windows")]
            corner_preference,
            #[cfg(target_os = "windows")]
            title_background_color,
            #[cfg(target_os = "windows")]
            title_text_color,
            ..
        } = self.settings.get::<WindowSettings>();

        #[cfg(target_os = "macos")]
        let fullscreen = self.fullscreen_for_new_window(creating_initial_window, fullscreen);

        #[cfg(target_os = "macos")]
        let host_tab = host_tab.filter(|_| !fullscreen);

        // Capture per-route launch config before args is consumed into OpenMode.
        // For the initial window (args is None, uses OpenMode::Startup), pull from
        // CmdLineSettings so "New Window" can clone the initial invocation's config.
        #[cfg(target_os = "macos")]
        let route_launch_config =
            self.route_launch_config_for_window_creation(args.as_ref(), creating_initial_window);

        let (renderer, neovim_handler, route_pending_initial_window_size, route_cwd) =
            if creating_initial_window {
                let Some(route_core) = self.route_cores.remove(&route_id) else {
                    log::warn!("Missing pending route core for initial route {route_id:?}");
                    return;
                };
                debug_assert_eq!(route_core.route_id, route_id);
                route_title = route_core.title;
                #[cfg(target_os = "macos")]
                {
                    route_document = route_core.document;
                }
                route_last_synced_grid_size = route_core.last_synced_grid_size;
                route_inferred_theme = route_core.inferred_theme;
                route_mouse_enabled = route_core.mouse_enabled;
                should_apply_initial_window_size = route_core.should_show_observed;
                route_font_changed_last_frame = route_core.font_changed_last_frame;
                (
                    route_core.renderer,
                    route_core.neovim_handler,
                    route_core.pending_initial_window_size,
                    route_core.cwd,
                )
            } else {
                let config = Config::init();
                let renderer = Rc::new(RefCell::new(Box::new(Renderer::new(
                    1.0,
                    config.clone(),
                    self.settings.clone(),
                ))));

                let runtime =
                    self.runtime.as_mut().expect("Neovim runtime has not been initialized");
                let neovim_handler = match runtime.launch(
                    route_id,
                    proxy.clone(),
                    desired_grid_size,
                    self.runtime_tracker.clone(),
                    self.settings.clone(),
                    &config,
                    cwd,
                    args.map_or(OpenMode::None, OpenMode::Args),
                ) {
                    Ok(handler) => handler,
                    Err(err) => {
                        let msg = format!("Failed to launch neovim runtime: {err:?}");
                        log::error!("{msg}");
                        let _ = proxy.send_event(EventPayload::all(UserEvent::NeovimLaunchError {
                            message: msg,
                        }));
                        return;
                    }
                };

                (renderer, neovim_handler, None, cwd.map(Path::to_path_buf))
            };

        window.set_ime_allowed(input_ime);

        let scale_factor = window.scale_factor();
        {
            let mut renderer_ref = renderer.borrow_mut();
            renderer_ref.sync_scale_factor();
            renderer_ref.handle_os_scale_factor_change(scale_factor);
        }

        let mut pending_initial_window_size = None;
        let mut initial_pixel_size: Option<PhysicalSize<u32>> = None;
        match desired_window_size.clone() {
            WindowSize::Maximized => {}
            WindowSize::Grid(_) | WindowSize::NeovimGrid => {
                pending_initial_window_size = Some(desired_window_size.clone());
            }
            WindowSize::Size(window_size) => {
                initial_pixel_size = Some(window_size);
            }
        };
        if pending_initial_window_size.is_none() {
            pending_initial_window_size = route_pending_initial_window_size;
        }
        if !maximized && let Some(size) = initial_pixel_size {
            tracy_zone!("request_inner_size");
            let _ = window.request_inner_size(size);
        }

        #[cfg(target_os = "macos")]
        if let Some(position) = host_window_position {
            window.set_outer_position(position);
        }

        // Check that window is visible in some monitor, and reposition it if not.
        if let Ok(previous_position) = window.outer_position()
            && let Some(current_monitor) = window.current_monitor()
        {
            let monitor_position = current_monitor.position();
            let monitor_size = current_monitor.size();
            let monitor_width = monitor_size.width as i32;
            let monitor_height = monitor_size.height as i32;

            let window_position = previous_position;

            let window_size = window.outer_size();
            let window_width = window_size.width as i32;
            let window_height = window_size.height as i32;

            if window_position.x + window_width < monitor_position.x
                || window_position.y + window_height < monitor_position.y
                || window_position.x > monitor_position.x + monitor_width
                || window_position.y > monitor_position.y + monitor_height
            {
                window.set_outer_position(monitor_position);
            };
        }
        let logged_size = initial_pixel_size.unwrap_or_default();
        log::info!("Showing window size: {logged_size:#?}, maximized: {maximized}");
        let is_wayland = match window.window_handle() {
            Ok(handle) => matches!(handle.as_raw(), RawWindowHandle::Wayland(_)),
            Err(err) => {
                log::warn!("Failed to read window handle: {err}");
                false
            }
        };
        // On Wayland we can show the window now, since internally it's only shown after the first rendering
        // On the other platforms the window is shown after rendering to avoid flickering
        if is_wayland {
            window.set_visible(true);
        }

        let cmd_line_settings = self.settings.get::<CmdLineSettings>();
        let srgb = cmd_line_settings.srgb;
        let vsync_enabled = cmd_line_settings.vsync;
        let skia_renderer: Rc<RefCell<Box<dyn SkiaRenderer>>> = Rc::new(RefCell::new(
            create_skia_renderer(&window_config, srgb, vsync_enabled, self.settings.clone()),
        ));

        // Create a separate binding for the mutable borrow
        let window = skia_renderer.borrow_mut().window();
        window.set_title(&route_title);

        #[cfg(target_os = "windows")]
        platform::set_initial_window_appearance(
            &window,
            corner_preference,
            &title_background_color,
            &title_text_color,
        );

        let saved_inner_size = window.inner_size();

        log::info!(
            "window created (scale_factor: {:.4}, font_dimensions: {:?})",
            scale_factor,
            renderer.borrow().grid_renderer.grid_scale
        );

        window.set_blur(window_blurred && opacity.min(normal_opacity) < 1.0);

        #[cfg(target_os = "windows")]
        platform::set_window_backdrop(&window, window_blurred);

        let geometry_before_fullscreen = host_geometry_before_fullscreen.unwrap_or_else(|| {
            let grid_size = route_last_synced_grid_size.or(desired_grid_size);
            WindowGeometry::new(&window, maximized, grid_size)
        });
        if fullscreen {
            let handle = window.current_monitor();
            window.set_fullscreen(Some(Fullscreen::Borderless(handle)));
        }

        #[cfg(target_os = "windows")]
        platform::set_title_colors(&window, &title_background_color, &title_text_color);

        let skia_renderer_ref: &dyn SkiaRenderer = &**skia_renderer.borrow();
        let vsync =
            VSync::new(vsync_enabled, skia_renderer_ref, proxy.clone(), self.settings.clone());

        // It's important that this is created before the window is resized, since it can change the padding and affect the size
        #[cfg(target_os = "macos")]
        let macos_feature = platform::create_window_feature(
            &window,
            self.settings.clone(),
            neovim_handler.clone(),
            &renderer,
            creating_initial_window,
            host_tab,
        );

        if creating_initial_window {
            self.ui_state = if should_apply_initial_window_size {
                UIState::FirstFrame
            } else {
                UIState::Initing
            };
        }

        let mouse_manager = MouseManager::new(self.settings.clone());
        let mut mouse_manager = mouse_manager;
        mouse_manager.enabled = route_mouse_enabled;
        let mut state = RouteState::new();
        state.saved_inner_size = saved_inner_size;
        state.geometry_before_fullscreen = Some(geometry_before_fullscreen);
        state.vsync = Some(vsync);
        state.inferred_theme = route_inferred_theme;
        state.font_changed_last_frame = route_font_changed_last_frame;
        let route = Route {
            route_id,
            window: RouteWindow {
                renderer,
                skia_renderer: skia_renderer.clone(),
                winit_window: window.clone(),
                neovim_handler,
                mouse_manager: Rc::new(RefCell::new(Box::new(mouse_manager))),
                #[cfg(target_os = "macos")]
                macos_feature: Some(Rc::new(RefCell::new(Box::new(macos_feature)))),
                title: route_title,
                #[cfg(target_os = "macos")]
                document: route_document,
                last_applied_window_size: saved_inner_size,
                last_synced_grid_size: route_last_synced_grid_size,
            },
            cwd: route_cwd,
            pending_initial_window_size,
            state,
            #[cfg(target_os = "macos")]
            launch_config: route_launch_config,
        };
        self.routes.insert(window.id(), route);
        #[cfg(target_os = "macos")]
        self.apply_document_state(window.id());
        self.apply_theme_for_window(window.id());
        set_active_route_handler(route_id);
        #[cfg(target_os = "macos")]
        {
            self.record_window_usage(window.id());
            self.set_macos_option_as_meta(window.id(), input_macos_option_key_is_meta);
            self.set_simple_fullscreen(window.id(), macos_simple_fullscreen);
        }

        if should_apply_initial_window_size {
            self.apply_pending_initial_window_size(window.id());
        }

        if !creating_initial_window {
            window.set_visible(true);
            #[cfg(target_os = "macos")]
            if let Some(feature) = self.macos_feature_for_window(window.id()) {
                feature.borrow().activate_and_focus();
            }
        }

        {
            tracy_zone!("request_redraw");
            window.request_redraw();
        }
    }

    pub fn handle_draw_commands(&mut self, window_id: WindowId, batch: Vec<DrawCommand>) {
        tracy_zone!("handle_draw_commands");
        let Some(route) = self.routes.get(&window_id) else {
            return;
        };

        let mut handle_draw_commands_result = {
            let mut renderer = route.window.renderer.borrow_mut();
            let result = renderer.handle_draw_commands(batch);
            #[cfg(target_os = "macos")]
            route.window.apply_draw_command_result(&renderer, &result);

            result
        };

        flush_startup_messages_if_ready(
            &mut handle_draw_commands_result,
            &route.window.neovim_handler,
        );

        if let Some(route) = self.routes.get_mut(&window_id) {
            route.state.font_changed_last_frame |= handle_draw_commands_result.font_changed;
        }

        if self.ui_state == UIState::Initing && handle_draw_commands_result.should_show {
            log::info!("Showing the Window");
            self.ui_state = UIState::FirstFrame;
        }

        if handle_draw_commands_result.should_show {
            self.apply_pending_initial_window_size(window_id);
        }
    }

    pub fn handle_draw_commands_for_route(&mut self, route_id: RouteId, batch: Vec<DrawCommand>) {
        if let Some(window_id) = self.window_id_for_route(route_id) {
            self.handle_draw_commands(window_id, batch);
            return;
        }

        let Some(route_core) = self.route_cores.get_mut(&route_id) else {
            return;
        };

        let mut handle_draw_commands_result = {
            let mut renderer = route_core.renderer.borrow_mut();
            renderer.handle_draw_commands(batch)
        };

        route_core.font_changed_last_frame |= handle_draw_commands_result.font_changed;
        flush_startup_messages_if_ready(
            &mut handle_draw_commands_result,
            &route_core.neovim_handler,
        );

        if handle_draw_commands_result.should_show {
            route_core.should_show_observed = true;
            if self.ui_state == UIState::Initing {
                log::info!("Route ready for initial window creation");
                self.pending_window_creation_route = Some(route_id);
                self.ui_state = UIState::WaitingForWindowCreate;
            }
        }
    }

    fn apply_pending_initial_window_size(&mut self, window_id: WindowId) {
        let pending = match self.routes.get(&window_id) {
            Some(route) => match &route.pending_initial_window_size {
                Some(value) => value.clone(),
                None => return,
            },
            None => return,
        };

        let window = match self.routes.get(&window_id) {
            Some(route) => route.window.winit_window.clone(),
            None => return,
        };

        match pending {
            WindowSize::Grid(grid_size) => {
                self.request_window_size_from_grid(window_id, grid_size);
            }
            WindowSize::NeovimGrid => {
                let grid_size = match self.routes.get(&window_id) {
                    Some(route) => {
                        let renderer = route.window.renderer.borrow();
                        renderer.get_grid_size()
                    }
                    None => return,
                };
                self.request_window_size_from_grid(window_id, grid_size);
            }
            WindowSize::Size(size) => {
                let _ = window.request_inner_size(size);
            }
            WindowSize::Maximized => {
                window.set_maximized(true);
            }
        }

        if let Some(route) = self.routes.get_mut(&window_id) {
            route.pending_initial_window_size = None;
        }
    }

    fn request_window_size_from_grid(&mut self, window_id: WindowId, grid_size: GridSize<u32>) {
        let window_size = self.get_window_size_from_grid(window_id, &grid_size);
        let window_size = PhysicalSize::new(window_size.width, window_size.height);
        let Some(route) = self.routes.get_mut(&window_id) else {
            return;
        };
        if let Some(geometry) = &mut route.state.geometry_before_fullscreen {
            geometry.pixel_size = window_size;
            geometry.grid_size = Some(grid_size);
        }
        let _ = route.window.winit_window.request_inner_size(window_size);
    }

    /// Stage a neovim-requested switch until `NeovimExited` for this route. The
    /// route may still be a `RouteCore` with no window. Keep its renderer and
    /// grid intact while waiting. A restart can fail to quit the old server.
    pub fn queue_session_transition(
        &mut self,
        route_id: RouteId,
        request_id: u64,
        transition: SessionTransition,
    ) {
        let grid_size = if let Some(window_id) = self.window_id_for_route(route_id) {
            match self.routes.get(&window_id) {
                Some(route) => route.window.renderer.borrow().get_grid_size(),
                None => return,
            }
        } else {
            let Some(route_core) = self.route_cores.get(&route_id) else {
                return;
            };
            route_core.renderer.borrow().get_grid_size()
        };

        self.pending_transition
            .insert(route_id, TransitionRequest { request_id, transition, grid_size });
    }

    /// Discard only the pending restart whose ID matches a probe response from
    /// the surviving old server. A later transition on the same route keeps its
    /// place in the queue.
    pub fn cancel_aborted_restart(&mut self, route_id: RouteId, request_id: u64) {
        self.pending_transition.cancel_aborted_restart(route_id, request_id);
    }

    /// Clear the old renderer after a replacement session attaches. A failed
    /// connection can still return to the previous server, whose redraw may
    /// contain only cells changed since the UI detached. Resetting the attr
    /// `last_synced_grid_size` makes the next window update resize a new server
    /// even when the dimensions are unchanged.
    fn prepare_route_for_transition(&mut self, route_id: RouteId) {
        if let Some(window_id) = self.window_id_for_route(route_id) {
            self.clear_renderer(window_id);
            if let Some(route) = self.routes.get_mut(&window_id) {
                route.window.last_synced_grid_size = None;
            }
        } else if let Some(route_core) = self.route_cores.get_mut(&route_id) {
            route_core.renderer.borrow_mut().clear();
            route_core.last_synced_grid_size = None;
        }
    }

    fn attach_neovim_route(
        &mut self,
        route_id: RouteId,
        grid_size: GridSize<u32>,
        target: SessionTarget<'_>,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> anyhow::Result<()> {
        let handler = self.neovim_handler_for_route(route_id).context("Missing neovim handler")?;
        let cwd = self.route_cwd(route_id);
        // A missing runtime cannot attach the replacement. Leave the old
        // renderer untouched until the exit handler removes this route.
        if self.runtime.is_none() {
            anyhow::bail!("Missing neovim runtime");
        }

        self.runtime.as_mut().expect("runtime checked above").replace_session(
            route_id,
            proxy.clone(),
            handler,
            grid_size,
            self.settings.clone(),
            target,
            cwd.as_deref(),
        )
    }

    fn route_cwd(&self, route_id: RouteId) -> Option<PathBuf> {
        if let Some(window_id) = self.window_id_for_route(route_id) {
            return self.routes.get(&window_id).and_then(|route| route.cwd.clone());
        }

        self.route_cores.get(&route_id).and_then(|route_core| route_core.cwd.clone())
    }

    /// Reattach to the previous server when a requested connection fails. Neovim
    /// closes the old RPC channel before checking the destination. The previous
    /// address is only a retry hint. Ordinary `:connect` keeps that server
    /// running, while `:connect!` may stop it. A request without a distinct
    /// previous address returns the initial connection error.
    fn retry_previous_server(
        &mut self,
        route_id: RouteId,
        request: &TransitionRequest,
        connect_error: anyhow::Error,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> anyhow::Result<()> {
        let Some((address, previous_address)) = request.transition.connect_retry_addresses() else {
            return Err(connect_error);
        };

        let fallback = SessionTransition::Connect {
            address: previous_address.to_owned(),
            previous_address: None,
        };

        let recovery = self.attach_neovim_route(
            route_id,
            request.grid_size,
            SessionTarget::Transition(&fallback),
            proxy,
        );

        if let Err(recovery_error) = recovery {
            return Err(connect_error.context(format!(
                "Could not reconnect to previous server {previous_address:?}: {recovery_error:#}"
            )));
        }

        // The previous server may send only incremental redraws on reattach.
        // Then we keep its last rendered frame so unchanged cells stay visible.
        let message = format!(
            "Could not connect to {address:?}: {connect_error:#}. \
             Reconnected to {previous_address:?}."
        );

        self.report_recovered_connect(
            route_id,
            message,
            "Could not connect. Reconnected to previous server.",
            proxy,
        );

        Ok(())
    }

    /// Start a blank embedded session after failed connect recovery. `:connect!`
    /// may stop the previous server before we check out the new address. This
    /// fallback keeps the route usable when the requested server and any known
    /// previous server cannot be reached. It cannot restore buffers from the
    /// server that exited. Restart does not take this path.
    fn start_fresh_session_after_connect(
        &mut self,
        route_id: RouteId,
        request: &TransitionRequest,
        connect_error: anyhow::Error,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> anyhow::Result<()> {
        if !matches!(request.transition, SessionTransition::Connect { .. }) {
            return Err(connect_error);
        }

        let recovery = self.attach_neovim_route(
            route_id,
            request.grid_size,
            SessionTarget::FreshEmbedded,
            proxy,
        );

        if let Err(recovery_error) = recovery {
            return Err(connect_error
                .context(format!("Could not start a new neovim session: {recovery_error:#}")));
        }

        // A new embedded process cannot use the old frame so we clear after
        // attachment succeeds before its redraws reach the renderer.
        self.prepare_route_for_transition(route_id);

        let address = request.transition.address();
        let message = format!(
            "Could not connect to {address:?}: {connect_error:#}. \
             Started a new local neovim session."
        );

        self.report_recovered_connect(
            route_id,
            message,
            "Could not connect. Started a new local session.",
            proxy,
        );

        Ok(())
    }

    fn report_recovered_connect(
        &self,
        route_id: RouteId,
        message: String,
        summary: &str,
        proxy: &EventLoopProxy<EventPayload>,
    ) {
        log::error!("{message}");
        if cfg!(target_os = "linux")
            && let Some(handler) = self.neovim_handler_for_route(route_id)
        {
            // The recovered session can show its own error. A separate OpenGL
            // window can crash the active renderer on Wayland.
            send_ui(ParallelCommand::ShowErrorStatus { message: summary.to_owned() }, &handler);
            return;
        }

        let notice = UserEvent::NeovimTransitionRecovered { message };
        let event = EventPayload::for_route(notice, route_id);
        let _ = proxy.send_event(event);
    }

    /// Consume the pending transition after the old session exits. A failed
    /// connect tries the previous server if its address is distinct. If that
    /// fails or no address is known, a new embedded session keeps the route
    /// usable. Restart only tries its requested server. The route is removed
    /// after every applicable recovery attempt fails.
    fn finish_pending_transition(
        &mut self,
        route_id: RouteId,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> Option<Result<(), TransitionFailure>> {
        let request = self.pending_transition.take(route_id)?;
        let result = self.attach_neovim_route(
            route_id,
            request.grid_size,
            SessionTarget::Transition(&request.transition),
            proxy,
        );

        // A failed attach may still recover the old screen. Reattaching to
        // the previous address may redraw only changed cells.
        if result.is_ok() && !request.transition.reuses_previous_address() {
            self.prepare_route_for_transition(route_id);
        }

        let result = result.or_else(|connect_error| {
            self.retry_previous_server(route_id, &request, connect_error, proxy)
        });

        let result = result.or_else(|connect_error| {
            self.start_fresh_session_after_connect(route_id, &request, connect_error, proxy)
        });

        Some(result.map_err(|cause| TransitionFailure { transition: request.transition, cause }))
    }

    /// Finish a switch for a route with a window, or hide and remove the window
    /// after the old session reports exit without a usable replacement.
    pub fn handle_neovim_exit(
        &mut self,
        window_id: WindowId,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> Option<TransitionFailure> {
        let transition = self
            .route_id_for_window(window_id)
            .and_then(|route_id| self.finish_pending_transition(route_id, proxy));

        let transition_error = match transition {
            Some(Ok(())) => return None,
            Some(Err(error)) => Some(error),
            None => None,
        };

        if let Some(route) = self.routes.remove(&window_id) {
            let window = route.window.winit_window.clone();
            window.set_visible(false);

            #[cfg(target_os = "macos")]
            {
                self.window_navigation.window_mru.retain(|id| *id != window_id);
                if self.window_navigation.focus_return_target == Some(window_id) {
                    self.window_navigation.focus_return_target = None;
                }
            }

            drop(route);
        }

        if self.routes.is_empty() {
            self.ui_state = UIState::Initing;
        }

        transition_error
    }

    /// Apply the session-exit decision even before a route has a window. Window
    /// routes use `handle_neovim_exit`. A still-pending `RouteCore` is kept on
    /// successful attachment or removed when no replacement exists.
    pub fn handle_neovim_exit_route(
        &mut self,
        route_id: RouteId,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> Option<TransitionFailure> {
        if let Some(window_id) = self.window_id_for_route(route_id) {
            let error = self.handle_neovim_exit(window_id, proxy);
            if self.window_id_for_route(route_id).is_none() {
                unregister_route_handler(route_id);
            }
            return error;
        }

        let transition_error = match self.finish_pending_transition(route_id, proxy) {
            Some(Ok(())) => return None,
            Some(Err(error)) => Some(error),
            None => None,
        };

        self.route_cores.remove(&route_id);
        unregister_route_handler(route_id);

        if self.pending_window_creation_route == Some(route_id) {
            self.pending_window_creation_route = None;
        }

        if self.routes.is_empty() && self.route_cores.is_empty() {
            self.ui_state = UIState::Initing;
        }

        transition_error
    }

    pub fn handle_window_config_changed(&mut self, config: WindowHotReloadConfigs) {
        match config {
            WindowHotReloadConfigs::TitleHidden(title_hidden) => {
                self.handle_config_title_hidden_changed(title_hidden);
            }
            WindowHotReloadConfigs::MouseCursorIcon(mouse_cursor_icon) => {
                self.handle_config_mouse_cursor_icon_changed(mouse_cursor_icon);
            }
            WindowHotReloadConfigs::Geometry(geometry) => {
                self.handle_config_geometry_changed(geometry);
            }
        }
    }

    pub fn handle_renderer_config_changed(&mut self, config: RendererHotReloadConfigs) {
        let Some(route) = self.focused_route_mut() else {
            return;
        };

        let mut renderer = route.window.renderer.borrow_mut();
        renderer.handle_config_changed(config);
        route.state.font_changed_last_frame = true;
    }

    fn handle_config_title_hidden_changed(&mut self, title_hidden: Option<bool>) {
        let title_hidden = title_hidden.unwrap_or(false);
        let mut cmd_line_settings = self.settings.get::<CmdLineSettings>();
        if cmd_line_settings.title_hidden == title_hidden {
            return;
        }

        cmd_line_settings.title_hidden = title_hidden;
        self.settings.set(&cmd_line_settings);

        #[cfg(target_os = "macos")]
        {
            let window_ids: Vec<WindowId> = self.routes.keys().copied().collect();
            for window_id in window_ids {
                if let Some(macos_feature) = self.macos_feature_for_window(window_id) {
                    macos_feature.borrow_mut().set_title_hidden(title_hidden);
                }
            }
        }
    }

    fn handle_config_mouse_cursor_icon_changed(&mut self, mouse_cursor_icon: MouseCursorIcon) {
        let mut cmd_line_settings = self.settings.get::<CmdLineSettings>();
        if cmd_line_settings.mouse_cursor_icon == mouse_cursor_icon {
            return;
        }

        cmd_line_settings.mouse_cursor_icon = mouse_cursor_icon.clone();
        self.settings.set(&cmd_line_settings);

        let cursor = Cursor::Icon(mouse_cursor_icon.parse());
        for route in self.routes.values() {
            route.window.winit_window.set_cursor(cursor.clone());
        }
    }

    fn handle_config_geometry_changed(&mut self, geometry: GeometryArgs) {
        let Some(previous_geometry) = self.update_shared_geometry(&geometry) else {
            return;
        };

        let window_ids: Vec<WindowId> = self.routes.keys().copied().collect();
        if Self::should_exit_maximized_state(&previous_geometry, &geometry) {
            self.set_windows_maximized(&window_ids, false);
        }

        match Self::geometry_target(geometry) {
            GeometryTarget::Maximized => self.set_windows_maximized(&window_ids, true),
            GeometryTarget::Size(size) => self.request_window_size_for(&window_ids, size),
            GeometryTarget::Grid(grid_size) => self.request_grid_size_for(&window_ids, grid_size),
            GeometryTarget::None => {}
        }
    }

    fn update_shared_geometry(&self, geometry: &GeometryArgs) -> Option<GeometryArgs> {
        let mut cmd_line_settings = self.settings.get::<CmdLineSettings>();
        if cmd_line_settings.geometry == *geometry {
            return None;
        }

        let previous_geometry = cmd_line_settings.geometry.clone();
        cmd_line_settings.geometry = geometry.clone();
        self.settings.set(&cmd_line_settings);

        Some(previous_geometry)
    }

    fn should_exit_maximized_state(
        previous_geometry: &GeometryArgs,
        geometry: &GeometryArgs,
    ) -> bool {
        !geometry.maximized
            && (previous_geometry.maximized
                || geometry.size.is_some()
                || matches!(geometry.grid, Some(Some(_))))
    }

    fn geometry_target(geometry: GeometryArgs) -> GeometryTarget {
        if geometry.maximized {
            return GeometryTarget::Maximized;
        }

        if let Some(size) = geometry.size {
            return GeometryTarget::Size(PhysicalSize::from(size));
        }

        let Some(Some(dimensions)) = geometry.grid else {
            return GeometryTarget::None;
        };

        GeometryTarget::Grid(clamped_grid_size(&GridSize::new(
            dimensions.width.try_into().unwrap(),
            dimensions.height.try_into().unwrap(),
        )))
    }

    fn set_windows_maximized(&self, window_ids: &[WindowId], maximized: bool) {
        for window_id in window_ids {
            if let Some(route) = self.routes.get(window_id) {
                route.window.winit_window.set_maximized(maximized);
            }
        }
    }

    fn request_window_size_for(&self, window_ids: &[WindowId], size: PhysicalSize<u32>) {
        for window_id in window_ids {
            if let Some(route) = self.routes.get(window_id) {
                let _ = route.window.winit_window.request_inner_size(size);
            }
        }
    }

    fn request_grid_size_for(&mut self, window_ids: &[WindowId], grid_size: GridSize<u32>) {
        for &window_id in window_ids {
            if let Some(route) = self.routes.get_mut(&window_id) {
                route.state.requested_columns = Some(grid_size.width);
                route.state.requested_lines = Some(grid_size.height);
            }
            self.update_window_size_from_grid(window_id);
        }
    }

    fn handle_progress_bar(&mut self, target: EventTarget, update: ProgressBarUpdate) {
        tracy_zone!("handle_progress_bar");
        if update.is_neovim_bufwrite() {
            return;
        }

        let window_ids = self.window_ids_for_target(target);
        for window_id in window_ids {
            if let Some(route) = self.routes.get(&window_id) {
                let mut renderer = route.window.renderer.borrow_mut();
                match update.percent {
                    Some(percent) if percent >= 100.0 => {
                        renderer.progress_bar.finish(update.id.as_deref());
                    }
                    Some(percent) => renderer.progress_bar.start(update.id.as_deref(), percent),
                    None => renderer.progress_bar.finish(update.id.as_deref()),
                }
            }
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    fn calculate_window_padding(&self, window_id: WindowId) -> WindowPadding {
        let window_settings = self.settings.get::<WindowSettings>();

        #[cfg(not(target_os = "macos"))]
        let (window_padding_top, window_padding_right, window_padding_left) = (
            window_settings.padding_top,
            window_settings.padding_right,
            window_settings.padding_left,
        );

        #[cfg(target_os = "macos")]
        let (window_padding_top, window_padding_right, window_padding_left) = {
            let mut padding_top = window_settings.padding_top;
            let mut padding_right = window_settings.padding_right;
            let mut padding_left = window_settings.padding_left;
            if let Some(macos_feature) = self.macos_feature_for_window(window_id) {
                let macos_feature = macos_feature.borrow();
                padding_top += macos_feature.extra_titlebar_height_in_pixels();
                padding_right += macos_feature.scrollbar_reserved_width_in_pixels();
                padding_left += macos_feature.scrollbar_left_reserved_width_in_pixels();
            }
            (padding_top, padding_right, padding_left)
        };

        WindowPadding {
            top: window_padding_top,
            left: window_padding_left,
            right: window_padding_right,
            bottom: window_settings.padding_bottom,
        }
    }

    pub fn get_focused_route(&self) -> Option<WindowId> {
        if let Some(id) = self.routes.iter().find_map(|(key, val)| {
            if (!val.window.winit_window.has_focus() && self.routes.len() == 1)
                || val.window.winit_window.has_focus()
            {
                Some(*key)
            } else {
                None
            }
        }) {
            return Some(id);
        }

        #[cfg(target_os = "macos")]
        {
            if let Some(id) = self
                .window_navigation
                .window_mru
                .iter()
                .copied()
                .find(|candidate| self.routes.contains_key(candidate))
            {
                return Some(id);
            }
        }

        self.routes.keys().next().copied()
    }

    pub fn window_id_for_route(&self, route_id: RouteId) -> Option<WindowId> {
        self.routes
            .iter()
            .find_map(|(window_id, route)| (route.route_id == route_id).then_some(*window_id))
    }

    pub fn route_id_for_window(&self, window_id: WindowId) -> Option<RouteId> {
        self.routes.get(&window_id).map(|route| route.route_id)
    }

    fn neovim_handler_for_route(&self, route_id: RouteId) -> Option<NeovimHandler> {
        self.window_id_for_route(route_id)
            .and_then(|window_id| {
                self.routes.get(&window_id).map(|route| route.window.neovim_handler.clone())
            })
            .or_else(|| {
                self.route_cores.get(&route_id).map(|route_core| route_core.neovim_handler.clone())
            })
    }

    fn resolve_target_window_id(&self, target: EventTarget) -> Option<WindowId> {
        match target {
            EventTarget::Focused | EventTarget::All => self.get_focused_route(),
            EventTarget::Route(route_id) => self.window_id_for_route(route_id),
            EventTarget::Window(window_id) => {
                self.routes.contains_key(&window_id).then_some(window_id)
            }
        }
    }

    fn window_ids_for_target(&self, target: EventTarget) -> Vec<WindowId> {
        match target {
            EventTarget::All => self.routes.keys().copied().collect(),
            EventTarget::Focused => self.get_focused_route().into_iter().collect(),
            EventTarget::Route(route_id) => {
                self.window_id_for_route(route_id).into_iter().collect()
            }
            EventTarget::Window(window_id) => {
                self.routes.contains_key(&window_id).then_some(window_id).into_iter().collect()
            }
        }
    }

    fn focused_route(&self) -> Option<&Route> {
        self.resolve_target_window_id(EventTarget::Focused).and_then(|id| self.routes.get(&id))
    }

    fn focused_route_mut(&mut self) -> Option<&mut Route> {
        let id = self.resolve_target_window_id(EventTarget::Focused)?;
        self.routes.get_mut(&id)
    }

    fn has_routes_for_target(&self, target: EventTarget) -> bool {
        self.resolve_target_window_id(target).is_some()
    }

    pub fn prepare_frame(&mut self, window_id: WindowId) -> ShouldRender {
        tracy_zone!("prepare_frame", 0);
        if !self.routes.contains_key(&window_id) {
            return ShouldRender::Wait;
        }

        let mut should_render = ShouldRender::Wait;

        let window_padding = self.calculate_window_padding(window_id);
        let padding_changed = self
            .routes
            .get(&window_id)
            .map(|route| route.state.window_padding != window_padding)
            .unwrap_or(false);

        // Don't render until the UI is fully entered and the window is shown
        if self.ui_state < UIState::FirstFrame {
            return ShouldRender::Wait;
        } else if self.ui_state == UIState::FirstFrame {
            should_render = ShouldRender::Immediately;
        }

        let is_minimized = self
            .routes
            .get(&window_id)
            .map(|route| route.window.winit_window.is_minimized() == Some(true))
            .unwrap_or(false);

        let resize_requested = self
            .routes
            .get(&window_id)
            .map(|route| {
                route.state.requested_columns.is_some() || route.state.requested_lines.is_some()
            })
            .unwrap_or(false);
        if resize_requested {
            // Resize requests (columns/lines) have priority over normal window sizing.
            // So, deal with them first and resize the window programmatically.
            // The new window size will then be processed in the following frame.
            self.update_window_size_from_grid(window_id);
        } else if !is_minimized {
            // NOTE: Only actually resize the grid when the window is not minimized
            // Some platforms return a zero size when that is the case, so we should not try to resize to that.
            let new_window_size = match self.routes.get(&window_id) {
                Some(route) => route.window.winit_window.inner_size(),
                None => return should_render,
            };

            let live_grid_size = self.routes.get(&window_id).map(|route| {
                let grid_scale = route.window.renderer.borrow().grid_renderer.grid_scale;
                self.get_grid_size_from_window(window_id, grid_scale, MIN_GRID_SIZE)
            });

            let mut needs_window_update = false;
            if let Some(route) = self.routes.get(&window_id)
                && (route.state.saved_inner_size != new_window_size
                    || route.state.font_changed_last_frame
                    || padding_changed
                    || route.window.last_applied_window_size != route.state.saved_inner_size
                    || live_grid_size != route.window.last_synced_grid_size)
            {
                needs_window_update = true;
            }

            if needs_window_update {
                if let Some(route) = self.routes.get_mut(&window_id) {
                    route.state.window_padding = window_padding;
                    route.state.saved_inner_size = new_window_size;
                    // Wayland sends no Resized event for sizes that we request ourselves
                    route.state.geometry_changed = true;
                }
                self.update_grid_size_from_window(window_id);
                if let Some(route) = self.routes.get_mut(&window_id) {
                    route.window.last_applied_window_size = route.state.saved_inner_size;
                }
                should_render = ShouldRender::Immediately;
            }

            self.update_geometry_before_fullscreen(window_id);
        }

        #[cfg(target_os = "macos")]
        // A flushed layout can acknowledge a resize without changing the desired
        // dimensions. Refresh frames independently of the resize-request cache.
        self.update_scrollbar_layout_from_window(window_id);

        self.update_ime_position(window_id, false);

        if let Some(route) = self.routes.get(&window_id) {
            let mut renderer = route.window.renderer.borrow_mut();
            should_render.update(renderer.prepare_frame());
        }

        if let Some(route) = self.routes.get_mut(&window_id)
            && route.state.font_changed_last_frame
        {
            let mut renderer = route.window.renderer.borrow_mut();
            renderer.prepare_lines(true);
            route.state.font_changed_last_frame = false;
        }

        should_render
    }

    /// The geometry to restore on the next start. A fullscreen window reports the size of the
    /// screen, so use what it had before that.
    pub fn geometry_to_remember(&self) -> Option<WindowGeometry> {
        let route = self.focused_route()?;
        if route.window.is_fullscreen() {
            return route.state.geometry_before_fullscreen;
        }
        let window = &route.window.winit_window;
        Some(WindowGeometry::new(window, window.is_maximized(), Some(self.get_grid_size())))
    }

    fn update_geometry_before_fullscreen(&mut self, window_id: WindowId) {
        let Some(route) = self.routes.get_mut(&window_id) else {
            return;
        };
        let window = &route.window.winit_window;
        if window.is_minimized() == Some(true)
            || !std::mem::take(&mut route.state.geometry_changed)
            || route.window.is_fullscreen()
        {
            return;
        }

        // Without a title bar, winit's is_maximized changes the window style on macOS, which
        // resizes the window and would bring us back here forever.
        let can_query_maximized = !cfg!(target_os = "macos") || window.is_decorated();
        let maximized = can_query_maximized && window.is_maximized();
        route.state.geometry_before_fullscreen =
            Some(WindowGeometry::new(window, maximized, route.window.last_synced_grid_size));
    }

    pub fn get_grid_size(&self) -> GridSize<u32> {
        let Some(route) = self.focused_route() else {
            return DEFAULT_GRID_SIZE;
        };
        let renderer = route.window.renderer.borrow();
        renderer.get_grid_size()
    }

    fn get_window_size_from_grid(
        &self,
        window_id: WindowId,
        grid_size: &GridSize<u32>,
    ) -> PixelSize<u32> {
        let window_padding = self.calculate_window_padding(window_id);

        let window_padding_size = PixelSize::new(
            window_padding.left + window_padding.right,
            window_padding.top + window_padding.bottom,
        );
        let round_or_ceil = |v: PixelSize<f32>| -> PixelSize<f32> {
            PixelSize::new(round_or_op(v.width, f32::ceil), round_or_op(v.height, f32::ceil))
        };

        let Some(route) = self.routes.get(&window_id) else {
            return PixelSize::new(0, 0);
        };
        let renderer = route.window.renderer.borrow();
        let window_size = round_or_ceil(*grid_size * renderer.grid_renderer.grid_scale)
            .try_cast()
            .unwrap_or_default()
            + window_padding_size;

        log::info!(
            "get_window_size_from_grid: Grid Size: {grid_size:?}, Window Size {window_size:?}"
        );
        window_size
    }

    fn update_window_size_from_grid(&mut self, window_id: WindowId) {
        let grid_size = {
            let Some(route) = self.routes.get_mut(&window_id) else {
                return;
            };
            clamped_grid_size(&GridSize::new(
                route.state.requested_columns.take().unwrap_or(
                    route.state.saved_grid_size.map_or(DEFAULT_GRID_SIZE.width, |v| v.width),
                ),
                route.state.requested_lines.take().unwrap_or(
                    route.state.saved_grid_size.map_or(DEFAULT_GRID_SIZE.height, |v| v.height),
                ),
            ))
        };
        let new_size = self.get_window_size_from_grid(window_id, &grid_size);
        let window = match self.routes.get(&window_id) {
            Some(route) => route.window.winit_window.clone(),
            None => return,
        };

        let new_size = winit::dpi::PhysicalSize { width: new_size.width, height: new_size.height };
        let _ = window.request_inner_size(new_size);

        if let Some(route) = self.routes.get(&window_id) {
            let mut skia_renderer = route.window.skia_renderer.borrow_mut();
            skia_renderer.resize();
        }

        // Read back the actual window size after the resize request. The OS may
        // constrain the window (e.g. to screen bounds), so the actual size can differ
        // from what was requested. When that happens, correct Neovim's grid size to
        // match the real window dimensions.
        let actual_size = window.inner_size();
        if actual_size != new_size {
            if let Some(route) = self.routes.get_mut(&window_id) {
                route.state.saved_inner_size = actual_size;
                route.window.last_synced_grid_size = None;
            }
            self.update_grid_size_from_window(window_id);
        }
    }

    fn get_grid_size_from_window(
        &self,
        window_id: WindowId,
        grid_scale: GridScale,
        min: GridSize<u32>,
    ) -> GridSize<u32> {
        let route = match self.routes.get(&window_id) {
            Some(route) => route,
            None => return min,
        };
        let window_padding = route.state.window_padding;
        let content_size =
            window_padding.content_size(self.content_pixel_size_from_window(window_id));

        let round_or_floor = |v: GridSize<f32>| -> GridSize<f32> {
            GridSize::new(round_or_op(v.width, f32::floor), round_or_op(v.height, f32::floor))
        };

        let grid_size = round_or_floor(content_size / grid_scale).try_cast().unwrap_or(min);

        grid_size.max(min)
    }

    fn get_grid_rect_from_window(
        &self,
        window_id: WindowId,
        grid_scale: GridScale,
        min: GridSize<u32>,
    ) -> GridRect<f32> {
        let size = self
            .get_grid_size_from_window(window_id, grid_scale, min)
            .try_cast()
            .unwrap_or_default();
        let pos = self
            .routes
            .get(&window_id)
            .map(|route| {
                PixelPos::new(route.state.window_padding.left, route.state.window_padding.top)
                    .cast()
                    / grid_scale
            })
            .unwrap_or_else(|| PixelPos::new(0, 0).cast() / grid_scale);
        GridRect::<f32>::from_origin_and_size(pos, size)
    }

    fn get_content_pixel_rect_from_window(&self, window_id: WindowId) -> PixelRect<f32> {
        let Some(route) = self.routes.get(&window_id) else {
            return PixelRect::new(PixelPos::new(0.0, 0.0), PixelPos::new(0.0, 0.0));
        };

        let window_padding = route.state.window_padding;
        let content_size =
            window_padding.content_size(self.content_pixel_size_from_window(window_id));

        let min = PixelPos::new(window_padding.left as f32, window_padding.top as f32);
        let max = PixelPos::new(
            (window_padding.left + content_size.width) as f32,
            (window_padding.top + content_size.height) as f32,
        );
        PixelRect::new(min, max)
    }

    fn content_pixel_size_from_window(&self, window_id: WindowId) -> PixelSize<u32> {
        let Some(route) = self.routes.get(&window_id) else {
            return PixelSize::new(0, 0);
        };

        #[cfg(target_os = "macos")]
        if let Some(content_size) = route
            .window
            .with_macos_feature(|feature| feature.content_view_size_in_pixels())
            .flatten()
        {
            return content_size;
        }

        PixelSize::new(route.state.saved_inner_size.width, route.state.saved_inner_size.height)
    }
    fn update_grid_size_from_window(&mut self, window_id: WindowId) {
        let (grid_scale, neovim_handler, last_synced, saved_inner_size) =
            match self.routes.get(&window_id) {
                Some(route) => {
                    let renderer = route.window.renderer.borrow();
                    (
                        renderer.grid_renderer.grid_scale,
                        route.window.neovim_handler.clone(),
                        route.window.last_synced_grid_size,
                        route.state.saved_inner_size,
                    )
                }
                None => return,
            };

        let grid_size = self.get_grid_size_from_window(window_id, grid_scale, MIN_GRID_SIZE);

        #[cfg(target_os = "macos")]
        self.update_scrollbar_layout_from_window(window_id);

        if last_synced.as_ref() == Some(&grid_size) {
            trace!("Grid matched route size, skip update.");
            return;
        }

        if let Some(route) = self.routes.get_mut(&window_id) {
            route.state.saved_grid_size = Some(grid_size);
        }

        log::info!(
            "Resizing grid based on window size. Grid Size: {:?}, Window Size {:?}",
            grid_size,
            saved_inner_size
        );

        send_ui(
            ParallelCommand::Resize {
                width: grid_size.width.into(),
                height: grid_size.height.into(),
            },
            &neovim_handler,
        );

        if let Some(route_mut) = self.routes.get_mut(&window_id) {
            route_mut.window.last_synced_grid_size = Some(grid_size);
        }
    }

    fn update_ime_position(&mut self, window_id: WindowId, force: bool) {
        let (window, grid_scale, position, current_area) = {
            let route = match self.routes.get(&window_id) {
                Some(route) => route,
                None => return,
            };
            if !route.state.ime_enabled {
                return;
            }
            let window = route.window.winit_window.clone();
            let renderer = route.window.renderer.borrow();
            let grid_scale = renderer.grid_renderer.grid_scale;
            let position = renderer.get_cursor_destination();
            let position = match position.try_cast::<u32>() {
                Some(position) => position,
                None => return,
            };
            let position = dpi::PhysicalPosition { x: position.x, y: position.y };
            (window, grid_scale, position, route.state.ime_area)
        };
        let font_dimensions = GridSize::new(1.0, 1.0) * grid_scale;
        // NOTE: some compositors don't like excluding too much and try to render popup at the
        // bottom right corner of the provided area, so exclude just the full-width char to not
        // obscure the cursor and not render popup at the end of the window.
        let width = (font_dimensions.width * 2.0).ceil() as u32;
        let height = font_dimensions.height.ceil() as u32;
        let size = dpi::PhysicalSize::new(width, height);
        let area = (position, size);
        if force || current_area != area {
            if let Some(route) = self.routes.get_mut(&window_id) {
                route.state.ime_area = (position, size);
            }
            window.set_ime_cursor_area(position, size);
        }
    }

    fn handle_scale_factor_update(&mut self, window_id: WindowId, scale_factor: f64) {
        if let Some(route) = self.routes.get_mut(&window_id) {
            route.state.font_changed_last_frame = true;
        }

        let Some(route) = self.routes.get(&window_id) else {
            return;
        };
        let mut renderer = route.window.renderer.borrow_mut();
        let mut skia_renderer = route.window.skia_renderer.borrow_mut();
        #[cfg(target_os = "macos")]
        if let Some(feature) = self.macos_feature_for_window(window_id) {
            feature.borrow_mut().handle_scale_factor_update(scale_factor);
        }
        renderer.handle_os_scale_factor_change(scale_factor);
        skia_renderer.resize();
    }
}

#[cfg(test)]
mod transition_tests {
    use super::PendingTransitions;
    use super::TransitionRequest;
    use crate::bridge::RestartDetails;
    use crate::bridge::SessionTransition;
    use crate::units::GridSize;
    use crate::window::RouteId;

    fn request(request_id: u64, transition: SessionTransition) -> TransitionRequest {
        TransitionRequest { request_id, transition, grid_size: GridSize::new(80, 24) }
    }

    #[test]
    fn aborted_restart_cannot_run_on_a_later_disconnect() {
        let route = RouteId::next();
        let other_route = RouteId::next();
        let mut pending = PendingTransitions::default();
        let restart = SessionTransition::Restart(RestartDetails {
            listen_addr: "/tmp/restart.sock".to_owned(),
            channel_config: None,
        });
        pending.insert(route, request(1, restart));
        pending.insert(
            other_route,
            request(
                2,
                SessionTransition::Connect {
                    address: "/tmp/next.sock".to_owned(),
                    previous_address: None,
                },
            ),
        );

        pending.cancel_aborted_restart(route, 2);
        assert!(pending.0.contains_key(&route), "another request cannot cancel this restart");
        pending.cancel_aborted_restart(route, 1);
        assert!(pending.take(route).is_none());

        pending.cancel_aborted_restart(other_route, 2);
        assert!(pending.take(other_route).is_some(), "connect is never canceled as a restart");
    }
}
