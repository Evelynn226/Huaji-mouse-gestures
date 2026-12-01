mod key_capture;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, FontId, PointerButton, Pos2, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui,
};

use crate::{
    config::{
        same_app_path, validate_gesture_name, AppProfile, Config, CustomGesture, Trail,
        MAX_APP_PROFILES, MAX_CUSTOM_GESTURES, MAX_EXCLUDED_APPS, MAX_GESTURE_NAME_CHARS,
    },
    file_dialog,
    gesture::{self, Point},
    platform::{Control, Event, PickPurpose},
    startup,
};
use key_capture::{Capture, Outcome};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

const PAPER: Color32 = Color32::from_rgb(246, 248, 251);
const SHEET: Color32 = Color32::from_rgb(255, 255, 255);
const RAIL: Color32 = Color32::from_rgb(232, 237, 246);
const INK: Color32 = Color32::from_rgb(26, 39, 67);
const MUTED: Color32 = Color32::from_rgb(77, 93, 123);
const RULE: Color32 = Color32::from_rgb(214, 223, 237);
const BLUE: Color32 = Color32::from_rgb(49, 89, 218);
const BLUE_WASH: Color32 = Color32::from_rgb(234, 240, 255);
const RED: Color32 = Color32::from_rgb(158, 46, 60);
const GREEN: Color32 = Color32::from_rgb(31, 107, 78);
const POLL: Duration = Duration::from_millis(150);
const SAVE_DELAY: Duration = Duration::from_millis(180);

pub fn app(
    cc: &eframe::CreationContext<'_>,
    config: Config,
    ctl: Option<Control>,
    runtime_error: Option<String>,
) -> Box<dyn eframe::App> {
    configure_style(&cc.egui_ctx);
    let selected = initial_selection(&config);
    let binding = selected
        .as_ref()
        .and_then(|id| config.bindings.get(id))
        .cloned()
        .unwrap_or_default();
    let hwnd = cc
        .window_handle()
        .ok()
        .and_then(|handle| match handle.as_raw() {
            RawWindowHandle::Win32(window) => Some(window.hwnd.get()),
            _ => None,
        })
        .unwrap_or(0);
    Box::new(Huaji {
        config,
        hwnd,
        capture: Capture::default(),
        capture_feedback: None,
        startup_state: None,
        startup_error: None,
        transfer_feedback: None,
        pending_import: None,
        ctl,
        runtime_error,
        runtime_status: None,
        page: Page::Library,
        selected,
        binding,
        binding_edited: false,
        scope: None,
        confirm_remove_profile: false,
        confirm_delete: false,
        rename: None,
        restore_choices: None,
        restore_feedback: None,
        recording: None,
        test_pad: InkPad::default(),
        test_result: None,
        show_trial: false,
        picking: None,
        status: None,
        pending_save: None,
        save_error: None,
    })
}

fn initial_selection(config: &Config) -> Option<String> {
    let available = || {
        gesture::PRESETS
            .iter()
            .filter(|p| config.preset_visible(p.id))
            .map(|p| p.id)
            .chain(config.custom.iter().map(|g| g.id.as_str()))
    };
    available()
        .find(|id| config.bindings.contains_key(*id))
        .or_else(|| available().next())
        .map(str::to_owned)
}

fn configure_style(ctx: &egui::Context) {
    let mut definitions = egui::FontDefinitions::default();
    let fonts_dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let mut cjk = Vec::new();
    for (name, file) in [("yahei", "msyh.ttc"), ("simhei", "simhei.ttf")] {
        if let Ok(bytes) = std::fs::read(fonts_dir.join(file)) {
            if matches!(bytes.get(..4), Some(b"ttcf" | b"OTTO" | b"\0\x01\0\0")) {
                // YaHei is a TrueType collection; face zero is the regular UI face.
                definitions
                    .font_data
                    .insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
                cjk.push(name.to_owned());
            }
        }
    }
    definitions
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .splice(..0, cjk.iter().cloned());
    definitions
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .extend(cjk);
    ctx.set_fonts(definitions);

    let mut style = (*ctx.style()).clone();
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(12.0));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, FontId::proportional(28.0));
    style.spacing.item_spacing = vec2(10.0, 8.0);
    style.spacing.button_padding = vec2(11.0, 6.0);
    style.spacing.interact_size = vec2(38.0, 32.0);
    style.visuals = egui::Visuals::light();
    let v = &mut style.visuals;
    v.panel_fill = PAPER;
    v.window_fill = SHEET;
    v.extreme_bg_color = SHEET;
    v.faint_bg_color = RAIL;
    v.override_text_color = Some(INK);
    v.selection.bg_fill = BLUE_WASH;
    v.selection.stroke = Stroke::new(1.0_f32, BLUE);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, RULE);
    for (widget, fill, border) in [
        (&mut v.widgets.inactive, SHEET, RULE),
        (&mut v.widgets.hovered, BLUE_WASH, BLUE),
        (&mut v.widgets.active, RAIL, BLUE),
        (&mut v.widgets.open, BLUE_WASH, BLUE),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(1.0_f32, border);
        widget.fg_stroke = Stroke::new(1.5_f32, INK);
        widget.corner_radius = 5.into();
        widget.expansion = 0.0;
    }
    ctx.set_style(style);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    Appearance,
    Exclusions,
    Settings,
}

impl Page {
    fn name(self) -> &'static str {
        match self {
            Self::Library => "手势库",
            Self::Appearance => "轨迹外观",
            Self::Exclusions => "排除应用",
            Self::Settings => "通用设置",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Self::Library => "按住鼠标右键画出手势，松开后执行绑定的快捷键。",
            Self::Appearance => "调整屏幕笔迹和手势触发提示。",
            Self::Exclusions => "在这些应用中保留鼠标右键的原有行为。",
            Self::Settings => "管理登录自启，以及本机手势设置的备份和迁移。",
        }
    }
}

