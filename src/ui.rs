use crate::devices::AudioDevice;
use crate::hotkeys::{self, HotkeyAction};
use crate::settings::{Settings, ColorMatrix, ImageAdjustments, ScaleFilter, PresentationMode, FPS_MODE_30, FPS_MODE_120, FPS_MODE_60, FPS_MODE_CUSTOM, MAX_FPS, MIN_FPS};
use egui::{
    Align, Align2, Button, Checkbox, Color32, ComboBox, CornerRadius, FontId, Frame, Layout,
    Margin, RichText, Slider, Stroke,
};
use egui_wgpu::ScreenDescriptor;
use egui_winit::State;
use winit::event::WindowEvent;
use winit::window::Window;

const COLOR_TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE0, 0xE0, 0xE0);
const COLOR_TEXT_SECONDARY: Color32 = Color32::from_rgb(0x88, 0x99, 0xAA);
const COLOR_TEXT_HINT: Color32 = Color32::from_rgb(0x44, 0x55, 0x66);
const COLOR_ACCENT: Color32 = Color32::from_rgb(0xE9, 0x45, 0x60);
const COLOR_PANEL_BG: Color32 = Color32::from_rgb(0x16, 0x21, 0x3E);
const COLOR_BORDER: Color32 = Color32::from_rgb(0x0F, 0x34, 0x60);
const COLOR_MENU_BORDER: Color32 = Color32::from_rgb(0x1A, 0x2A, 0x50);
const COLOR_DIM_OVERLAY: Color32 = Color32::from_black_alpha(120);
const COLOR_PILL_BG: Color32 = Color32::from_black_alpha(180);
const COLOR_EXIT_BG: Color32 = Color32::from_rgb(0x3A, 0x10, 0x20);

const RESOLUTION_OPTIONS: &[&str] = &["720p", "1080p", "1440p", "4K"];

pub struct UiState {
    egui_ctx: egui::Context,
    egui_winit: State,
    menu_open: bool,
    draft_settings: Settings,
    /// The hotkey waiting for its new key, while the menu is open.
    capturing_hotkey: Option<HotkeyAction>,
}

pub struct OverlayInfo {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub filter: ScaleFilter,
    pub show_overlay: bool,
    /// Stack resolution, filter, and FPS over three lines instead of one.
    pub detailed: bool,
    pub status_message: Option<String>,
    pub status_is_alert: bool,
    /// This PC's share of the latency (capture read to display refresh).
    pub latency: Option<crate::latency::LatencySample>,
    /// Brief confirmation of a hotkey action, shown even with the overlay off.
    pub toast: Option<String>,
}

pub struct UiFrame<'a> {
    pub overlay: &'a OverlayInfo,
    pub settings: &'a Settings,
    pub video_devices: &'a [String],
    pub audio_inputs: &'a [AudioDevice],
    pub audio_outputs: &'a [AudioDevice],
    pub is_fullscreen: bool,
    pub super_resolution_status: &'a str,
    pub artifact_reduction_status: &'a str,
    pub monitor_sleep_status: &'a str,
}

pub struct PreparedUi {
    pub paint_jobs: Vec<egui::ClippedPrimitive>,
    pub textures_delta: egui::TexturesDelta,
    pub screen_descriptor: ScreenDescriptor,
    pub output: UiOutput,
}

#[derive(Default)]
pub struct UiOutput {
    pub image_preview: Option<ImageAdjustments>,
    pub apply_settings: Option<Settings>,
    pub toggle_fullscreen: bool,
    pub exit_requested: bool,
}

impl UiState {
    pub fn new(window: &Window, max_texture_side: usize) -> Self {
        let egui_ctx = egui::Context::default();
        configure_style(&egui_ctx);

        let egui_winit = State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(max_texture_side),
        );

