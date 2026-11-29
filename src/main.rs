#![windows_subsystem = "windows"]

mod audio;
mod capture;
mod devices;
#[cfg(feature = "gpu-decode")]
mod dx12_interop;
#[cfg(feature = "gpu-decode")]
mod gpu_decode;
#[cfg(feature = "gpu-decode")]
mod gpu_monitor;
#[cfg(feature = "gpu-decode")]
mod nvdec;
mod gpu_priority;
mod hotkeys;
mod jpeg_quant;
mod latency;
mod logger;
mod mmcss;
mod monitor_sleep;
mod render;
mod presentation;
#[cfg(feature = "gpu-decode")]
mod frame_storage;
mod rtx_vsr;
mod settings;
mod triple_buffer;
mod twinkle_tray;
mod ui;
#[cfg(windows)]
mod window_icon;

use std::sync::Arc;
use std::time::{Duration, Instant};

use audio::AudioPassthrough;
use capture::{CaptureConfig, CaptureSource, CaptureStats, CaptureThread, PixelFormat};
use devices::AudioDevice;
use render::Renderer;
use settings::{get_capture_config, Settings};
use tracing::{error, info, warn};
use ui::{OverlayInfo, UiFrame, UiState};
use windows::core::HSTRING;
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowAttributes};

const WINDOW_TITLE: &str = "TackleCast";
const INITIAL_WIDTH: u32 = 1280;
const INITIAL_HEIGHT: u32 = 720;
const APP_ID: &str = "tacklecast.tacklecast.v1";

/// How often the event loop wakes when no frames are arriving, to poll the
/// stats/error channels and run the cursor-idle and render-summary timers.
/// Frames drive redraws through `AppEvent::FrameReady` and don't wait for this.
const HOUSEKEEPING_TICK: Duration = Duration::from_millis(100);

/// A capture counts as live while frames have arrived this recently. Used to
/// decide whether to hold the display awake.
const CAPTURE_LIVE_TIMEOUT: Duration = Duration::from_secs(2);

/// How often a lost or failed capture is retried.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(3);

/// How long a hotkey's confirmation stays on screen.
const TOAST_DURATION: Duration = Duration::from_millis(1500);

/// Events sent from background threads to the winit event loop.
#[derive(Debug, Clone)]
pub enum AppEvent {
    /// The capture thread has published a new frame to the triple buffer.
    FrameReady,
}

#[derive(Clone, Copy, Debug)]
enum TestPatternMode {
    Alternate,
    Nv12,
    Nv16,
    Yuvj422p,
}

#[derive(Debug)]
struct CliArgs {
    test_mode: bool,
    test_pattern: TestPatternMode,
}

impl CliArgs {
    fn parse() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let has_flag = |name: &str| args.iter().any(|arg| arg.eq_ignore_ascii_case(name));

        let test_pattern = if has_flag("--test-nv12") {
            TestPatternMode::Nv12
        } else if has_flag("--test-nv16") || has_flag("--test-yuy2") {
            TestPatternMode::Nv16
        } else if has_flag("--test-yuvj422p") || has_flag("--test-mjpeg") {
            TestPatternMode::Yuvj422p
        } else {
            TestPatternMode::Alternate
        };

        let test_mode = has_flag("--test")
            || has_flag("--test-alt")
            || has_flag("--test-nv12")
            || has_flag("--test-nv16")
            || has_flag("--test-yuy2")
            || has_flag("--test-yuvj422p")
            || has_flag("--test-mjpeg");

        Self {
            test_mode,
            test_pattern,
        }
    }
}