struct Huaji {
    config: Config,
    hwnd: isize,
    capture: Capture,
    capture_feedback: Option<(String, Color32)>,
    startup_state: Option<startup::State>,
    startup_error: Option<String>,
    transfer_feedback: Option<(String, Color32)>,
    pending_import: Option<PendingImport>,
    ctl: Option<Control>,
    runtime_error: Option<String>,
    runtime_status: Option<String>,
    page: Page,
    selected: Option<String>,
    binding: String,
    binding_edited: bool,
    scope: Option<PathBuf>,
    confirm_remove_profile: bool,
    confirm_delete: bool,
    rename: Option<RenameDraft>,
    restore_choices: Option<Vec<(&'static gesture::Preset, bool)>>,
    restore_feedback: Option<String>,
    recording: Option<Recording>,
    test_pad: InkPad,
    test_result: Option<TrialResult>,
    show_trial: bool,
    picking: Option<PickPurpose>,
    status: Option<String>,
    pending_save: Option<Instant>,
    save_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum TrialResult {
    TooShort,
    Unknown,
    Matched {
        name: String,
        binding: Option<String>,
    },
}

impl TrialResult {
    fn check(config: &Config, points: &[Point], app: Option<&Path>) -> Self {
        let (min, max) = points.iter().fold(
            (
                Point::new(f32::INFINITY, f32::INFINITY),
                Point::new(f32::NEG_INFINITY, f32::NEG_INFINITY),
            ),
            |(min, max), p| {
                (
                    Point::new(min.x.min(p.x), min.y.min(p.y)),
                    Point::new(max.x.max(p.x), max.y.max(p.y)),
                )
            },
        );
        if (max.x - min.x).max(max.y - min.y) < gesture::MIN_RAW_SPAN {
            return Self::TooShort;
        }
        match config.match_gesture_for(points, app) {
            Some((name, binding)) => Self::Matched {
                name: name.to_owned(),
                binding: binding.map(str::to_owned),
            },
            None => Self::Unknown,
        }
    }

    fn show(&self, ui: &mut Ui) {
        match self {
            Self::Matched {
                name,
                binding: Some(binding),
            } => {
                ui.label(
                    RichText::new(format!("识别到：{name} · {binding}"))
                        .color(GREEN)
                        .strong(),
                );
            }
            Self::Matched {
                name,
                binding: None,
            } => {
                ui.label(
                    RichText::new(format!("识别到：{name}（未绑定）"))
                        .color(BLUE)
                        .strong(),
                );
            }
            Self::TooShort => {
                hint(ui, "轨迹太短。划得再长一点试试。");
            }
            Self::Unknown => {
                ui.label(
                    RichText::new("未匹配到手势。试着保留主要方向和转折，或确认手势未删除。")
                        .color(RED),
                );
            }
        }
    }
}

struct RenameDraft {
    id: String,
    name: String,
    error: Option<String>,
}

struct PendingImport {
    path: PathBuf,
    config: Config,
}

#[derive(Default)]
struct Recording {
    name: String,
    pad: InkPad,
    cleaned: Option<Result<Vec<Point>, &'static str>>,
}

impl Huaji {
    fn update_runtime(&mut self) {
        if let Some(ctl) = &mut self.ctl {
            ctl.update(self.config.clone());
        }
    }

    fn applied(&mut self, status: &str) {
        self.update_runtime();
        self.status = Some(status.to_owned());
        self.save_now();
    }

    fn save_now(&mut self) {
        self.pending_save = None;
        self.save_error = self.config.save().err();
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.capture.active() {
            ctx.request_repaint_after(Duration::from_millis(35));
        }
        match self.capture.poll() {
            Some(Outcome::Recorded(key)) => {
                let same = self
                    .selected
                    .as_deref()
                    .is_some_and(|id| self.local_binding(id).flatten() == Some(key.as_str()));
                self.binding_edited = !same;
                self.binding = key;
                self.capture_feedback = Some(if same {
                    ("已绑定此快捷键。".into(), GREEN)
                } else {
                    ("已识别按键，点击「应用绑定」保存。".into(), BLUE)
                });
            }
            Some(Outcome::Cancelled) => {
                self.capture_feedback = Some(("已取消录入，原绑定未改变。".into(), MUTED));
            }
            Some(Outcome::Unsupported) => {
                self.capture_feedback = Some(("该键不受支持，请换一个主键。".into(), RED));
            }
            None => {}
        }
        if self
            .pending_save
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.save_now();
        }
        let Some(ctl) = &mut self.ctl else { return };
        let events = ctl.drain();
        ctx.request_repaint_after(POLL);
        for event in events {
            match event {
                Event::Picked(purpose, app) if self.picking == Some(purpose) => {
                    self.picking = None;
                    let name = executable_name(&app.path).into_owned();
                    match purpose {
                        PickPurpose::Exclusion => {
                            if self
                                .config
                                .excluded
                                .iter()
                                .any(|item| same_app_path(&item.path, &app.path))
                            {
                                self.status = Some(format!("{name} 已在排除列表中"));
                            } else if self.config.excluded.len() < MAX_EXCLUDED_APPS {
                                self.config.excluded.push(app);
                                self.applied(&format!("已排除 {name}"));
                            }
                        }
                        PickPurpose::Profile => {
                            if let Some(profile) = self.config.app_profile(&app.path) {
                                self.set_scope(Some(profile.path.clone()));
                                self.status = Some(format!("正在编辑 {name} 的专用绑定"));
                            } else if self.config.app_profiles.len() < MAX_APP_PROFILES {
                                self.config.app_profiles.push(AppProfile {
                                    path: app.path.clone(),
                                    bindings: Default::default(),
                                });
                                self.set_scope(Some(app.path));
                                self.applied(&format!(
                                    "已添加 {name}，现在可选择手势设置专用快捷键"
                                ));
                            }
                        }
                    }
                }
                Event::Picked(..) => {}
                Event::Status(text) => {
                    self.runtime_status = Some(text);
                    if self.picking.is_none() {
                        self.status = None;
                    }
                }
                Event::PickCancelled(purpose) if self.picking == Some(purpose) => {
                    self.picking = None;
                    self.status = Some("已取消选择窗口".to_owned());
                }
                Event::PickCancelled(_) => {}
            }
        }
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("huaji_navigation")
            .exact_width(153.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(RAIL)
                    .inner_margin(egui::Margin::symmetric(12, 20)),
            )
            .show(ctx, |ui| {
                ui.set_width(129.0);
                let (mark, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                ui.painter().rect_filled(mark, 8, BLUE);
                let p = mark.min;
                let mark_points = [
                    p + vec2(9.0, 12.0),
                    p + vec2(9.0, 26.0),
                    p + vec2(19.0, 26.0),
                    p + vec2(28.0, 12.0),
                ];
                draw_ink(
                    ui.painter(),
                    &mark_points,
                    Stroke::new(2.0_f32, SHEET),
                    true,
                );
                ui.add_space(1.0);
                ui.label(RichText::new("划迹").size(25.0).strong());
                hint(ui, "鼠标手势");
                ui.add_space(23.0);

                for page in [
                    Page::Library,
                    Page::Appearance,
                    Page::Exclusions,
                    Page::Settings,
                ] {
                    let active = self.page == page;
                    let response = ui
                        .push_id(page.name(), |ui| {
                            let (rect, response) = ui.allocate_exact_size(
                                vec2(ui.available_width(), 39.0),
                                Sense::click(),
                            );
                            if active || response.hovered() || response.has_focus() {
                                ui.painter().rect_filled(
                                    rect,
                                    5,
                                    if active { SHEET } else { BLUE_WASH },
                                );
                            }
                            if active {
                                let bar = Rect::from_min_size(
                                    rect.left_center() + vec2(0.0, -9.0),
                                    vec2(3.0, 18.0),
                                );
                                ui.painter().rect_filled(bar, 1, BLUE);
                            }
                            if response.has_focus() {
                                ui.painter().rect_stroke(
                                    rect,
                                    5,
                                    Stroke::new(1.0_f32, BLUE),
                                    StrokeKind::Inside,
                                );
                            }
                            let center = rect.left_center() + vec2(21.0, 0.0);
                            let color = if active { BLUE } else { MUTED };
                            nav_icon(ui.painter(), center, page, color);
                            ui.painter().text(
                                rect.left_center() + vec2(36.0, 0.0),
                                Align2::LEFT_CENTER,
                                page.name(),
                                FontId::proportional(14.0),
                                if active { BLUE } else { INK },
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::SelectableLabel,
                                    true,
                                    active,
                                    page.name(),
                                )
                            });
                            response
                        })
                        .inner
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if response.clicked() && !active {
                        self.page = page;
                        self.capture.stop();
                        self.capture_feedback = None;
                        if page == Page::Settings {
                            self.refresh_startup();
                        }
                        if self.picking.is_some() {
                            self.cancel_pick();
                        }
                        self.confirm_delete = false;
                        self.rename = None;
                        self.restore_choices = None;
                        if let Some(recording) = &mut self.recording {
                            recording.pad.interrupt();
                        }
                        self.test_pad.interrupt();
                        self.test_result = None;
                    }
                }
            });
    }