        Self {
            egui_ctx,
            egui_winit,
            menu_open: false,
            draft_settings: Settings::default(),
            capturing_hotkey: None,
        }
    }

    pub fn is_capturing_hotkey(&self) -> bool {
        self.menu_open && self.capturing_hotkey.is_some()
    }

    /// Finishes a pending rebind: `Some(name)` binds the key, `None` cancels.
    pub fn finish_hotkey_capture(&mut self, key_name: Option<&str>) {
        if let (Some(action), Some(name)) = (self.capturing_hotkey.take(), key_name) {
            hotkeys::rebind(&mut self.draft_settings.hotkeys, action, name);
        }
    }

    pub fn on_window_event(&mut self, window: &Window, event: &WindowEvent) -> bool {
        self.egui_winit.on_window_event(window, event).consumed
    }

    pub fn is_menu_open(&self) -> bool {
        self.menu_open
    }

    pub fn open_menu(&mut self, settings: &Settings) {
        self.menu_open = true;
        self.capturing_hotkey = None;
        self.draft_settings = settings.clone();
    }

    pub fn close_menu_and_apply(&mut self) -> Option<Settings> {
        if !self.menu_open {
            return None;
        }

        self.menu_open = false;
        Some(self.draft_settings.clone())
    }

    pub fn prepare(&mut self, window: &Window, frame: UiFrame<'_>) -> PreparedUi {
        if !self.menu_open {
            self.draft_settings = frame.settings.clone();
        }

        let mut raw_input = self.egui_winit.take_egui_input(window);
        if self.menu_open {
            raw_input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Zoom(_)
                )
            });
        }
        let mut ui_output = UiOutput::default();
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            draw_overlay(ctx, frame.overlay);
            if self.menu_open {
                draw_menu(
                    ctx,
                    &mut self.draft_settings,
                    frame.video_devices,
                    frame.audio_inputs,
                    frame.audio_outputs,
                    frame.is_fullscreen,
                    frame.super_resolution_status,
                    frame.artifact_reduction_status,
                    frame.monitor_sleep_status,
                    &mut self.capturing_hotkey,
                    &mut ui_output,
                );
            }
        });

        self.egui_winit
            .handle_platform_output(window, full_output.platform_output);

        if self.menu_open {
            ui_output.image_preview = Some(self.draft_settings.effective().image_adjustments);
        }
        if ui_output.apply_settings.is_some() {
            self.menu_open = false;
        }

        let pixels_per_point = egui_winit::pixels_per_point(&self.egui_ctx, window);
        let clipped_primitives = self.egui_ctx.tessellate(full_output.shapes, pixels_per_point);
        let size = window.inner_size();

        PreparedUi {
            paint_jobs: clipped_primitives,
            textures_delta: full_output.textures_delta,
            screen_descriptor: ScreenDescriptor {
                size_in_pixels: [size.width.max(1), size.height.max(1)],
                pixels_per_point,
            },
            output: ui_output,
        }
    }
}

fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.override_text_color = Some(COLOR_TEXT_PRIMARY);
    style.visuals.panel_fill = Color32::TRANSPARENT;
    style.visuals.window_fill = menu_background();
    style.visuals.window_stroke = Stroke::new(1.0, COLOR_MENU_BORDER);
    style.visuals.window_corner_radius = CornerRadius::same(12);
    style.visuals.menu_corner_radius = CornerRadius::same(12);
    style.visuals.widgets.noninteractive.bg_fill = COLOR_PANEL_BG;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, COLOR_BORDER);
    style.visuals.widgets.noninteractive.fg_stroke.color = COLOR_TEXT_PRIMARY;
    style.visuals.widgets.inactive.bg_fill = COLOR_PANEL_BG;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, COLOR_BORDER);
    style.visuals.widgets.inactive.fg_stroke.color = COLOR_TEXT_PRIMARY;
    style.visuals.widgets.hovered.bg_fill = COLOR_PANEL_BG;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, COLOR_ACCENT);
    style.visuals.widgets.hovered.fg_stroke.color = COLOR_TEXT_PRIMARY;
    style.visuals.widgets.active.bg_fill = COLOR_PANEL_BG;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0, COLOR_ACCENT);
    style.visuals.widgets.active.fg_stroke.color = COLOR_TEXT_PRIMARY;
    style.visuals.selection.bg_fill = COLOR_ACCENT;
    style.visuals.selection.stroke = Stroke::new(1.0, COLOR_ACCENT);
    style.visuals.slider_trailing_fill = true;
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);
    style.spacing.button_padding = egui::vec2(12.0, 8.0);
    ctx.set_style(style);
}