fn main() {
    if let Err(error) = logger::init_logging() {
        eprintln!("failed to initialize logging: {error}");
    }
    if let Err(error) = ffmpeg_next::init() {
        eprintln!("failed to initialize ffmpeg: {error}");
    }

    info!("====== TackleCast starting ======");
    info!("platform: {}", std::env::consts::OS);
    info!("version: {}", env!("CARGO_PKG_VERSION"));
    info!(
        "build: {}",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID)) };

    let settings = Settings::load();
    info!("loaded settings from {}", settings::settings_path().display());
    let video_devices = devices::enumerate_video_devices();
    let audio_inputs = devices::enumerate_audio_inputs();
    let audio_outputs = devices::enumerate_audio_outputs();
    info!("video devices: {:?}", video_devices);
    info!("audio inputs: {:?}", audio_inputs);
    info!("audio outputs: {:?}", audio_outputs);

    // The event loop thread acquires, renders and presents every frame.
    let _mmcss = mmcss::MmcssRegistration::register("Games");

    let event_loop = EventLoop::<AppEvent>::with_user_event()
        .build()
        .expect("failed to create event loop");
    let event_proxy = event_loop.create_proxy();
    let cli = CliArgs::parse();
    let mut app = App::new(
        settings,
        cli.test_mode,
        cli.test_pattern,
        video_devices,
        audio_inputs,
        audio_outputs,
        event_proxy,
    );
    event_loop.run_app(&mut app).expect("event loop error");
}

struct App {
    settings: Settings,
    test_mode: bool,
    test_pattern: TestPatternMode,
    video_devices: Vec<String>,
    audio_inputs: Vec<AudioDevice>,
    audio_outputs: Vec<AudioDevice>,
    event_proxy: EventLoopProxy<AppEvent>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    ui: Option<UiState>,
    capture: Option<CaptureThread>,
    audio: AudioPassthrough,
    latest_stats: Option<CaptureStats>,
    latest_error: Option<String>,
    is_fullscreen: bool,
    is_minimized: bool,
    is_sleep_suppressed: bool,
    is_cursor_visible: bool,
    render_frame_counter: u64,
    render_frames_uploaded: u64,
    last_render_summary: Instant,
    last_cursor_moved: Instant,
    last_frame_at: Option<Instant>,
    toast: Option<(String, Instant)>,
    /// When the current capture was started, for pacing reconnects.
    capture_started_at: Instant,
    /// The current capture is the test pattern because no device was found.
    capture_device_missing: bool,
    /// The current capture was restarted automatically after a failure.
    auto_reconnecting: bool,
    /// GPU priority was re-applied once capture (and CUDA) was running.
    gpu_priority_confirmed: bool,
    /// Exit has begun: capture was stopped on purpose, so don't reconnect.
    exiting: bool,
    monitor_sleeper: monitor_sleep::MonitorSleeper,
    monitor_sleep_timer: monitor_sleep::SleepTimer,
    monitor_sleep_status: String,
    /// The method the currently darkened monitors were darkened with.
    monitor_sleep_method: settings::SleepMethod,
    #[cfg(feature = "gpu-decode")]
    gpu_monitor: Option<gpu_monitor::GpuMonitor>,
}

impl App {
    fn new(
        settings: Settings,
        test_mode: bool,
        test_pattern: TestPatternMode,
        video_devices: Vec<String>,
        audio_inputs: Vec<AudioDevice>,
        audio_outputs: Vec<AudioDevice>,
        event_proxy: EventLoopProxy<AppEvent>,
    ) -> Self {
        Self {
            settings,
            test_mode,
            test_pattern,
            video_devices,
            audio_inputs,
            audio_outputs,
            event_proxy,
            window: None,
            renderer: None,
            ui: None,
            capture: None,
            audio: AudioPassthrough::new(),
            latest_stats: None,
            latest_error: None,
            is_fullscreen: false,
            is_minimized: false,
            is_sleep_suppressed: false,
            is_cursor_visible: true,
            render_frame_counter: 0,
            render_frames_uploaded: 0,
            last_render_summary: Instant::now(),
            last_cursor_moved: Instant::now(),
            last_frame_at: None,
            toast: None,
            capture_started_at: Instant::now(),
            capture_device_missing: false,
            auto_reconnecting: false,
            gpu_priority_confirmed: false,
            exiting: false,
            monitor_sleeper: monitor_sleep::MonitorSleeper::new(
                settings::settings_path().with_file_name("tacklecast_monitor_restore.json"),
            ),
            monitor_sleep_timer: monitor_sleep::SleepTimer::default(),
            monitor_sleep_status: String::new(),
            monitor_sleep_method: settings::SleepMethod::default(),
            #[cfg(feature = "gpu-decode")]
            gpu_monitor: gpu_monitor::GpuMonitor::try_new(),
        }
    }