    fn footer(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("huaji_footer")
            .exact_height(43.0)
            .frame(
                egui::Frame::new()
                    .fill(PAPER)
                    .inner_margin(egui::Margin::symmetric(22, 0)),
            )
            .show(ctx, |ui| {
                rule(ui);
                ui.horizontal(|ui| {
                    let (label, color) = if self.ctl.is_none() {
                        ("手势服务不可用", RED)
                    } else if self.picking.is_some() {
                        ("正在选择窗口", BLUE)
                    } else if self.config.enabled {
                        ("手势已启用", GREEN)
                    } else {
                        ("手势已暂停", MUTED)
                    };
                    let (dot, _) = ui.allocate_exact_size(vec2(7.0, 26.0), Sense::hover());
                    ui.painter().circle_filled(dot.center(), 3.5, color);
                    let state = ui.label(RichText::new(label).size(12.0).color(color));
                    if let Some(details) =
                        self.runtime_error.as_ref().or(self.runtime_status.as_ref())
                    {
                        state.on_hover_text(details);
                    }

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if let Some(error) = self.save_error.clone() {
                            if ui.small_button("重试保存").clicked() {
                                self.save_now();
                            }
                            ui.label(
                                RichText::new("更改已应用，但未写入配置")
                                    .size(12.0)
                                    .color(RED),
                            )
                            .on_hover_text(error);
                        } else if self.pending_save.is_some() {
                            hint(ui, "正在保存…");
                        } else if let Some(status) =
                            self.status.as_deref().or(self.runtime_status.as_deref())
                        {
                            ui.add(
                                egui::Label::new(RichText::new(status).size(12.0).color(MUTED))
                                    .truncate(),
                            )
                            .on_hover_text(status);
                        } else {
                            hint(ui, "设置会保存到本机");
                        }
                    });
                });
            });
    }

    fn page_header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.page.name()).size(30.0).strong());
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .checkbox(&mut self.config.enabled, "启用手势")
                    .on_hover_text("关闭后暂停所有手势，不会清除设置")
                    .changed()
                {
                    self.applied(if self.config.enabled {
                        "已启用手势"
                    } else {
                        "已暂停手势"
                    });
                }
            });
        });
        hint(ui, self.page.subtitle());
        ui.add_space(9.0);
        rule(ui);
        if let Some(error) = &self.runtime_error {
            ui.add_space(4.0);
            ui.label(RichText::new(error).size(12.0).color(RED));
        }
        ui.add_space(10.0);
    }

    fn library(&mut self, ui: &mut Ui) {
        self.scope_bar(ui);
        let width = ui.available_width();
        if width >= 548.0 {
            // The binding editor stays put when you scroll through the gesture catalog.
            let inspector = (width * 0.40_f32).clamp(228.0, 284.0);
            let gap = 20.0;
            let library_width = width - inspector - gap;
            let height = ui.available_height().max(0.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    vec2(library_width, height),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(library_width);
                        ui.spacing_mut().item_spacing.x = 10.0;
                        self.library_toolbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("gesture_catalog")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add_enabled_ui(self.recording.is_none(), |ui| {
                                    self.gesture_cards(ui)
                                });
                            });
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(inspector, height),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(inspector);
                        ui.spacing_mut().item_spacing.x = 10.0;
                        egui::ScrollArea::vertical()
                            .id_salt("binding_inspector")
                            .show(ui, |ui| self.inspector(ui));
                    },
                );
            });
        } else {
            egui::ScrollArea::vertical()
                .id_salt("stacked_library")
                .show(ui, |ui| {
                    if self.recording.is_none() {
                        self.library_toolbar(ui);
                    }
                    if self.recording.is_some() {
                        let inspector = self.inspector(ui);
                        if self.recording.is_none() {
                            inspector.scroll_to_me(Some(Align::Min));
                        }
                    } else {
                        let selected_card = self.gesture_cards(ui);
                        ui.add_space(12.0);
                        let inspector = self.inspector(ui);
                        if selected_card {
                            inspector.scroll_to_me(Some(Align::Min));
                        }
                    }
                });
        }
    }

    fn set_scope(&mut self, path: Option<PathBuf>) {
        self.scope = path;
        self.confirm_remove_profile = false;
        self.reload_binding();
        self.test_result = None;
    }

    fn local_binding(&self, id: &str) -> Option<Option<&str>> {
        if let Some(path) = self.scope.as_deref() {
            self.config
                .app_profile(path)?
                .bindings
                .get(id)
                .map(Option::as_deref)
        } else {
            Some(self.config.bindings.get(id).map(String::as_str))
        }
    }

    fn reload_binding(&mut self) {
        self.capture.stop();
        self.capture_feedback = None;
        self.binding_edited = false;
        self.binding = self
            .selected
            .as_deref()
            .and_then(|id| self.config.effective_binding(id, self.scope.as_deref()))
            .unwrap_or_default()
            .to_owned();
    }

    fn blocked_scope(&self) -> bool {
        self.scope.as_ref().is_some_and(|path| {
            self.config
                .excluded
                .iter()
                .any(|item| same_app_path(&item.path, path))
        })
    }

    fn scope_bar(&mut self, ui: &mut Ui) {
        let scope = self.scope.clone();
        let label = scope
            .as_deref()
            .map(executable_name)
            .unwrap_or_else(|| "通用快捷键".into());
        let selecting = self.picking == Some(PickPurpose::Profile);
        let mut next = None;
        let mut pick = false;
        let mut remove = false;
        egui::Frame::new()
            .fill(RAIL)
            .corner_radius(6)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("绑定范围").strong());
                    egui::ComboBox::from_id_salt("binding_scope")
                        .selected_text(label.as_ref())
                        .width(180.0)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(scope.is_none(), "通用快捷键").clicked() {
                                next = Some(None);
                            }
                            for profile in &self.config.app_profiles {
                                let chosen = scope
                                    .as_ref()
                                    .is_some_and(|p| same_app_path(p, &profile.path));
                                if ui
                                    .selectable_label(
                                        chosen,
                                        executable_name(&profile.path).as_ref(),
                                    )
                                    .on_hover_text(profile.path.to_string_lossy())
                                    .clicked()
                                {
                                    next = Some(Some(profile.path.clone()));
                                }
                            }
                        })
                        .response
                        .on_hover_text(
                            scope
                                .as_deref()
                                .map(|p| p.to_string_lossy())
                                .unwrap_or_else(|| "未单独设置时使用通用快捷键".into()),
                        );
                    if selecting {
                        if ui.button("取消选窗").clicked() {
                            self.cancel_pick();
                        }
                    } else {
                        pick = ui
                            .add_enabled(
                                self.ctl.is_some()
                                    && self.config.app_profiles.len() < MAX_APP_PROFILES,
                                egui::Button::new("从窗口添加应用"),
                            )
                            .clicked();
                        if scope.is_some() {
                            if self.confirm_remove_profile {
                                remove = ui
                                    .button(RichText::new("确认移除应用绑定").color(RED))
                                    .clicked();
                                if ui.button("取消").clicked() {
                                    self.confirm_remove_profile = false;
                                }
                            } else if ui.small_button("移除应用绑定").clicked() {
                                self.confirm_remove_profile = true;
                            }
                        }
                    }
                });
                if selecting {
                    hint(ui, "将鼠标移到目标窗口，见蓝框后左键确认；Esc 取消。");
                    if let Some(status) = &self.runtime_status {
                        hint(ui, status);
                    }
                } else if self.confirm_remove_profile {
                    hint(ui, "会删除此应用的全部专用覆盖，之后使用通用快捷键。");
                } else if self.blocked_scope() {
                    ui.label(
                        RichText::new("此应用在排除列表中，移除排除规则后才会执行绑定。")
                            .color(RED),
                    );
                } else if scope.is_some() {
                    hint(ui, "只修改此应用的快捷键；没有专用设置的手势继承通用绑定。");
                } else {
                    hint(ui, "设定默认快捷键；应用有专用设置时优先使用它。");
                }
            });
        if let Some(next) = next {
            if selecting {
                self.cancel_pick();
            }
            self.set_scope(next);
        } else if pick {
            self.start_pick(PickPurpose::Profile);
        } else if remove {
            if let Some(path) = scope {
                self.config
                    .app_profiles
                    .retain(|p| !same_app_path(&p.path, &path));
                self.set_scope(None);
                self.applied("已移除此应用的专用绑定");
            }
        }
    }

    fn card_binding(&self, id: &str) -> &str {
        if self.scope.is_some() && self.local_binding(id) == Some(None) {
            return "此应用禁用";
        }
        self.config
            .effective_binding(id, self.scope.as_deref())
            .unwrap_or("未绑定")
    }

    fn library_toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            section(ui, "内置手势");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled_ui(
                        self.recording.is_none() && self.config.custom.len() < MAX_CUSTOM_GESTURES,
                        |ui| primary(ui, "录制新手势").clicked(),
                    )
                    .inner
                {
                    self.capture.stop();
                    self.capture_feedback = None;
                    self.recording = Some(Recording::default());
                    self.confirm_delete = false;
                }
            });
        });
        let mut restore = false;
        ui.horizontal_wrapped(|ui| {
            if self.recording.is_none() && ui.small_button("试划识别").clicked() {
                self.capture.stop();
                self.test_pad = InkPad::default();
                self.test_result = None;
                self.show_trial = true;
                ui.ctx().request_repaint();
            }
            if !self.config.hidden_presets.is_empty() && self.recording.is_none() {
                restore = ui
                    .small_button(format!(
                        "恢复已删除预设（{}）",
                        self.config.hidden_presets.len()
                    ))
                    .clicked();
            }
        });
        if restore {
            self.capture.stop();
            self.restore_choices = Some(
                gesture::PRESETS
                    .iter()
                    .filter(|p| self.config.hidden_presets.contains(p.id))
                    .map(|p| {
                        (
                            p,
                            self.config
                                .custom
                                .iter()
                                .any(|g| gesture::conflicts_with_preset(&g.shape, p)),
                        )
                    })
                    .collect(),
            );
            self.restore_feedback = None;
        }
    }

    // Reports selection so the inspector can be scrolled into view in the stacked layout.
    fn gesture_cards(&mut self, ui: &mut Ui) -> bool {
        let gap = ui.spacing().item_spacing.x;
        let width = ui.available_width();
        let columns = (((width + gap) / (110.0 + gap)).floor() as usize).clamp(1, 4);
        let tile_width = ((width - (columns - 1) as f32 * gap) / columns as f32).floor();
        let mut picked = None;
        let visible: Vec<_> = gesture::PRESETS
            .iter()
            .filter(|p| self.config.preset_visible(p.id))
            .collect();
        if visible.is_empty() {
            hint(
                ui,
                "内置手势已全部删除，可从上方恢复。\n自定义手势不受影响。",
            );
        }
        for row in visible.chunks(columns) {
            ui.horizontal(|ui| {
                for preset in row {
                    if gesture_card(
                        ui,
                        preset.id,
                        self.config.gesture_name(preset.id).unwrap_or(preset.name),
                        preset.shape,
                        self.card_binding(preset.id),
                        self.selected.as_deref() == Some(preset.id),
                        tile_width,
                    )
                    .clicked()
                    {
                        picked = Some(preset.id.to_owned());
                    }
                }
            });
        }
        ui.add_space(10.0);
        rule(ui);
        section(ui, "自定义手势");
        if self.config.custom.is_empty() {
            hint(
                ui,
                "还没有自定义手势。点击「录制新手势」，画下你常用的一笔。",
            );
        } else {
            for row in self.config.custom.chunks(columns) {
                ui.horizontal(|ui| {
                    for custom in row {
                        if gesture_card(
                            ui,
                            &custom.id,
                            &custom.name,
                            &custom.shape,
                            self.card_binding(&custom.id),
                            self.selected.as_deref() == Some(custom.id.as_str()),
                            tile_width,
                        )
                        .clicked()
                        {
                            picked = Some(custom.id.clone());
                        }
                    }
                });
            }
        }
        if let Some(id) = picked {
            self.select(id);
            true
        } else {
            false
        }
    }

    fn select(&mut self, id: String) {
        self.set_selection(Some(id));
    }

    fn set_selection(&mut self, id: Option<String>) {
        self.selected = id;
        self.reload_binding();
        self.confirm_delete = false;
        self.rename = None;
        self.recording = None;
    }

    fn inspector(&mut self, ui: &mut Ui) -> Response {
        sheet()
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if self.recording.is_some() {
                    self.record_editor(ui);
                } else {
                    self.binding_editor(ui);
                }
            })
            .response
    }

    fn binding_editor(&mut self, ui: &mut Ui) {
        hint(ui, "快捷键绑定");
        let Some(id) = self.selected.clone() else {
            ui.label("选中一张手势图查看绑定。");
            return;
        };
        let preset = gesture::PRESETS.iter().find(|item| item.id == id);
        let Some(name) = self.config.gesture_name(&id).map(str::to_owned) else {
            return;
        };
        let Some(shape) = preset.map(|item| item.shape).or_else(|| {
            self.config
                .custom
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.shape.as_slice())
        }) else {
            return;
        };
        ui.label(RichText::new(&name).size(21.0).strong());
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 96.0), Sense::hover());
        paper_grid(ui.painter(), rect);
        let points = fit_points(shape, rect.shrink2(vec2(23.0, 18.0)));
        draw_ink(ui.painter(), &points, Stroke::new(3.8_f32, BLUE), true);
        ui.add_space(7.0);
        ui.label(RichText::new("触发快捷键").strong());
        let capturing = self.capture.active();
        let scoped = self.scope.is_some();
        let local = self.local_binding(&id);
        let inherited = scoped && local.is_none();
        let disabled = scoped && local == Some(None);
        let dirty = self.binding_edited && !self.binding.is_empty();
        let mut disabled_now = false;
        let mut inherit_now = false;
        if scoped {
            let source = if inherited {
                "继承通用"
            } else if disabled {
                "已在此应用停用"
            } else {
                "应用专用"
            };
            hint(ui, source);
        }
        egui::Frame::new()
            .fill(if capturing { BLUE_WASH } else { PAPER })
            .stroke(Stroke::new(1.0_f32, if capturing { BLUE } else { RULE }))
            .corner_radius(5)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if capturing {
                    ui.label(RichText::new("请按下快捷键…").strong().color(BLUE));
                } else if self.binding.is_empty() {
                    hint(
                        ui,
                        if disabled {
                            "此应用不执行"
                        } else {
                            "未绑定"
                        },
                    );
                } else {
                    ui.horizontal_wrapped(|ui| {
                        for key in self.binding.split('+') {
                            egui::Frame::new()
                                .fill(SHEET)
                                .corner_radius(3)
                                .stroke(Stroke::new(1.0_f32, RULE))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(key).monospace());
                                });
                        }
                    });
                }
            });
        if capturing {
            hint(ui, "按住修饰键，再按一个主键。按 Esc 取消。");
        } else if let Some((text, color)) = &self.capture_feedback {
            ui.label(RichText::new(text).size(12.0).color(*color));
        } else if dirty {
            hint(ui, "点击「应用绑定」后生效。");
        } else {
            hint(ui, "无需输入文字，可直接按键录入。");
        }
        let default_key = (!scoped)
            .then(|| preset.map(|item| item.default_key))
            .flatten()
            .filter(|key| !key.is_empty());
        let mut record = false;
        let mut cancel = false;
        let mut apply = false;
        let mut clear = false;
        ui.horizontal_wrapped(|ui| {
            if capturing {
                cancel = ui.button("取消录入").clicked();
            } else {
                record = ui
                    .add_enabled(self.hwnd != 0, egui::Button::new("录入快捷键"))
                    .clicked();
                if dirty {
                    apply = primary(ui, "应用绑定").clicked();
                }
                if scoped {
                    if !inherited {
                        inherit_now = ui.button("恢复继承").clicked();
                    }
                    if !disabled {
                        disabled_now = ui.button("仅在此应用停用").clicked();
                    }
                } else if local.flatten().is_some() {
                    clear = ui.button("解除绑定").clicked();
                }
            }
        });
        if record {
            self.capture_feedback = self.capture.start(self.hwnd).err().map(|e| (e, RED));
            ui.ctx().request_repaint();
        } else if cancel {
            self.capture.stop();
            self.capture_feedback = Some(("已取消录入，原绑定未改变。".into(), MUTED));
        }
        if let Some(default) = default_key {
            if ui
                .add_enabled(
                    !capturing && self.binding != default,
                    egui::Button::new("填入默认值").small(),
                )
                .on_hover_text(default)
                .clicked()
            {
                self.binding_edited =
                    self.config.bindings.get(&id).map(String::as_str) != Some(default);
                self.binding = default.to_owned();
                self.capture_feedback = None;
            }
        }
        if let Some(path) = &self.scope {
            if apply || inherit_now || disabled_now {
                if let Some(profile) = self
                    .config
                    .app_profiles
                    .iter_mut()
                    .find(|p| same_app_path(&p.path, path))
                {
                    let status = if inherit_now {
                        profile.bindings.remove(&id);
                        "已恢复继承通用绑定"
                    } else if disabled_now {
                        profile.bindings.insert(id.clone(), None);
                        "已在此应用停用该手势"
                    } else {
                        profile
                            .bindings
                            .insert(id.clone(), Some(self.binding.clone()));
                        "已保存应用专用绑定"
                    };
                    self.reload_binding();
                    self.applied(status);
                }
            }
        } else if clear || apply {
            let status = if clear {
                self.config.bindings.remove(&id);
                "已解除通用绑定"
            } else {
                self.config
                    .bindings
                    .insert(id.clone(), self.binding.clone());
                "已应用通用快捷键绑定"
            };
            self.reload_binding();
            self.applied(status);
        }

        if !capturing && !record {
            ui.add_space(6.0);
            rule(ui);
            if self.confirm_delete {
                hint(
                    ui,
                    if preset.is_some() {
                        "从所有范围删除此预设及其绑定。之后可恢复形状，但不会恢复绑定。"
                    } else {
                        "从所有范围删除此手势及其绑定？"
                    },
                );
                let mut remove = false;
                ui.horizontal_wrapped(|ui| {
                    remove = ui.button(RichText::new("确认删除").color(RED)).clicked();
                    if ui.button("取消").clicked() {
                        self.confirm_delete = false;
                    }
                });
                if remove {
                    if preset.is_some() {
                        self.config.delete_preset(&id);
                    } else {
                        self.config.custom.retain(|item| item.id != id);
                        self.config.remove_gesture_bindings(&id);
                    }
                    self.set_selection(initial_selection(&self.config));
                    self.applied(&format!("已删除「{name}」"));
                }
            } else {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("重命名").clicked() {
                        self.rename = Some(RenameDraft {
                            id: id.clone(),
                            name,
                            error: None,
                        });
                    }
                    let label = if preset.is_some() {
                        "删除内置手势"
                    } else {
                        "删除此手势"
                    };
                    if ui.button(RichText::new(label).color(RED)).clicked() {
                        self.confirm_delete = true;
                    }
                });
            }
        }
    }

    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(draft) = &mut self.rename else {
            return;
        };
        let response = egui::Modal::new(egui::Id::new("rename_gesture")).show(ctx, |ui| {
            ui.set_width(320.0);
            section(ui, "重命名手势");
            hint(ui, "这个名称会显示在手势库和触发提示中。");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut draft.name)
                    .id_salt("gesture_name_field")
                    .char_limit(MAX_GESTURE_NAME_CHARS)
                    .desired_width(ui.available_width())
                    .hint_text("输入手势名称"),
            );
            if edit.changed() {
                draft.error = None;
            }
            if let Some(error) = &draft.error {
                ui.label(RichText::new(error).size(12.0).color(RED));
            }
            let mut save = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let mut cancel = false;
            ui.horizontal_wrapped(|ui| {
                save |= primary(ui, "保存名称").clicked();
                cancel = ui.button("取消").clicked();
            });
            (save, cancel)
        });
        let (save, cancel) = response.inner;
        if save {
            match self.config.rename_gesture(&draft.id, &draft.name) {
                Ok(()) => {
                    self.rename = None;
                    self.applied("已更新手势名称");
                }
                Err(error) => draft.error = Some(error),
            }
        } else if cancel || response.should_close() {
            self.rename = None;
        }
    }

    fn restore_dialog(&mut self, ctx: &egui::Context) {
        let Some(choices) = &mut self.restore_choices else {
            return;
        };
        let response = egui::Modal::new(egui::Id::new("restore_presets")).show(ctx, |ui| {
            ui.set_width(355.0);
            section(ui, "恢复已删除的内置手势");
            hint(ui, "恢复只会把预设加回手势库，不会重新绑定快捷键。");
            if let Some(text) = &self.restore_feedback {
                hint(ui, text);
            }
            let mut restore = None;
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    for (preset, conflict) in choices.iter() {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(!*conflict, egui::Button::new("恢复"))
                                .clicked()
                            {
                                restore = Some(preset.id);
                            }
                            ui.label(preset.name);
                            if *conflict {
                                hint(ui, "与现有自定义手势冲突");
                            }
                        });
                    }
                });
            (restore, ui.button("完成").clicked())
        });
        let (restore, close) = response.inner;
        if let Some(id) = restore.filter(|id| self.config.restore_preset(id)) {
            choices.retain(|(preset, _)| preset.id != id);
            self.select(id.to_owned());
            self.applied("已恢复预设，未重新绑定快捷键");
            self.restore_feedback = Some("已恢复一个预设。".into());
        }
        if close || self.config.hidden_presets.is_empty() || response.should_close() {
            self.restore_choices = None;
        }
    }

    fn record_editor(&mut self, ui: &mut Ui) {
        let Some(rec) = &mut self.recording else {
            return;
        };
        section(ui, "录制新手势");
        hint(ui, "在画板内按住左键或右键，连续画一笔后松开。");
        ui.label("手势名称");
        ui.add(
            egui::TextEdit::singleline(&mut rec.name)
                .char_limit(MAX_GESTURE_NAME_CHARS)
                .desired_width(ui.available_width())
                .hint_text("例如 返回首页"),
        );
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 185.0), Sense::drag());
        let response = response.on_hover_cursor(egui::CursorIcon::Crosshair);
        let change = rec.pad.capture(ui, rect, &response);
        match change {
            PadChange::Finished => {
                rec.cleaned = Some(gesture::clean_recording(&rec.pad.points).and_then(|shape| {
                    let preset_conflict = gesture::PRESETS
                        .iter()
                        .filter(|p| self.config.preset_visible(p.id))
                        .any(|p| gesture::conflicts_with_preset(&shape, p));
                    let custom_conflict = self
                        .config
                        .custom
                        .iter()
                        .any(|g| gesture::similar_templates(&shape, &g.shape));
                    if preset_conflict || custom_conflict {
                        Err("与已有手势太相似，请画一个不同的形状。")
                    } else {
                        Ok(shape)
                    }
                }));
            }
            PadChange::Drawing => rec.cleaned = None,
            PadChange::Idle => {}
        }
        paper_grid(ui.painter(), rect);
        if rec.pad.points.is_empty() {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "在这里画一笔",
                FontId::proportional(14.0),
                MUTED,
            );
        } else {
            let points = pad_points(&rec.pad.points, rect);
            draw_ink(
                &ui.painter().with_clip_rect(rect),
                &points,
                Stroke::new(3.4_f32, BLUE),
                rec.pad.active.is_none(),
            );
        }
        match &rec.cleaned {
            Some(Err(error)) => {
                let message = error.replace("松开右键", "松开鼠标");
                ui.label(RichText::new(message).size(12.0).color(RED));
            }
            Some(Ok(_)) => {
                ui.label(
                    RichText::new("轨迹有效，可以保存。")
                        .size(12.0)
                        .color(GREEN),
                );
            }
            None if rec.pad.active.is_some() => {
                hint(ui, "松开鼠标完成录制。");
            }
            None => {
                hint(ui, "录制后可直接编辑快捷键绑定。");
            }
        }
        let name = rec.name.trim();
        let validation = validate_gesture_name(name);
        if !name.is_empty() {
            if let Err(error) = &validation {
                ui.label(RichText::new(error).size(12.0).color(RED));
            }
        }
        let ready =
            validation.is_ok() && matches!(rec.cleaned, Some(Ok(_))) && rec.pad.active.is_none();
        let mut save = false;
        let mut cancel = false;
        let mut clear = false;
        ui.horizontal_wrapped(|ui| {
            save = ui
                .add_enabled_ui(ready, |ui| primary(ui, "保存手势").clicked())
                .inner;
            clear = ui
                .add_enabled(!rec.pad.points.is_empty(), egui::Button::new("重画"))
                .clicked();
            cancel = ui.button("取消").clicked();
        });
        if save {
            let name = name.to_owned();
            if let Some(Ok(shape)) = rec.cleaned.take() {
                let id = self.new_gesture_id();
                self.config.custom.push(CustomGesture {
                    id: id.clone(),
                    name,
                    shape,
                });
                self.select(id);
                self.applied("已保存自定义手势，可为它绑定快捷键");
            }
        } else if cancel {
            self.recording = None;
        } else if clear {
            rec.pad = InkPad::default();
            rec.cleaned = None;
        }
    }

    fn new_gesture_id(&self) -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        for sequence in 0u32.. {
            let candidate = format!("custom-{stamp}-{sequence}");
            if !self.config.custom.iter().any(|item| item.id == candidate)
                && !gesture::PRESETS.iter().any(|item| item.id == candidate)
                && !self.config.bindings.contains_key(&candidate)
            {
                return candidate;
            }
        }
        unreachable!("ran out of custom gesture IDs")
    }

    fn appearance(&mut self, ui: &mut Ui) {
        let changed = sheet()
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let mut reset = false;
                ui.horizontal(|ui| {
                    section(ui, "笔迹设置");
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        reset = ui.button("恢复默认").clicked();
                    });
                });
                if reset {
                    self.config.trail = Trail::default();
                }
                let trail = &mut self.config.trail;
                let mut changed = reset | ui.checkbox(&mut trail.enabled, "显示手势轨迹").changed();
                ui.add_space(4.0);
                egui::Grid::new("trail_controls")
                    .num_columns(2)
                    .spacing(vec2(18.0, 10.0))
                    .show(ui, |ui| {
                        ui.label("颜色");
                        changed |= ui.color_edit_button_srgb(&mut trail.color).changed();
                        ui.end_row();
                        ui.label("线宽");
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut trail.width, 2.0..=20.0)
                                    .fixed_decimals(1)
                                    .suffix(" px"),
                            )
                            .changed();
                        ui.end_row();
                        ui.label("不透明度");
                        let mut percent = trail.opacity * 100.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut percent, 0.0..=100.0)
                                    .fixed_decimals(0)
                                    .suffix("%"),
                            )
                            .changed()
                        {
                            trail.opacity = percent / 100.0;
                            changed = true;
                        }
                        ui.end_row();
                        ui.label("阴影");
                        changed |= ui.checkbox(&mut trail.shadow, "加深轨迹边缘").changed();
                        ui.end_row();
                    });
                ui.add_space(4.0);
                changed |= ui
                    .checkbox(&mut trail.high_refresh, "高刷新率轨迹")
                    .changed();
                hint(ui, "仅在划动时更新；大范围轨迹会自动降频。保留抗锯齿。");
                changed
            })
            .inner;
        if changed {
            self.update_runtime();
            self.status = Some("已更新轨迹外观".to_owned());
            self.pending_save = Some(Instant::now() + SAVE_DELAY);
            self.save_error = None;
            ui.ctx().request_repaint_after(SAVE_DELAY);
        }

        ui.add_space(4.0);
        sheet().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section(ui, "触发提示");
            if ui
                .checkbox(&mut self.config.show_gesture_name, "触发后显示手势名称")
                .changed()
            {
                self.applied(if self.config.show_gesture_name {
                    "已开启手势名称提示"
                } else {
                    "已关闭手势名称提示"
                });
            }
            hint(
                ui,
                "快捷键发送成功后，名称会在鼠标附近短暂显示；不抢占窗口焦点。",
            );
        });
        ui.add_space(12.0);
        self.trial_board(ui);
    }

    fn trial_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_trial {
            return;
        }
        let response = egui::Modal::new(egui::Id::new("gesture_trial")).show(ctx, |ui| {
            ui.set_width(490.0);
            self.trial_board(ui);
            ui.button("完成试划").clicked()
        });
        if response.inner || response.should_close() {
            self.show_trial = false;
            self.test_pad.interrupt();
        }
    }

    fn trial_board(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            section(ui, "试画板");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.test_pad.points.is_empty(),
                        egui::Button::new("恢复示例"),
                    )
                    .clicked()
                {
                    self.test_pad = InkPad::default();
                    self.test_result = None;
                }
            });
        });
        hint(
            ui,
            "按住左键或右键试划，松开后查看识别结果。这里不会发送快捷键。",
        );
        let trail = &self.config.trail;
        if !trail.enabled || trail.opacity == 0.0 {
            hint(ui, "笔迹已隐藏，仍可测试识别。");
        }
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 176.0), Sense::drag());
        let response = response.on_hover_cursor(egui::CursorIcon::Crosshair);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "试画区"));
        if let Some(path) = self.scope.as_deref() {
            hint(
                ui,
                &format!("试划按 {} 的绑定显示结果。", executable_name(path)),
            );
            if self.blocked_scope() {
                hint(ui, "此应用在排除列表中；试划只显示配置，实际不会执行。");
            }
        }
        match self.test_pad.capture(ui, rect, &response) {
            PadChange::Finished => {
                self.test_result = Some(TrialResult::check(
                    &self.config,
                    &self.test_pad.points,
                    self.scope.as_deref(),
                ))
            }
            PadChange::Drawing => self.test_result = None,
            PadChange::Idle => {}
        }
        paper_grid(ui.painter(), rect);
        if trail.enabled {
            let points = if self.test_pad.points.is_empty() {
                let example = [
                    Point::new(0.0, 0.0),
                    Point::new(0.0, 0.55),
                    Point::new(0.78, 0.55),
                    Point::new(1.23, 0.12),
                ];
                fit_points(&example, rect.shrink2(vec2(45.0, 44.0)))
            } else {
                pad_points(&self.test_pad.points, rect)
            };
            paint_trail(&ui.painter().with_clip_rect(rect), &points, trail);
        }
        if let Some(result) = &self.test_result {
            result.show(ui);
        }
    }

    fn refresh_startup(&mut self) {
        match startup::status() {
            Ok(state) => {
                self.startup_state = Some(state);
                self.startup_error = None;
            }
            Err(error) => {
                self.startup_state = None;
                self.startup_error = Some(error);
            }
        }
    }

    fn change_startup(&mut self, enabled: bool) {
        let error = startup::set_enabled(enabled).err();
        self.refresh_startup();
        if error.is_some() {
            self.startup_error = error;
        }
    }

    fn start_pick(&mut self, purpose: PickPurpose) {
        if let Some(ctl) = &self.ctl {
            ctl.pick_window(purpose);
            self.capture.stop();
            self.picking = Some(purpose);
            self.status = None;
            self.runtime_status = None;
        }
    }

    fn cancel_pick(&mut self) {
        if let Some(ctl) = &self.ctl {
            ctl.cancel_pick();
        }
        self.picking = None;
        self.status = Some("已取消选择窗口".into());
    }

    fn settings(&mut self, ui: &mut Ui) {
        sheet().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section(ui, "登录后启动");
            hint(
                ui,
                "仅对当前 Windows 用户生效。登录后驻留系统托盘，不打开设置窗口。",
            );
            match self.startup_state {
                Some(startup::State::On | startup::State::Off) => {
                    let mut enabled = self.startup_state == Some(startup::State::On);
                    if ui
                        .checkbox(&mut enabled, "随 Windows 登录启动划迹")
                        .changed()
                    {
                        self.change_startup(enabled);
                    }
                }
                Some(startup::State::Outdated) => {
                    ui.label(
                        RichText::new("自启指向了其他位置。移动 Huaji.exe 后，请更新启动路径。")
                            .color(RED),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if primary(ui, "使用当前位置").clicked() {
                            self.change_startup(true);
                        }
                        if ui.button("关闭自启").clicked() {
                            self.change_startup(false);
                        }
                    });
                }
                None => {
                    if ui.button("重试读取启动设置").clicked() {
                        self.refresh_startup();
                    }
                }
            }
            if let Some(error) = &self.startup_error {
                ui.label(RichText::new(error).size(12.0).color(RED));
            }
            hint(ui, "若 Windows「启动应用」中已禁用划迹，请在那里重新启用。");
        });
        ui.add_space(4.0);
        sheet().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section(ui, "备份与迁移");
            hint(
                ui,
                "备份包含通用和应用专用快捷键、自定义手势、轨迹外观及排除列表，不包含登录自启。",
            );
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(self.hwnd != 0, |ui| {
                    if primary(ui, "导出配置").clicked() {
                        self.export_config();
                    }
                    if ui.button("导入配置").clicked() {
                        self.choose_import();
                    }
                });
            });
            if let Some((msg, color)) = &self.transfer_feedback {
                ui.label(RichText::new(msg).size(12.0).color(*color));
            }
            hint(
                ui,
                "排除规则按程序完整路径匹配；换电脑后，如果安装路径不同，请重新选窗添加。",
            );
        });
    }

    fn export_config(&mut self) {
        match file_dialog::save(self.hwnd) {
            Ok(Some(path)) => {
                self.transfer_feedback = Some(match self.config.export(&path) {
                    Ok(()) => (format!("已导出：{}", path.display()), GREEN),
                    Err(e) => (e, RED),
                });
            }
            Ok(None) => {}
            Err(e) => self.transfer_feedback = Some((e, RED)),
        }
    }

    fn choose_import(&mut self) {
        match file_dialog::open(self.hwnd) {
            Ok(Some(path)) => match Config::import(&path) {
                Ok(config) => {
                    self.transfer_feedback = None;
                    self.pending_import = Some(PendingImport { path, config });
                }
                Err(e) => {
                    self.transfer_feedback = Some((format!("导入失败，原设置未改变：{e}"), RED))
                }
            },
            Ok(None) => {}
            Err(e) => self.transfer_feedback = Some((e, RED)),
        }
    }

    fn import_dialog(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending_import else {
            return;
        };
        let response = egui::Modal::new(egui::Id::new("confirm_import")).show(ctx, |ui| {
            ui.set_width(366.0);
            section(ui, "用备份替换当前配置？");
            ui.add(
                egui::Label::new(
                    pending
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy(),
                )
                .truncate(),
            )
            .on_hover_text(pending.path.to_string_lossy());
            ui.label(format!(
                "{} 个通用绑定，{} 个应用配置，{} 个自定义手势，{} 个排除应用。",
                pending.config.bindings.len(),
                pending.config.app_profiles.len(),
                pending.config.custom.len(),
                pending.config.excluded.len()
            ));
            hint(
                ui,
                "导入会替换手势和外观设置。需要保留当前配置时，请先取消并导出备份。",
            );
            ui.horizontal_wrapped(|ui| {
                let apply = primary(ui, "替换配置").clicked();
                let cancel = ui.button("取消").clicked();
                (apply, cancel)
            })
            .inner
        });
        let (apply, cancel) = response.inner;
        if apply {
            let Some(pending) = self.pending_import.take() else {
                return;
            };
            // Save first: a write error must not change the active gesture configuration.
            match pending.config.save() {
                Ok(()) => {
                    self.config = pending.config;
                    self.pending_save = None;
                    self.save_error = None;
                    if self.ctl.is_some() {
                        self.runtime_error = None;
                    }
                    if self.picking.is_some() {
                        self.cancel_pick();
                    }
                    self.set_scope(None);
                    self.set_selection(initial_selection(&self.config));
                    self.restore_choices = None;
                    self.test_pad = InkPad::default();
                    self.test_result = None;
                    self.update_runtime();
                    self.status = Some("已导入并应用配置".into());
                    self.transfer_feedback = Some(("已导入并应用配置。".into(), GREEN));
                }
                Err(e) => {
                    self.transfer_feedback =
                        Some((format!("未能保存导入配置，原设置未改变：{e}"), RED))
                }
            }
        } else if cancel || response.should_close() {
            self.pending_import = None;
        }
    }

    fn exclusions(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            section(ui, "排除列表");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if self.picking == Some(PickPurpose::Exclusion) {
                    if ui.button("取消").clicked() {
                        self.cancel_pick();
                    }
                } else if ui
                    .add_enabled_ui(
                        self.ctl.is_some() && self.config.excluded.len() < MAX_EXCLUDED_APPS,
                        |ui| primary(ui, "从窗口添加").clicked(),
                    )
                    .inner
                {
                    self.start_pick(PickPurpose::Exclusion);
                }
            });
        });
        if self.picking.is_some() {
            egui::Frame::new()
                .fill(BLUE_WASH)
                .corner_radius(6)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("将鼠标移到目标窗口上").strong().color(BLUE));
                    hint(ui, "出现吸附框后按左键确认，按 Esc 取消。");
                    if let Some(status) = &self.runtime_status {
                        hint(ui, status);
                    }
                });
            ui.add_space(6.0);
        }
        if self.config.excluded.is_empty() {
            sheet().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add_space(6.0);
                section(ui, "尚未排除任何应用");
                hint(
                    ui,
                    if self.picking.is_some() {
                        "完成选择后，应用会出现在这里。"
                    } else if self.ctl.is_some() {
                        "点击「从窗口添加」，选择一个不使用手势的应用。"
                    } else {
                        "手势服务未运行，暂时无法从窗口添加。"
                    },
                );
                ui.add_space(6.0);
            });
            return;
        }
        let mut remove = None;
        for (index, app) in self.config.excluded.iter().enumerate() {
            let name = executable_name(&app.path);
            let path = app.path.to_string_lossy();
            ui.push_id(index, |ui| {
                sheet().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    // Place the action first so a long executable name cannot push it off screen.
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .button("移除")
                            .on_hover_text(format!("允许在 {name} 中使用手势"))
                            .clicked()
                        {
                            remove = Some(index);
                        }
                        ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(name.as_ref()).strong()).truncate(),
                            )
                            .on_hover_text(path.as_ref());
                        });
                    });
                });
            });
        }
        if let Some(index) = remove {
            let app = self.config.excluded.remove(index);
            self.applied(&format!("已取消排除 {}", executable_name(&app.path)));
        }
    }
}