fn draw_toast(ctx: &egui::Context, message: &str) {
    egui::Area::new("hotkey_toast".into())
        .anchor(Align2::CENTER_TOP, [0.0, 16.0])
        .interactable(false)
        .movable(false)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            Frame::new()
                .fill(COLOR_PILL_BG)
                .corner_radius(CornerRadius::same(24))
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(message).font(FontId::proportional(16.0)).strong().color(COLOR_TEXT_PRIMARY),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });
        });
}

fn draw_overlay(ctx: &egui::Context, overlay: &OverlayInfo) {
    if let Some(message) = &overlay.toast {
        draw_toast(ctx, message);
    }
    let text = overlay_text(overlay);
    let color = if overlay.status_is_alert {
        COLOR_ACCENT
    } else {
        COLOR_TEXT_PRIMARY
    };

    if text.is_none() {
        return;
    }

    egui::Area::new("fps_overlay".into())
        .anchor(Align2::LEFT_TOP, [8.0, 8.0])
        .interactable(false)
        .movable(false)
        .show(ctx, |ui| {
            Frame::new()
                .fill(COLOR_PILL_BG)
                .corner_radius(CornerRadius::same(24))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    // Extend rather than wrap: the pill sizes itself to the
                    // text, so wrapping would fold it onto a second line inside
                    // a pill that's already the right width. Scoped to this
                    // label so the menu keeps its normal wrapping.
                    ui.add(
                        egui::Label::new(
                            RichText::new(text.unwrap_or_default())
                                .font(FontId::proportional(14.0))
                                .strong()
                                .color(color),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });
        });
}