    fn create_window(event_loop: &ActiveEventLoop) -> Window {
        let window = event_loop.create_window(
            WindowAttributes::default()
                .with_title(WINDOW_TITLE)
                .with_resizable(true)
                .with_inner_size(PhysicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT))
                .with_visible(false),
        ).expect("failed to create window");
        #[cfg(windows)]
        window_icon::apply(&window, APP_ID);
        // Let Explorer see the window only after both icons and shell metadata exist.
        window.set_visible(true);
        window
    }

    /// Recomputes whether the display should be held awake and pushes the
    /// result to Windows via ES_DISPLAY_REQUIRED.
    ///
    /// The predicate is "frames are still arriving and the window is visible".
    /// Deliberately not focus-based: watching a console on a second monitor
    /// while working in another window is the normal case for this app, and
    /// the screen shouldn't sleep underneath it. Frames stopping — capture card
    /// unplugged, console powered off — does let the display sleep again.
    ///
    /// Cheap to call often; it early-returns unless the answer changed.
    fn update_sleep_suppression(&mut self) {
        let should_suppress = self.capture_is_live() && !self.is_minimized;

        if should_suppress == self.is_sleep_suppressed {
            return;
        }

        info!(should_suppress, "updating display sleep suppression");
        self.is_sleep_suppressed = should_suppress;
        let flags = if should_suppress {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            SetThreadExecutionState(flags);
        }
    }

    fn capture_is_live(&self) -> bool {
        self.last_frame_at
            .is_some_and(|at| at.elapsed() < CAPTURE_LIVE_TIMEOUT)
    }

    fn set_cursor_visible(&mut self, visible: bool) {
        if visible == self.is_cursor_visible {
            return;
        }
        if let Some(window) = &self.window {
            info!(visible, "updating cursor visibility");
            self.is_cursor_visible = visible;
            window.set_cursor_visible(visible);
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let window = Arc::new(Self::create_window(event_loop));
        let effective = self.settings.effective();
        let renderer = match pollster::block_on(Renderer::new(
            window.clone(),
            effective.scaling_filter,
            effective.request_super_resolution,
            effective.presentation_mode,
            effective.image_adjustments,
        )) {
            Ok(renderer) => renderer,
            Err(error) => {
                error!("renderer initialization failed: {error}");
                event_loop.exit();
                return;
            }
        };

        let ui = UiState::new(&window, renderer.max_texture_side());

        self.renderer = Some(renderer);
        self.ui = Some(ui);
        self.window = Some(window);
        if self.settings.high_gpu_priority {
            gpu_priority::apply(gpu_priority::GpuPriority::High);
        }
        if self.settings.launch_fullscreen && !self.is_fullscreen {
            self.toggle_fullscreen();
        }

        self.start_capture();
        self.start_audio();

        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = &self.window else {
            return;
        };

        if window.id() != window_id {
            return;
        }

        if let WindowEvent::KeyboardInput { event, .. } = &event {
            // A hotkey being rebound in the menu takes the next key press.
            if event.state == ElementState::Pressed
                && self.ui.as_ref().is_some_and(UiState::is_capturing_hotkey)
            {
                let key_name = match &event.logical_key {
                    Key::Named(NamedKey::Escape) => None,
                    _ => hotkeys::key_name(event.physical_key),
                };
                if key_name.is_some() || event.logical_key == Key::Named(NamedKey::Escape) {
                    if let Some(ui) = &mut self.ui {
                        ui.finish_hotkey_capture(key_name);
                    }
                    window.request_redraw();
                    return;
                }
            }
            if event.state == ElementState::Pressed && !event.repeat {
                let menu_open = self.ui.as_ref().is_some_and(UiState::is_menu_open);
                if !menu_open {
                    if let Some(action) = hotkeys::action_for(&self.settings.hotkeys, event.physical_key) {
                        self.run_hotkey(action);
                        return;
                    }
                }
                match &event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        if let Some(ui) = &mut self.ui {
                            if ui.is_menu_open() {
                                if let Some(settings) = ui.close_menu_and_apply() {
                                    self.apply_settings(settings);
                                }
                            } else {
                                ui.open_menu(&self.settings);
                            }
                        }
                        if self.ui.as_ref().is_some_and(|ui| ui.is_menu_open()) {
                            self.set_cursor_visible(true);
                        }
                        // Frames normally drive redraws; without this the menu
                        // never appears while no video is arriving (no device,
                        // capture error, console off).
                        if let Some(window) = &self.window {
                            window.request_redraw();
                        }

                        return;
                    }
                    Key::Named(NamedKey::F11) => {
                        self.toggle_fullscreen();
                        return;
                    }
                    _ => {}
                }
            }
        }

        // Forward every event, not just while the menu is open: egui also
        // tracks DPI, surface size, modifiers, and pointer position from these,
        // and goes stale (wrong scale factor after a monitor change, unknown
        // pointer position) if it only sees them some of the time.
        if let Some(ui) = &mut self.ui {
            let repaint = ui.on_window_event(window, &event);
            // While video is live the next frame repaints the UI anyway; an
            // extra redraw per mouse event would only compete with it.
            if repaint && (ui.is_menu_open() || !self.capture_is_live()) {
                window.request_redraw();
            }
        }

        match event {
            WindowEvent::CloseRequested => {
                if let Some(settings) = self.ui.as_mut().and_then(UiState::close_menu_and_apply) {
                    self.settings = settings;
                }
                self.exiting = true;
                if let Some(capture) = &mut self.capture {
                    capture.stop();
                }
                self.audio.stop();
                self.monitor_sleeper.shutdown();
                if let Err(error) = self.settings.save() {
                    error!("failed to save settings on exit: {error}");
                }
                event_loop.exit();
            }
            WindowEvent::CursorMoved { .. } => {
                self.last_cursor_moved = Instant::now();
                self.set_cursor_visible(true);
            }
            WindowEvent::Resized(size) => {
                self.is_minimized = size.width == 0 || size.height == 0;
                if let Some(renderer) = &mut self.renderer {
                    renderer.resize(size);
                }
                if !self.is_minimized {
                    window.request_redraw();
                }
                self.update_sleep_suppression();
            }
            WindowEvent::Occluded(occluded) => {
                self.is_minimized = occluded;
                if !self.is_minimized {
                    window.request_redraw();
                }
                self.update_sleep_suppression();
            }
            WindowEvent::RedrawRequested => {
                if self.is_minimized {
                    return;
                }
                let overlay = self.overlay_info();
                if let (Some(renderer), Some(ui)) = (&mut self.renderer, &mut self.ui) {
                    let super_resolution_status = renderer.super_resolution_status().to_owned();
                    let artifact_reduction_status = renderer.artifact_reduction_status().to_owned();
                    let monitor_sleep_status = self.monitor_sleep_status.clone();
                    let prepared_ui = ui.prepare(
                        window,
                        UiFrame {
                            overlay: &overlay,
                            settings: &self.settings,
                            video_devices: &self.video_devices,
                            audio_inputs: &self.audio_inputs,
                            audio_outputs: &self.audio_outputs,
                            is_fullscreen: self.is_fullscreen,
                            super_resolution_status: &super_resolution_status,
                            artifact_reduction_status: &artifact_reduction_status,
                            monitor_sleep_status: &monitor_sleep_status,
                        },
                    );
                    let toggle_fullscreen = prepared_ui.output.toggle_fullscreen;
                    let exit_requested = prepared_ui.output.exit_requested;
                    let apply_settings = prepared_ui.output.apply_settings.clone();
                    if let Some(adjustments) = prepared_ui.output.image_preview {
                        renderer.set_image_adjustments(adjustments);
                    }
                    match renderer.render(Some(prepared_ui), self.capture.as_mut()) {
                        Ok(true) => {
                            self.latest_error = None;
                            self.render_frames_uploaded += 1;
                            self.last_frame_at = Some(Instant::now());
                        }
                        Ok(false) => {}
                        Err(error) => error!("render error: {error}"),
                    }
                    self.render_frame_counter += 1;
                    if toggle_fullscreen {
                        self.toggle_fullscreen();
                    }
                    if exit_requested {
                        // Keep the menu's choices, but don't restart capture or
                        // audio with them on the way out.
                        if let Some(settings) = apply_settings {
                            self.settings = settings;
                        }
                        self.exiting = true;
                        if let Some(capture) = &mut self.capture {
                            capture.stop();
                        }
                        self.audio.stop();
                        self.monitor_sleeper.shutdown();
                        if let Err(error) = self.settings.save() {
                            error!("failed to save settings on exit: {error}");
                        }
                        event_loop.exit();
                    } else if let Some(settings) = apply_settings {
                        self.apply_settings(settings);
                    }
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::FrameReady => {
                // Skip frame processing entirely when the window isn't visible.
                // Without a render pass to drain them, queued write_texture calls
                // accumulate in GPU memory indefinitely (display off, minimized, etc).
                if self.is_minimized {
                    // Still drain the triple buffer so it doesn't hold stale frames
                    if let Some(capture) = &mut self.capture {
                        let _ = capture.latest_frame();
                    }
                    return;
                }

                // Coalesced redraws choose their capture frame after the display wait.
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Frames arrive as user events, so the loop no longer spins. It still
        // needs a slow tick, though: the channels below and the timers further
        // down are only serviced here, and without a wakeup they'd stall
        // whenever frames stop — leaving a capture error unreported and the
        // overlay frozen on stale numbers.
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + HOUSEKEEPING_TICK));

        if let Some(renderer) = &self.renderer { renderer.poll_gpu(); }

        // Poll non-frame channels (stats, errors, negotiation).
        // These are low-frequency and don't need event-driven wakeup.
        let mut status_changed = false;
        if let Some(capture) = &mut self.capture {
            if let Some(stats) = capture.latest_stats() {
                if self.latest_stats.is_none() && self.auto_reconnecting {
                    info!("capture reconnected");
                }
                self.latest_stats = Some(stats);
            }

            if let Some(error_message) = capture.latest_error() {
                self.latest_error = Some(error_message.clone());
                warn!("capture error: {error_message}");
                status_changed = true;
            }

            // If the capture thread fell back to a different resolution/fps,
            // update settings to reflect what's actually running.
            if let Some(negotiated) = capture.latest_negotiated() {
                info!(
                    "updating settings to match negotiated capture: {}x{} @ {}fps",
                    negotiated.width, negotiated.height, negotiated.fps
                );
                if self.auto_reconnecting {
                    // A device coming back may briefly accept only a lower
                    // mode; don't let an automatic retry rewrite the user's
                    // chosen resolution and frame rate.
                    info!("not saving a fallback mode negotiated during an automatic reconnect");
                } else {
                    self.settings.apply_negotiated(
                        negotiated.width,
                        negotiated.height,
                        negotiated.fps,
                    );
                    if let Err(error) = self.settings.save() {
                        error!("failed to save negotiated settings: {error}");
                    }
                }
            }
        }

        // Periodic render summary (every 30s)
        let render_elapsed = self.last_render_summary.elapsed();
        if render_elapsed >= std::time::Duration::from_secs(30) {
            let render_fps = self.render_frame_counter as f64 / render_elapsed.as_secs_f64();
            let upload_fps = self.render_frames_uploaded as f64 / render_elapsed.as_secs_f64();

            #[cfg(feature = "gpu-decode")]
            let gpu_info = self.gpu_monitor.as_ref().map(|m| format!(", {}", m.snapshot()));
            #[cfg(not(feature = "gpu-decode"))]
            let gpu_info: Option<String> = None;

            info!(
                "render summary: {:.1} rendered fps, {:.1} uploaded fps, decode fps={:.1}{}",
                render_fps,
                upload_fps,
                self.latest_stats.map(|s| s.fps).unwrap_or(0.0),
                gpu_info.as_deref().unwrap_or(""),
            );
            self.render_frame_counter = 0;
            self.render_frames_uploaded = 0;
            self.last_render_summary = Instant::now();
        }

        // Hide cursor after 3s of inactivity if the ui menu is closed
        let cursor_idle_elapsed = self.last_cursor_moved.elapsed();
        if self.is_cursor_visible
            && cursor_idle_elapsed >= Duration::from_secs(3)
            && self.ui.as_ref().is_none_or(|ui| !ui.is_menu_open())
        {
            self.set_cursor_visible(false);
        }

        // Let the display sleep again once frames have stopped arriving.
        self.update_sleep_suppression();

        self.update_monitor_sleep();
        self.recover_capture();
        if self.settings.high_gpu_priority && !self.gpu_priority_confirmed && self.capture_is_live() {
            // nvJPEG's CUDA context exists now; make sure the class held.
            gpu_priority::apply(gpu_priority::GpuPriority::High);
            self.gpu_priority_confirmed = true;
        }

        // Clear an expired hotkey confirmation even if no frames are arriving.
        if self.toast.as_ref().is_some_and(|(_, at)| at.elapsed() >= TOAST_DURATION) {
            self.toast = None;
            status_changed = true;
        }

        // Without incoming frames nothing else redraws, so a capture error
        // would otherwise never reach the overlay.
        if status_changed && !self.is_minimized {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }
}

impl App {
    fn apply_settings(&mut self, new_settings: Settings) {
        let old_settings = self.settings.clone();
        self.settings = new_settings;

        if let Err(error) = self.settings.save() {
            error!("failed to save settings: {error}");
        }

        let video_changed = old_settings.video_device != self.settings.video_device
            || old_settings.resolution != self.settings.resolution
            || old_settings.fps_mode != self.settings.fps_mode
            || old_settings.custom_fps != self.settings.custom_fps;

        let audio_device_changed = old_settings.video_device != self.settings.video_device
            || old_settings.audio_input != self.settings.audio_input
            || old_settings.audio_output != self.settings.audio_output;

        // Renderer-facing values come from the effective settings, so Ultra
        // Low Latency overrides apply and lift cleanly.
        let old_effective = old_settings.effective();
        let effective = self.settings.effective();
        let scaling_changed = old_effective.scaling_filter != effective.scaling_filter;

        if video_changed {
            if let Some(capture) = &mut self.capture {
                capture.stop();
            }
            self.start_capture();
        }

        if audio_device_changed {
            self.audio.stop();
            self.start_audio();
        } else if (old_settings.volume - self.settings.volume).abs() > f64::EPSILON {
            self.audio.set_volume(self.settings.volume);
        }

        if old_effective.request_super_resolution != effective.request_super_resolution {
            if let Some(renderer) = &mut self.renderer {
                renderer.set_super_resolution(effective.request_super_resolution);
            }
        }

        if old_effective.presentation_mode != effective.presentation_mode {
            if let Some(renderer) = &mut self.renderer {
                renderer.set_presentation_mode(effective.presentation_mode);
            }
        }

        if let Some(renderer) = &mut self.renderer {
            renderer.set_image_adjustments(effective.image_adjustments);
        }

        if old_settings.high_gpu_priority != self.settings.high_gpu_priority {
            gpu_priority::apply(if self.settings.high_gpu_priority {
                gpu_priority::GpuPriority::High
            } else {
                gpu_priority::GpuPriority::Normal
            });
        }

        if scaling_changed {
            if let Some(renderer) = &mut self.renderer {
                renderer.set_scale_filter(effective.scaling_filter);
            }
        }
    }

    /// Sleeps or wakes the other monitors per the settings and window state.
    /// Called on every housekeeping tick.
    fn update_monitor_sleep(&mut self) {
        let config = self.settings.monitor_sleep;
        // Switching method while monitors are darkened: restore, then re-arm.
        if config.method != self.monitor_sleep_method {
            self.monitor_sleep_method = config.method;
            if self.monitor_sleep_timer.reset() {
                self.monitor_sleeper.wake_all();
            }
        }
        let wanted = config.enabled && !self.is_minimized && (self.is_fullscreen || !config.fullscreen_only);
        let own_monitor = self.window.as_ref().and_then(|window| window.current_monitor()).map(|m| monitor_id(&m));
        match self.monitor_sleep_timer.update(
            Instant::now(),
            wanted,
            own_monitor.as_ref().map(|m| m.handle),
            config.delay(),
        ) {
            monitor_sleep::SleepAction::None => {}
            monitor_sleep::SleepAction::WakeAll => self.monitor_sleeper.wake_all(),
            monitor_sleep::SleepAction::SleepOthers(own) => {
                let others: Vec<_> = self
                    .window
                    .iter()
                    .flat_map(|window| window.available_monitors())
                    .map(|m| monitor_id(&m))
                    .filter(|m| m.handle != own)
                    .collect();
                if others.is_empty() {
                    self.monitor_sleep_status = "No other monitors connected".to_owned();
                } else {
                    info!("darkening {} other monitor(s) ({:?})", others.len(), config.method);
                    self.monitor_sleeper.sleep(others, config.method, config.close_twinkle_tray);
                }
            }
        }
        if !config.enabled {
            self.monitor_sleep_status.clear();
        } else if let Some(status) = self.monitor_sleeper.latest_status() {
            self.monitor_sleep_status = status;
        }
    }

    /// Restarts a capture that ended (device unplugged, driver error, device
    /// busy) and picks up a capture card connected after start-up.
    fn recover_capture(&mut self) {
        if self.exiting || self.test_mode || self.capture_started_at.elapsed() < RECONNECT_INTERVAL {
            return;
        }
        if self.capture_device_missing {
            let devices = devices::enumerate_video_devices();
            if devices.is_empty() {
                self.capture_started_at = Instant::now();
                return;
            }
            info!("video device connected: {devices:?}");
            self.video_devices = devices;
        } else if !self.capture.as_ref().is_some_and(CaptureThread::is_finished) {
            return;
        } else {
            info!("capture ended ({}); reconnecting", self.latest_error.as_deref().unwrap_or("no error reported"));
        }
        if let Some(capture) = &mut self.capture {
            capture.stop();
        }
        self.start_capture();
        self.auto_reconnecting = true;
        // The audio device usually went away with the capture card.
        self.audio.stop();
        self.start_audio();
    }

    fn run_hotkey(&mut self, action: hotkeys::HotkeyAction) {
        if self.settings.ultra_low_latency {
            self.toast = Some(("Locked by Ultra Low Latency".to_owned(), Instant::now()));
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            return;
        }
        let mut settings = self.settings.clone();
        let message = match action {
            hotkeys::HotkeyAction::SuperResolution => {
                settings.request_super_resolution = !settings.request_super_resolution;
                format!("Super Resolution: {}", on_off(settings.request_super_resolution))
            }
            hotkeys::HotkeyAction::ArtifactReduction => {
                let adjustments = &mut settings.image_adjustments;
                adjustments.artifact_reduction_enabled = !adjustments.artifact_reduction_enabled;
                format!("MJPEG artifact reduction: {}", on_off(adjustments.artifact_reduction_enabled))
            }
        };
        info!("hotkey: {message}");
        self.apply_settings(settings);
        self.toast = Some((message, Instant::now()));
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn overlay_info(&self) -> OverlayInfo {
        let device = if self.settings.video_device.is_empty() {
            self.video_devices.first().cloned().unwrap_or_default()
        } else {
            self.settings.video_device.clone()
        };
        let status_message = if self.auto_reconnecting && self.latest_stats.is_none() {
            Some(format!("Reconnecting to {device}..."))
        } else if let Some(error_message) = self.latest_error.as_ref() {
            Some(format!("{error_message} (retrying every {} s)", RECONNECT_INTERVAL.as_secs()))
        } else if self.latest_stats.is_none() {
            Some("Connecting...".to_string())
        } else {
            None
        };

        OverlayInfo {
            width: self.latest_stats.map(|stats| stats.width),
            height: self.latest_stats.map(|stats| stats.height),
            fps: self.latest_stats.map(|stats| stats.fps),
            show_overlay: self.settings.show_overlay && !self.is_minimized,
            filter: self.settings.effective().scaling_filter,
            detailed: self.settings.detailed_overlay,
            status_message,
            status_is_alert: self.latest_error.is_some() || self.latest_stats.is_none(),
            latency: self.renderer.as_ref().and_then(Renderer::latency_report),
            toast: self
                .toast
                .as_ref()
                .filter(|(_, at)| at.elapsed() < TOAST_DURATION)
                .map(|(message, _)| message.clone()),
        }
    }

    fn toggle_fullscreen(&mut self) {
        self.is_fullscreen = !self.is_fullscreen;
        if let Some(window) = &self.window {
            if self.is_fullscreen {
                window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
            } else {
                window.set_fullscreen(None);
            }
        }
    }

    fn start_capture(&mut self) {
        self.latest_stats = None;
        self.latest_error = None;
        self.capture_started_at = Instant::now();
        self.capture_device_missing = false;
        self.auto_reconnecting = false;
        let capture_config = get_capture_config(&self.settings.resolution, self.settings.get_fps());
        if self.test_mode {
            self.start_test_capture(
                capture_config.width,
                capture_config.height,
                capture_config.fps,
                "CLI test mode enabled",
            );
            return;
        }

        let video_device = if self.settings.video_device.is_empty() {
            self.video_devices.first().cloned().unwrap_or_default()
        } else {
            self.settings.video_device.clone()
        };

        if video_device.is_empty() {
            warn!("no video device configured or discovered");
            self.capture_device_missing = true;
            self.start_test_capture(
                capture_config.width,
                capture_config.height,
                capture_config.fps,
                "No video device discovered, using test pattern fallback",
            );
            return;
        }

        // Try to initialize shared DX12 buffers for zero-copy GPU decode
        #[cfg(feature = "gpu-decode")]
        let shared_gpu_handles = if let Some(renderer) = &mut self.renderer {
            renderer.try_init_shared_buffers(capture_config.width, capture_config.height)
        } else {
            None
        };

        info!(
            "starting DirectShow capture: device='{}' {}x{} @ {}fps ({}, threads={})",
            video_device,
            capture_config.width,
            capture_config.height,
            capture_config.fps,
            capture_config.pixel_format,
            capture_config.decode_threads
        );
        self.capture = Some(CaptureThread::start(CaptureConfig {
            width: capture_config.width,
            height: capture_config.height,
            fps: capture_config.fps,
            source: CaptureSource::DirectShow {
                device_name: video_device,
                pixel_format: capture_config.pixel_format.to_string(),
                decode_threads: capture_config.decode_threads,
                #[cfg(feature = "gpu-decode")]
                shared_gpu_handles,
            },
        }, self.event_proxy.clone()));
    }

    fn start_test_capture(&mut self, width: u32, height: u32, fps: u32, reason: &str) {
        let (alternate_formats, force_format) = match self.test_pattern {
            TestPatternMode::Alternate => (true, None),
            TestPatternMode::Nv12 => (false, Some(PixelFormat::Nv12)),
            TestPatternMode::Nv16 => (false, Some(PixelFormat::Nv16)),
            TestPatternMode::Yuvj422p => (false, Some(PixelFormat::Yuvj422p)),
        };

        info!("starting test-pattern capture: {}x{} @ {}fps ({reason})", width, height, fps);
        self.capture = Some(CaptureThread::start(CaptureConfig {
            width,
            height,
            fps,
            source: CaptureSource::TestPattern {
                alternate_formats,
                force_format,
            },
        }, self.event_proxy.clone()));
    }

    fn start_audio(&mut self) {
        if self.test_mode {
            return;
        }

        if self.settings.video_device.is_empty() && self.video_devices.is_empty() {
            info!("skipping audio passthrough because no video capture device is available");
            return;
        }

        let video_device = if self.settings.video_device.is_empty() {
            self.video_devices.first().cloned().unwrap_or_default()
        } else {
            self.settings.video_device.clone()
        };

        self.audio.start(
            &video_device,
            self.settings.audio_input,
            self.settings.audio_output,
            self.settings.volume,
        );
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "On" } else { "Off" }
}

#[cfg(windows)]
fn monitor_id(monitor: &winit::monitor::MonitorHandle) -> monitor_sleep::MonitorId {
    use winit::platform::windows::MonitorHandleExtWindows;
    let position = monitor.position();
    let size = monitor.size();
    monitor_sleep::MonitorId {
        handle: monitor.hmonitor() as isize,
        name: monitor.native_id(),
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    }
}