impl eframe::App for Huaji {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        if ctx.input(|input| input.viewport().close_requested()) {
            self.capture.stop();
            if self.picking.is_some() {
                self.cancel_pick();
            }
            self.pending_import = None;
            self.rename = None;
            self.restore_choices = None;
            self.show_trial = false;
            self.test_pad.interrupt();
            if self.pending_save.is_some() {
                self.save_now();
            }
        }
        if self.picking.is_some() && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.cancel_pick();
        }
        self.sidebar(ctx);
        self.footer(ctx);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(PAPER)
                    .inner_margin(egui::Margin::symmetric(23, 18)),
            )
            .show(ctx, |ui| {
                self.page_header(ui);
                match self.page {
                    Page::Library => self.library(ui),
                    page => {
                        egui::ScrollArea::vertical().id_salt(page.name()).show(
                            ui,
                            |ui| match page {
                                Page::Appearance => self.appearance(ui),
                                Page::Exclusions => self.exclusions(ui),
                                Page::Settings => self.settings(ui),
                                Page::Library => unreachable!(),
                            },
                        );
                    }
                }
            });
        self.import_dialog(ctx);
        self.rename_dialog(ctx);
        self.restore_dialog(ctx);
        self.trial_dialog(ctx);
    }
}

impl Drop for Huaji {
    fn drop(&mut self) {
        if self.pending_save.is_some() {
            self.save_now();
        }
    }
}