fn draw_menu(
    ctx: &egui::Context,
    draft: &mut Settings,
    video_devices: &[String],
    audio_inputs: &[AudioDevice],
    audio_outputs: &[AudioDevice],
    is_fullscreen: bool,
    super_resolution_status: &str,
    artifact_reduction_status: &str,
    monitor_sleep_status: &str,
    capturing_hotkey: &mut Option<HotkeyAction>,
    output: &mut UiOutput,
) {
    let screen_rect = ctx.screen_rect();
    let window_width = screen_rect.width().max(1.0);
    let scale = (window_width / 1280.0).clamp(0.8, 1.4);
    let menu_width = 460.0 * scale;
    let text_scale = scale.clamp(0.9, 1.2);

    egui::Area::new("settings_backdrop".into())
        .anchor(Align2::LEFT_TOP, [0.0, 0.0])
        .order(egui::Order::Middle)
        .show(ctx, |ui| {
            let rect = screen_rect;
            let response = ui.allocate_rect(rect, egui::Sense::click());
            ui.painter().rect_filled(rect, 0.0, COLOR_DIM_OVERLAY);
            if response.clicked() {
                output.apply_settings = Some(draft.clone());
            }
        });

    egui::Area::new("settings_menu".into())
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .order(egui::Order::Foreground)
        .movable(false)
        .show(ctx, |ui| {
            Frame::new()
                .fill(menu_background())
                .stroke(Stroke::new(1.0, COLOR_MENU_BORDER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(18))
                .show(ui, |ui| {
                    ui.set_width(menu_width);
                    ui.spacing_mut().item_spacing = egui::vec2(10.0 * text_scale, 11.0 * text_scale);
                    ui.spacing_mut().button_padding =
                        egui::vec2(12.0 * text_scale, 8.0 * text_scale);
                    egui::ScrollArea::vertical()
                        // Give the menu 24 more points of height while retaining screen margins.
                        .max_height((screen_rect.height() - 48.0).max(80.0))
                        .show(ui, |ui| {
                        ui.with_layout(Layout::top_down(Align::Center), |ui| {
                            ui.label(
                                RichText::new("Settings")
                                    .font(FontId::proportional(24.0 * text_scale))
                                    .strong()
                                    .color(COLOR_TEXT_PRIMARY),
                            );
                        });
                        ui.add_space(8.0);

                        section_header(ui, "VIDEO", text_scale);
                        let current_video_device = draft.video_device.clone();
                        labeled_combo_string(
                            ui,
                            "Video Device",
                            &mut draft.video_device,
                            video_device_options(video_devices, &current_video_device),
                        );

                        ui.columns(2, |columns| {
                            labeled_combo_static(
                                &mut columns[0],
                                "Resolution",
                                &mut draft.resolution,
                                RESOLUTION_OPTIONS,
                            );
                            fps_mode_combo(&mut columns[1], &mut draft.fps_mode);
                        });

                        ui.horizontal(|ui| {
                            ui.add(Checkbox::new(
                                &mut draft.ultra_low_latency,
                                RichText::new("Ultra Low Latency").strong().color(COLOR_ACCENT),
                            ))
                            .on_hover_text("Forces the lowest-latency tear-free configuration. Locked settings are greyed out; your own choices come back when you untick this.");
                            ui.add_space(24.0);
                            ui.add(Checkbox::new(
                                &mut draft.launch_fullscreen,
                                RichText::new("Launch in Fullscreen").color(COLOR_TEXT_PRIMARY),
                            ))
                            .on_hover_text("Start TackleCast in fullscreen. F11 still switches between window and fullscreen.");
                        });
                        let locked = draft.ultra_low_latency;
                        if locked {
                            ui.label(RichText::new(format!("Locked: {}.", crate::settings::ULTRA_LOW_LATENCY_LOCKS)).small().color(COLOR_TEXT_SECONDARY));
                        }
                        // While locked, the widgets show (greyed out) the forced
                        // values instead of the stored ones.
                        let mut forced = draft.effective();
                        let presentation = if locked { &mut forced.presentation_mode } else { &mut draft.presentation_mode };
                        let scaling = if locked { &mut forced.scaling_filter } else { &mut draft.scaling_filter };
                        let super_resolution = if locked { &mut forced.request_super_resolution } else { &mut draft.request_super_resolution };
                        let artifact_enabled = if locked {
                            &mut forced.image_adjustments.artifact_reduction_enabled
                        } else {
                            &mut draft.image_adjustments.artifact_reduction_enabled
                        };

                        ui.add_enabled_ui(!locked, |ui| {
                            ui.label("Presentation mode");
                            ComboBox::from_id_salt("presentation_mode")
                                .selected_text(presentation.label())
                                .show_ui(ui, |ui| {
                                    for mode in PresentationMode::ALL {
                                        ui.selectable_value(&mut *presentation, mode, mode.label());
                                    }
                                });
                        });
                        ui.label(RichText::new("Low-latency Mailbox is tear-free: it always shows the newest frame without waiting for vblank or letting frames queue on the GPU. Immediate permits tearing. Mailbox modes fall back to VSync, never to tearing.").small().color(COLOR_TEXT_SECONDARY));

                        ui.add_enabled_ui(!locked, |ui| {
                            scaling_filter_combo(ui, "Scaling Filter", &mut *scaling);
                        });

                        ui.add_enabled(!locked, Checkbox::new(&mut *artifact_enabled,
                            format!("MJPEG artifact reduction ({})",
                                hotkeys::display_name(&draft.hotkeys.artifact_reduction))));
                        ui.add_enabled(*artifact_enabled,
                            Slider::new(&mut draft.image_adjustments.artifact_reduction, 0.0..=200.0)
                                .text("Strength").suffix("%").step_by(5.0))
                            .on_hover_text("Removes JPEG blocking, ringing and mosquito noise using the stream's own quantization tables; it never removes more than the encoder could have added. 0% is off, 100% the tuned default. Applied before Super Resolution. Live preview.");
                        ui.label(RichText::new(artifact_reduction_status).small().color(COLOR_TEXT_SECONDARY));

                        ui.add_enabled(
                            cfg!(all(windows, feature = "rtx-vsr")) && !locked,
                            Checkbox::new(&mut *super_resolution, format!("Request Super Resolution (NVIDIA RTX) ({})",
                                hotkeys::display_name(&draft.hotkeys.super_resolution))),
                        ).on_hover_text("Reduces compression artifacts and enhances video. Adds GPU work. Enable RTX Video Super Resolution in NVIDIA settings.");
                        let super_resolution_on = *super_resolution;
                        if super_resolution_on {
                            ui.label(RichText::new(super_resolution_status).small().color(COLOR_TEXT_SECONDARY));
                        }

                        ui.add_enabled(super_resolution_on,
                            Slider::new(&mut draft.image_adjustments.vsr_sharpness, 0.0..=100.0)
                                .text("VSR sharpness").suffix("%").step_by(1.0))
                            .on_hover_text("Post-VSR filter: 0% softer, 50% unchanged (default), 100% sharper. Applies only when the enhanced video is displayed.");
                        ui.label(RichText::new("Colour matrix").color(COLOR_TEXT_SECONDARY));
                        ComboBox::from_id_salt("color_matrix")
                            .width(ui.available_width())
                            .selected_text(draft.image_adjustments.color_matrix.label())
                            .show_ui(ui, |ui| {
                                for matrix in ColorMatrix::ALL {
                                    ui.selectable_value(&mut draft.image_adjustments.color_matrix, matrix, matrix.label());
                                }
                            })
                            .response
                            .on_hover_text("How the capture's colours are decoded. HD consoles send BT.709; if greens or reds look off, compare the options. Live preview.");

                        ui.collapsing("Image adjustments", |ui| {
                            let p = &mut draft.image_adjustments;
                            ui.add(Slider::new(&mut p.brightness, -100.0..=100.0).text("Brightness").step_by(1.0));
                            ui.add(Slider::new(&mut p.contrast, 0.0..=200.0).text("Contrast").suffix("%").step_by(1.0));
                            ui.add(Slider::new(&mut p.saturation, 0.0..=200.0).text("Saturation").suffix("%").step_by(1.0));
                            ui.add(Slider::new(&mut p.hue, -180.0..=180.0).text("Hue").suffix("°").step_by(1.0));
                            ui.add(Slider::new(&mut p.gamma, 0.25..=3.0).text("Gamma").step_by(0.01));
                            if ui.button("Reset image adjustments").clicked() {
                                *p = ImageAdjustments::default();
                            }
                            ui.label(RichText::new("Live preview. Close Settings to save. Color controls work with VSR on or off.").small().color(COLOR_TEXT_SECONDARY));
                        });

                        if draft.fps_mode == FPS_MODE_CUSTOM {
                            labeled_custom_fps(ui, draft);
                            warning_text(
                                ui,
                                "Custom FPS is experimental and is not guaranteed to work with all devices.",
                                text_scale,
                            );
                        } else if draft.fps_mode == FPS_MODE_120 {
                            warning_text(
                                ui,
                                "A fast CPU is required for 120 FPS. Performance may vary by hardware.",
                                text_scale,
                            );
                        }

                        separator(ui);
                        section_header(ui, "AUDIO", text_scale);
                        labeled_audio_combo(ui, "Audio Input", &mut draft.audio_input, audio_inputs);
                        labeled_audio_combo(ui, "Audio Output", &mut draft.audio_output, audio_outputs);
                        labeled_volume(ui, draft);

                        separator(ui);
                        section_header(ui, "HOTKEYS", text_scale);
                        for action in HotkeyAction::ALL {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(action.label()).color(COLOR_TEXT_SECONDARY));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let text = if *capturing_hotkey == Some(action) {
                                        "Press a key… (Esc cancels)".to_owned()
                                    } else {
                                        hotkeys::display_name(action.binding(&draft.hotkeys))
                                    };
                                    if styled_button(ui, &text).clicked() {
                                        *capturing_hotkey = Some(action);
                                    }
                                });
                            });
                        }
                        if styled_button(ui, "Reset hotkeys").clicked() {
                            draft.hotkeys = Default::default();
                            *capturing_hotkey = None;
                        }
                        ui.label(RichText::new("Hotkeys work while this menu is closed. Esc and F11 are reserved.").small().color(COLOR_TEXT_SECONDARY));

                        separator(ui);
                        section_header(ui, "DISPLAY", text_scale);
                        ui.horizontal(|ui| {
                            let fullscreen_label = if is_fullscreen {
                                "Exit Fullscreen"
                            } else {
                                "Enter Fullscreen"
                            };
                            if styled_button(ui, fullscreen_label).clicked() {
                                output.toggle_fullscreen = true;
                            }
                            ui.add(Checkbox::new(
                                &mut draft.show_overlay,
                                RichText::new("Show FPS Overlay").color(COLOR_TEXT_PRIMARY),
                            ));
                        });

                        if draft.show_overlay {
                            ui.add(Checkbox::new(
                                &mut draft.detailed_overlay,
                                RichText::new("Detailed Overlay (Filter, Latency Breakdown)")
                                    .color(COLOR_TEXT_PRIMARY),
                            ));
                        }

                        ui.add(Checkbox::new(
                            &mut draft.high_gpu_priority,
                            RichText::new("High GPU Priority").color(COLOR_TEXT_PRIMARY),
                        ))
                        .on_hover_text("Asks Windows to schedule TackleCast's GPU work ahead of other programs (browser video, Discord, OBS, games). Helps only when something else is using the GPU.");

                        let sleep = &mut draft.monitor_sleep;
                        ui.add(Checkbox::new(
                            &mut sleep.enabled,
                            RichText::new("Darken Other Monitors").color(COLOR_TEXT_PRIMARY),
                        ))
                        .on_hover_text("Darkens every monitor TackleCast is not on without turning it off, so Windows keeps your desktop layout and primary monitor. Black screen + dim backlight covers the monitor with black and turns its brightness to 0 over DDC/CI. They come back when you leave fullscreen, turn this off, or exit.");
                        if sleep.enabled {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("After").color(COLOR_TEXT_SECONDARY));
                                for delay in crate::settings::MonitorSleepSettings::DELAYS {
                                    ui.selectable_value(&mut sleep.delay_secs, delay, format!("{delay} s"));
                                }
                            });
                            ui.add(Checkbox::new(
                                &mut sleep.fullscreen_only,
                                RichText::new("Only While Fullscreen").color(COLOR_TEXT_PRIMARY),
                            ));
                            ComboBox::from_id_salt("monitor_sleep_method")
                                .width(ui.available_width())
                                .selected_text(sleep.method.label())
                                .show_ui(ui, |ui| {
                                    for method in crate::settings::SleepMethod::ALL {
                                        ui.selectable_value(&mut sleep.method, method, method.label());
                                    }
                                });
                            ui.add(Checkbox::new(
                                &mut sleep.close_twinkle_tray,
                                RichText::new("Close Twinkle Tray").color(COLOR_TEXT_PRIMARY),
                            ))
                            .on_hover_text("Twinkle Tray turns darkened monitors back up when it re-applies its own brightness. With this on, TackleCast closes Twinkle Tray the first time it darkens the other monitors and starts it again when TackleCast exits. Does nothing if Twinkle Tray isn't running.");
                            if !monitor_sleep_status.is_empty() {
                                ui.label(RichText::new(monitor_sleep_status).small().color(COLOR_TEXT_SECONDARY));
                            }
                        }

                        separator(ui);
                        if exit_button(ui).clicked() {
                            output.apply_settings = Some(draft.clone());
                            output.exit_requested = true;
                        }

                        ui.add_space(4.0);
                        ui.with_layout(Layout::top_down(Align::Center), |ui| {
                            ui.label(
                                RichText::new("Press Escape to close")
                                    .size(13.0 * text_scale)
                                    .color(COLOR_TEXT_HINT),
                            );
                        });
                    });
                });
        });
}