fn executable_name(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy())
}

fn sheet() -> egui::Frame {
    egui::Frame::new()
        .fill(SHEET)
        .stroke(Stroke::new(1.0_f32, RULE))
        .corner_radius(7)
        .inner_margin(14)
}

fn section(ui: &mut Ui, text: &str) -> Response {
    ui.label(RichText::new(text).size(17.0).strong())
}

fn hint(ui: &mut Ui, text: &str) -> Response {
    ui.label(RichText::new(text).size(12.0).color(MUTED))
}

fn rule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0_f32, RULE));
}

fn primary(ui: &mut Ui, text: &str) -> Response {
    ui.scope(|ui| {
        let visuals = &mut ui.visuals_mut().widgets;
        for (widget, color, edge) in [
            (&mut visuals.inactive, BLUE, BLUE),
            (
                &mut visuals.hovered,
                Color32::from_rgb(37, 72, 184),
                Color32::from_rgb(19, 42, 108),
            ),
            (
                &mut visuals.active,
                Color32::from_rgb(30, 56, 143),
                Color32::from_rgb(19, 42, 108),
            ),
        ] {
            widget.weak_bg_fill = color;
            widget.bg_stroke = Stroke::new(1.0_f32, edge);
        }
        ui.add(egui::Button::new(RichText::new(text).color(SHEET)))
    })
    .inner
}