fn section_header(ui: &mut egui::Ui, text: &str, text_scale: f32) {
    ui.label(
        RichText::new(spaced_caps(text))
            .size(15.0 * text_scale)
            .strong()
            .color(COLOR_ACCENT),
    );
}

fn separator(ui: &mut egui::Ui) {
    ui.add_space(4.0);
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), egui::Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, COLOR_MENU_BORDER),
    );
    ui.add_space(4.0);
}

fn warning_text(ui: &mut egui::Ui, text: &str, text_scale: f32) {
    ui.label(
        RichText::new(text)
            .size(13.0 * text_scale)
            .italics()
            .color(COLOR_ACCENT),
    );
}

fn labeled_combo_string(
    ui: &mut egui::Ui,
    label: &str,
    selected: &mut String,
    options: Vec<String>,
) {
    ui.label(RichText::new(label).color(COLOR_TEXT_SECONDARY));
    ComboBox::from_id_salt(label)
        .width(ui.available_width())
        .selected_text(display_or_default(selected))
        .show_ui(ui, |ui| {
            for option in options {
                ui.selectable_value(selected, option.clone(), option);
            }
        });
}

fn labeled_combo_static(
    ui: &mut egui::Ui,
    label: &str,
    selected: &mut String,
    options: &[&str],
) {
    ui.label(RichText::new(label).color(COLOR_TEXT_SECONDARY));
    ComboBox::from_id_salt(label)
        .width(ui.available_width())
        .selected_text(selected.clone())
        .show_ui(ui, |ui| {
            for option in options {
                ui.selectable_value(selected, (*option).to_string(), *option);
            }
        });
}