fn nav_icon(painter: &egui::Painter, p: Pos2, page: Page, color: Color32) {
    let stroke = Stroke::new(1.5_f32, color);
    match page {
        Page::Library => draw_ink(
            painter,
            &[
                p + vec2(-6.0, -5.0),
                p + vec2(-6.0, 5.0),
                p + vec2(5.0, 5.0),
            ],
            stroke,
            true,
        ),
        Page::Appearance => {
            painter.line_segment([p + vec2(-6.0, 5.0), p + vec2(5.0, -6.0)], stroke);
            painter.line_segment(
                [p + vec2(-2.0, 6.0), p + vec2(6.0, -2.0)],
                Stroke::new(2.0_f32, color),
            );
        }
        Page::Exclusions => {
            painter.rect_stroke(
                Rect::from_center_size(p, vec2(13.0, 11.0)),
                2,
                stroke,
                StrokeKind::Inside,
            );
            painter.line_segment([p + vec2(-3.0, 0.0), p + vec2(3.0, 0.0)], stroke);
        }
        Page::Settings => {
            for (y, x) in [(-4.0, -2.0), (0.0, 3.0), (4.0, 0.0)] {
                painter.line_segment([p + vec2(-6.0, y), p + vec2(6.0, y)], stroke);
                painter.circle_filled(p + vec2(x, y), 1.8, color);
            }
        }
    }
}

fn gesture_card(
    ui: &mut Ui,
    id: &str,
    name: &str,
    shape: &[Point],
    key: &str,
    selected: bool,
    width: f32,
) -> Response {
    ui.push_id(id, |ui| {
        let (rect, response) = ui.allocate_exact_size(vec2(width, 97.0), Sense::click());
        let focus = response.has_focus();
        let hovered = response.hovered();
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(
            rect,
            6,
            if selected || hovered {
                BLUE_WASH
            } else {
                SHEET
            },
        );
        painter.rect_stroke(
            rect,
            6,
            Stroke::new(
                if focus { 2.0_f32 } else { 1.0_f32 },
                if selected || focus || hovered {
                    BLUE
                } else {
                    RULE
                },
            ),
            StrokeKind::Inside,
        );
        let shape_box = Rect::from_min_max(
            rect.min + vec2(20.0, 10.0),
            pos2(rect.right() - 20.0, rect.top() + 53.0),
        );
        let points = fit_points(shape, shape_box);
        draw_ink(&painter, &points, Stroke::new(2.6_f32, BLUE), true);
        card_line(&painter, rect, 66.0, name, 13.0, INK);
        card_line(&painter, rect, 84.0, key, 11.5, MUTED);
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, name)
        });
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{name}\n{key}"))
    })
    .inner
}

fn card_line(painter: &egui::Painter, rect: Rect, y: f32, text: &str, size: f32, color: Color32) {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(FontId::proportional(size), color),
    );
    job.wrap.max_width = (rect.width() - 12.0).max(1.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = painter.layout_job(job);
    painter.galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.top() + y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
}

fn paper_grid(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect, 6, PAPER);
    let painter = painter.with_clip_rect(rect.shrink(3.0));
    let mut y = rect.top() + 12.0;
    while y < rect.bottom() - 8.0 {
        let mut x = rect.left() + 12.0;
        while x < rect.right() - 8.0 {
            painter.circle_filled(pos2(x, y), 0.75, RULE);
            x += 16.0;
        }
        y += 16.0;
    }
}

fn fit_points(shape: &[Point], bounds: Rect) -> Vec<Pos2> {
    let mut min = vec2(f32::INFINITY, f32::INFINITY);
    let mut max = vec2(f32::NEG_INFINITY, f32::NEG_INFINITY);
    for p in shape.iter().filter(|p| p.x.is_finite() && p.y.is_finite()) {
        min.x = min.x.min(p.x);
        min.y = min.y.min(p.y);
        max.x = max.x.max(p.x);
        max.y = max.y.max(p.y);
    }
    if !min.x.is_finite() {
        return Vec::new();
    }
    let extent = max - min;
    let scale = (bounds.width() / extent.x.max(1e-4)).min(bounds.height() / extent.y.max(1e-4));
    let middle = min + extent * 0.5;
    shape
        .iter()
        .filter(|p| p.x.is_finite() && p.y.is_finite())
        .map(|p| bounds.center() + (vec2(p.x, p.y) - middle) * scale)
        .collect()
}

fn draw_ink(painter: &egui::Painter, points: &[Pos2], stroke: Stroke, arrow: bool) {
    let Some(&start) = points.first() else { return };
    let end = points[points.len() - 1];
    painter.circle_filled(start, (stroke.width * 0.82).max(1.4), stroke.color);
    if points.len() > 1 {
        painter.add(egui::Shape::line(points.to_vec(), stroke));
        painter.circle_filled(end, stroke.width * 0.5, stroke.color);
    }
    if arrow {
        let head = (stroke.width * 2.5).clamp(4.5, 10.0);
        if let Some(previous) = points
            .iter()
            .rev()
            .find(|point| point.distance_sq(end) > 1.0)
        {
            let v = (end - *previous).normalized();
            let n = vec2(-v.y, v.x) * head * 0.56;
            let back = end - v * head;
            painter.add(egui::Shape::line(vec![back + n, end, back - n], stroke));
        }
    }
}