fn scaling_filter_combo(ui: &mut egui::Ui, label: &str, selected: &mut ScaleFilter) {
    ui.label(RichText::new(label).color(COLOR_TEXT_SECONDARY));
    ComboBox::from_id_salt(label)
        .width(ui.available_width())
        .selected_text(selected.to_string())
        .show_ui(ui, |ui| {
            for filter in ScaleFilter::ALL {
                ui.selectable_value(selected, filter, filter.to_string());
            }
        });
}

fn fps_mode_combo(ui: &mut egui::Ui, fps_mode: &mut String) {
    ui.label(RichText::new("Frame Rate").color(COLOR_TEXT_SECONDARY));
    ComboBox::from_id_salt("fps_mode")
        .width(ui.available_width())
        .selected_text(match fps_mode.as_str() {
            FPS_MODE_30 => "30 FPS",
            FPS_MODE_120 => "120 FPS",
            FPS_MODE_CUSTOM => "Custom",
            _ => "60 FPS",
        })
        .show_ui(ui, |ui| {
            ui.selectable_value(fps_mode, FPS_MODE_30.to_string(), "30 FPS");
            ui.selectable_value(fps_mode, FPS_MODE_60.to_string(), "60 FPS");
            ui.selectable_value(fps_mode, FPS_MODE_120.to_string(), "120 FPS");
            ui.selectable_value(fps_mode, FPS_MODE_CUSTOM.to_string(), "Custom");
        });
}