fn paint_trail(painter: &egui::Painter, points: &[Pos2], trail: &Trail) {
    let alpha = (trail.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    if alpha == 0 || points.is_empty() {
        return;
    }
    if trail.shadow {
        let shadow: Vec<_> = points.iter().map(|&p| p + vec2(1.5, 2.0)).collect();
        for (spread, strength) in [(6.0, 0.10), (3.5, 0.18)] {
            let color = Color32::from_black_alpha((alpha as f32 * strength) as u8);
            draw_ink(
                painter,
                &shadow,
                Stroke::new(trail.width + spread, color),
                false,
            );
        }
    }
    let [r, g, b] = trail.color;
    draw_ink(
        painter,
        points,
        Stroke::new(trail.width, Color32::from_rgba_unmultiplied(r, g, b, alpha)),
        false,
    );
}

fn pad_points(points: &[Point], rect: Rect) -> Vec<Pos2> {
    points.iter().map(|p| rect.min + vec2(p.x, p.y)).collect()
}

#[derive(Default)]
struct InkPad {
    points: Vec<Point>,
    active: Option<PointerButton>,
}

enum PadChange {
    Idle,
    Drawing,
    Finished,
}

impl InkPad {
    fn interrupt(&mut self) {
        if self.active.take().is_some() {
            self.points.clear();
        }
    }

    fn push(&mut self, rect: Rect, position: Pos2) {
        // Work in egui points, relative to the canvas, independent of screen DPI.
        let local = position.clamp(rect.min, rect.max) - rect.min;
        if self
            .points
            .last()
            .is_none_or(|last| (vec2(last.x, last.y) - local).length_sq() >= 1.0)
            && self.points.len() < 4096
        {
            self.points.push(Point::new(local.x, local.y));
        }
    }

    fn capture(&mut self, ui: &Ui, rect: Rect, response: &Response) -> PadChange {
        let first = [PointerButton::Primary, PointerButton::Secondary]
            .into_iter()
            .find(|&button| response.drag_started_by(button));
        if let Some(button) = first {
            if self.active.is_none() {
                self.active = Some(button);
                self.points.clear();
                if let Some(start) = ui.input(|input| input.pointer.press_origin()) {
                    self.push(rect, start);
                }
            }
        }
        let Some(button) = self.active else {
            return PadChange::Idle;
        };
        let dragging = response.dragged_by(button);
        let stopped = response.drag_stopped_by(button);
        let mut released = stopped;
        // Include pointer positions coalesced into the same UI frame, stopping at release.
        ui.input(|input| {
            // If egui announced the drag in a later frame, the button-down
            // event is already gone; don't lose this frame's first turn.
            let press_in_frame = input.events.iter().any(|event| matches!(event,
                egui::Event::PointerButton { button: pressed_button, pressed: true, .. } if *pressed_button == button));
            let mut started = first.is_none() || !press_in_frame;
            for event in &input.events {
                match event {
                    egui::Event::PointerButton {
                        pos,
                        button: event_button,
                        pressed,
                        ..
                    } if *event_button == button => {
                        if *pressed {
                            started = true;
                            self.push(rect, *pos);
                        } else if started {
                            self.push(rect, *pos);
                            released = true;
                            break;
                        }
                    }
                    egui::Event::PointerMoved(pos) if started => self.push(rect, *pos),
                    _ => {}
                }
            }
        });
        if !released && (first.is_some() || dragging) {
            if let Some(position) = response.interact_pointer_pos() {
                self.push(rect, position);
            }
        }
        if released {
            self.active = None;
            PadChange::Finished
        } else if !ui.input(|input| input.pointer.button_down(button)) {
            self.interrupt();
            PadChange::Idle
        } else {
            PadChange::Drawing
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_position(shape: &egui::Shape, label: &str) -> Option<Pos2> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == label => {
                Some(text.pos + text.galley.size() * 0.5)
            }
            egui::Shape::Vec(children) => children.iter().find_map(|s| text_position(s, label)),
            _ => None,
        }
    }

    fn find_text(output: &egui::FullOutput, label: &str) -> Pos2 {
        output
            .shapes
            .iter()
            .find_map(|clipped| text_position(&clipped.shape, label))
            .unwrap_or_else(|| panic!("UI did not render {label}"))
    }

    #[test]
    fn initial_selection_skips_deleted_presets_and_accepts_an_empty_library() {
        let mut config = Config::default();
        config.delete_preset("left");
        assert_ne!(initial_selection(&config).as_deref(), Some("left"));
        for preset in gesture::PRESETS {
            config.delete_preset(preset.id);
        }
        assert_eq!(initial_selection(&config), None);
    }

    #[test]
    fn trial_reports_names_and_bindings_even_when_global_gestures_are_paused() {
        let mut config = Config {
            enabled: false,
            ..Config::default()
        };
        config.rename_gesture("refresh", "重新载入网页").unwrap();
        let sample = [
            Point::new(100., 0.),
            Point::new(10., 40.),
            Point::new(75., 110.),
        ];
        assert_eq!(
            TrialResult::check(&config, &sample, None),
            TrialResult::Matched {
                name: "重新载入网页".into(),
                binding: Some("Ctrl+R".into()),
            }
        );
        assert_eq!(
            TrialResult::check(&config, &sample[..1], None),
            TrialResult::TooShort
        );
        config.bindings.remove("refresh");
        assert_eq!(
            TrialResult::check(&config, &sample, None),
            TrialResult::Matched {
                name: "重新载入网页".into(),
                binding: None,
            }
        );
        config.delete_preset("refresh");
        assert_eq!(
            TrialResult::check(&config, &sample, None),
            TrialResult::Unknown
        );
    }

    #[test]
    fn trial_switches_between_global_app_and_inherited_bindings() {
        let mut config = Config::default();
        let browser = PathBuf::from(r"C:\Browser\browser.exe");
        config.app_profiles.push(AppProfile {
            path: browser.clone(),
            bindings: [("refresh".into(), Some("F5".into()))].into(),
        });
        let sample = [
            Point::new(100., 0.),
            Point::new(10., 40.),
            Point::new(75., 110.),
        ];
        let binding = |scope| match TrialResult::check(&config, &sample, scope) {
            TrialResult::Matched { binding, .. } => binding,
            result => panic!("unexpected preview result: {result:?}"),
        };
        assert_eq!(binding(None).as_deref(), Some("Ctrl+R"));
        assert_eq!(binding(Some(browser.as_path())).as_deref(), Some("F5"));
        assert_eq!(
            binding(Some(Path::new(r"C:\Another\browser.exe"))).as_deref(),
            Some("Ctrl+R")
        );
        config.app_profiles[0]
            .bindings
            .insert("refresh".into(), None);
        assert!(matches!(
            TrialResult::check(&config, &sample, Some(&browser)),
            TrialResult::Matched { binding: None, .. }
        ));
    }

    #[test]
    fn right_button_trial_keeps_turns_coalesced_in_one_frame() {
        let ctx = egui::Context::default();
        let mut pad = InkPad::default();
        let mut result = None;
        let mut frame = |events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(480., 360.))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let (rect, response) =
                            ui.allocate_exact_size(vec2(440., 315.), Sense::drag());
                        if let PadChange::Finished = pad.capture(ui, rect, &response) {
                            result =
                                Some(TrialResult::check(&Config::default(), &pad.points, None));
                        }
                    });
                },
            );
        };
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let start = pos2(180., 50.);
        let turn = pos2(70., 100.);
        let end = pos2(180., 170.);
        frame(vec![]);
        frame(vec![egui::Event::PointerMoved(start), press(start, true)]);
        frame(vec![
            egui::Event::PointerMoved(turn),
            egui::Event::PointerMoved(end),
        ]);
        frame(vec![press(end, false)]);
        assert!(
            matches!(result, Some(TrialResult::Matched { binding: Some(key), .. }) if key == "Ctrl+R")
        );
    }

    #[test]
    fn binding_scope_dropdown_switches_between_inherited_and_app_keys() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut config = Config::default();
        config.app_profiles.push(AppProfile {
            path: PathBuf::from(r"C:\Browser\browser.exe"),
            bindings: [("left".into(), Some("F5".into()))].into(),
        });
        let mut app = super::app(&cc, config, None, None);
        let mut frame = eframe::Frame::_new_kittest();
        let mut render = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 720.))),
                    events,
                    ..Default::default()
                },
                |ctx| app.update(ctx, &mut frame),
            )
        };
        let mut output = render(Vec::new());
        for label in ["通用快捷键", "browser.exe"] {
            let pos = find_text(&output, label);
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = render(vec![egui::Event::PointerMoved(pos), button(true)]);
            let _ = render(vec![button(false)]);
            output = render(Vec::new());
        }
        find_text(&output, "应用专用");
        find_text(&output, "F5");
        find_text(&output, "恢复继承");
    }

    #[test]
    fn smoke_renders_all_pages_without_a_native_window() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut config = Config::default();
        config.rename_gesture("left", "自定义名称").unwrap();
        config.delete_preset("down-left");
        let mut app = super::app(&cc, config, None, None);
        let mut frame = eframe::Frame::_new_kittest();
        let mut size = vec2(1024.0, 720.0);
        let mut render = |size, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                    events,
                    ..Default::default()
                },
                |ctx| app.update(ctx, &mut frame),
            )
        };
        let mut output = render(size, Vec::new());
        find_text(&output, "内置手势");
        find_text(&output, "绑定范围");
        find_text(&output, "通用快捷键");
        find_text(&output, "从窗口添加应用");
        find_text(&output, "快捷键绑定");
        find_text(&output, "录入快捷键");
        find_text(&output, "试划识别");
        find_text(&output, "自定义名称");
        find_text(&output, "重命名");
        find_text(&output, "删除内置手势");
        find_text(&output, "恢复已删除预设（1）");
        assert!(output
            .shapes
            .iter()
            .all(|shape| text_position(&shape.shape, "左下斜线").is_none()));

        for (page, heading) in [
            ("轨迹外观", "试画板"),
            ("排除应用", "尚未排除任何应用"),
            ("通用设置", "备份与迁移"),
        ] {
            let pos = find_text(&output, page);
            let click = |pressed| egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = render(size, vec![egui::Event::PointerMoved(pos), click(true)]);
            output = render(size, vec![click(false)]);
            find_text(&output, heading);
            if page == "轨迹外观" {
                find_text(&output, "高刷新率轨迹");
                find_text(
                    &output,
                    "仅在划动时更新；大范围轨迹会自动降频。保留抗锯齿。",
                );
                find_text(&output, "触发后显示手势名称");
            }
        }

        size = vec2(760.0, 530.0);
        let mut output = render(size, Vec::new());
        find_text(&output, "备份与迁移");
        find_text(&output, "导出配置");
        find_text(&output, "导入配置");
        for label in ["手势库", "试划识别"] {
            let pos = find_text(&output, label);
            let click = |pressed| egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = render(size, vec![egui::Event::PointerMoved(pos), click(true)]);
            let _ = render(size, vec![click(false)]);
            output = render(size, Vec::new());
        }
        output = render(size, Vec::new());
        find_text(&output, "试画板");
        find_text(&output, "完成试划");
        assert!(!ctx
            .tessellate(output.shapes, output.pixels_per_point)
            .is_empty());
    }
}