fn labeled_custom_fps(ui: &mut egui::Ui, draft: &mut Settings) {
    ui.label(RichText::new("Custom FPS").color(COLOR_TEXT_SECONDARY));
    ui.horizontal(|ui| {
        if ui.small_button("-").clicked() {
            draft.custom_fps = draft.custom_fps.saturating_sub(1).max(MIN_FPS);
        }
        ui.label(
            RichText::new(format!("{} FPS", draft.custom_fps))
                .strong()
                .color(COLOR_TEXT_PRIMARY),
        );
        if ui.small_button("+").clicked() {
            draft.custom_fps = draft.custom_fps.saturating_add(1).min(MAX_FPS);
        }
    });
}

fn labeled_audio_combo(
    ui: &mut egui::Ui,
    label: &str,
    selected: &mut i32,
    devices: &[AudioDevice],
) {
    ui.label(RichText::new(label).color(COLOR_TEXT_SECONDARY));
    ComboBox::from_id_salt(label)
        .width(ui.available_width())
        .selected_text(audio_device_name(*selected, devices))
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, -1, "Default");
            for device in devices {
                ui.selectable_value(selected, device.index, device.name.clone());
            }
        });
}

fn labeled_volume(ui: &mut egui::Ui, draft: &mut Settings) {
    ui.label(RichText::new("Volume").color(COLOR_TEXT_SECONDARY));
    ui.horizontal(|ui| {
        let mut volume_percent = (draft.volume.clamp(0.0, 1.0) * 100.0).round() as u32;
        let slider = Slider::new(&mut volume_percent, 0..=100).show_value(false);
        let changed = ui
            .scope(|ui| {
                let visuals = &mut ui.visuals_mut().widgets;
                visuals.inactive.fg_stroke = Stroke::new(2.0, COLOR_ACCENT);
                visuals.hovered.fg_stroke = Stroke::new(2.0, COLOR_ACCENT);
                visuals.active.fg_stroke = Stroke::new(2.0, COLOR_ACCENT);
                ui.add(slider).changed()
            })
            .inner;
        if changed {
            draft.volume = (volume_percent as f64 / 100.0).clamp(0.0, 1.0);
        }
        ui.label(
            RichText::new(format!("{volume_percent}%"))
                .color(COLOR_TEXT_PRIMARY)
                .strong(),
        );
    });
}

fn styled_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        Button::new(RichText::new(text).color(COLOR_TEXT_PRIMARY))
            .fill(COLOR_PANEL_BG)
            .stroke(Stroke::new(1.0, COLOR_BORDER)),
    )
}

fn exit_button(ui: &mut egui::Ui) -> egui::Response {
    ui.with_layout(Layout::top_down(Align::Center), |ui| {
        ui.add(
            Button::new(RichText::new("Exit TackleCast").color(COLOR_TEXT_PRIMARY))
                .fill(COLOR_EXIT_BG)
                .stroke(Stroke::new(1.0, COLOR_ACCENT))
                .min_size(egui::vec2(ui.available_width(), 0.0)),
        )
    })
    .inner
}

fn menu_background() -> Color32 {
    Color32::from_rgba_unmultiplied(12, 12, 28, 240)
}

fn video_device_options(video_devices: &[String], current: &str) -> Vec<String> {
    let mut options = video_devices.to_vec();
    if !current.is_empty() && !options.iter().any(|device| device == current) {
        options.push(current.to_string());
    }
    if options.is_empty() {
        options.push(String::new());
    }
    options
}

fn display_or_default(value: &str) -> String {
    if value.is_empty() {
        "No Devices Found".to_string()
    } else {
        value.to_string()
    }
}

fn audio_device_name(index: i32, devices: &[AudioDevice]) -> String {
    if index < 0 {
        return "Default".to_string();
    }

    devices
        .iter()
        .find(|device| device.index == index)
        .map(|device| device.name.clone())
        .unwrap_or_else(|| format!("Saved Device #{index}"))
}

fn overlay_text(overlay: &OverlayInfo) -> Option<String> {
    if let Some(message) = overlay.status_message.as_ref() {
        return Some(message.clone());
    }

    if !overlay.show_overlay {
        return None;
    }

    let latency = overlay.latency.map(|l| format!("{:.1} ms", l.total()));
    match (overlay.width, overlay.height, overlay.fps) {
        (Some(width), Some(height), Some(fps)) => Some(if overlay.detailed {
            let mut text = format!("{width}x{height}\n{}\n{fps:.1} FPS", overlay.filter);
            if let Some(l) = overlay.latency {
                text.push_str(&format!(
                    "\nLatency {:.1} ms\ndecode {:.1} · queue {:.1} · render {:.1} · gpu {:.1} · vblank ~{:.1}",
                    l.total(), l.decode, l.queue, l.render, l.gpu, l.vblank
                ));
            }
            text
        } else {
            match latency {
                Some(latency) => format!("{width}x{height} | {fps:.1} FPS | {latency}"),
                None => format!("{width}x{height} | {fps:.1} FPS"),
            }
        }),
        _ => Some("Waiting For Video...".to_string()),
    }
}

fn spaced_caps(text: &str) -> String {
    text.chars()
        .map(|c| c.to_ascii_uppercase().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

