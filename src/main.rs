#![windows_subsystem = "windows"]

mod device_test;
mod info;
mod memtest;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Layout, Response, RichText, Role, Sense,
    Stroke, StrokeKind, TextStyle, Theme, WidgetInfo, pos2, vec2,
};
use device_test::{Finding, Level, Test};
use info::{Group, Section};
use memtest::Control;

const REFRESH: &str = "\u{E72C}";
const COPY: &str = "\u{E8C8}";
const CHECK_MARK: &str = "\u{E73E}";
const PLAY: &str = "\u{E768}";
const STOP: &str = "\u{E71A}";
const WARNING: &str = "\u{E7BA}";
const ERROR: &str = "\u{E783}";
const INFO: &str = "\u{E946}";

fn main() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("the bundled icon is a valid PNG");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([760.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "SSX SystemInfo",
        options,
        Box::new(|cc| {
            install_fonts(&cc.egui_ctx);
            install_theme(&cc.egui_ctx);
            let mut app = App::default();
            app.refresh(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

// ---------------------------------------------------------------- Look, shared with SSX DiskInfo

fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// Uses the fonts installed with Windows. A missing file falls back to egui's own font.
fn install_fonts(ctx: &egui::Context) {
    let folder = std::env::var("SystemRoot").unwrap_or(r"C:\Windows".into()) + r"\Fonts\";
    let mut fonts = egui::FontDefinitions::default();
    let families: [(FontFamily, &[&str]); 3] = [
        (FontFamily::Proportional, &["segoeui.ttf"]),
        (semibold(), &["seguisb.ttf"]),
        (icons(), &["SegoeIcons.ttf", "segmdl2.ttf"]), // Windows 11, Windows 10
    ];
    for (family, files) in families {
        let fallback = fonts.families[&FontFamily::Proportional].clone();
        let names = fonts.families.entry(family).or_insert(fallback);
        let font = files.iter().find_map(|file| Some((file, std::fs::read(folder.clone() + file).ok()?)));
        if let Some((file, bytes)) = font {
            names.insert(0, file.to_string());
            fonts.font_data.insert(file.to_string(), Arc::new(egui::FontData::from_owned(bytes)));
        }
    }
    ctx.set_fonts(fonts);
}

fn install_theme(ctx: &egui::Context) {
    let rgb = |hex: u32| Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
    #[rustfmt::skip]
    let themes = [
        //            background  sidebar   selected  text      muted     line
        (Theme::Dark,  [0x1E2228, 0x262B33, 0x323944, 0xE9ECF0, 0xA0AAB6, 0x363D48]),
        (Theme::Light, [0xFFFFFF, 0xF0F3F6, 0xDCE4EC, 0x1B2026, 0x525D6A, 0xDCE1E7]),
    ];
    for (theme, colors) in themes {
        let [background, sidebar, selected, text, muted, line] = colors.map(rgb);
        ctx.style_mut_of(theme, |style| {
            style.text_styles = [
                (TextStyle::Heading, FontId::new(24.0, semibold())),
                (TextStyle::Body, FontId::proportional(14.0)),
                (TextStyle::Button, FontId::proportional(14.0)),
                (TextStyle::Small, FontId::proportional(12.0)),
                (TextStyle::Monospace, FontId::monospace(13.0)),
            ]
            .into();
            style.spacing.icon_spacing = 8.0;
            let visuals = &mut style.visuals;
            visuals.panel_fill = background;
            visuals.faint_bg_color = sidebar;
            visuals.extreme_bg_color = selected;
            visuals.weak_text_color = Some(muted);
            visuals.widgets.noninteractive.fg_stroke.color = text;
            visuals.widgets.noninteractive.bg_stroke.color = line;
            visuals.widgets.inactive.fg_stroke.color = text;
            visuals.widgets.inactive.weak_bg_fill = selected;
        });
    }
}

fn accent(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(0x5E, 0xA5, 0xFF)
    } else {
        Color32::from_rgb(0x1A, 0x5F, 0xBA)
    }
}

fn level_color(ui: &egui::Ui, level: Level) -> Color32 {
    match (level, ui.visuals().dark_mode) {
        (Level::Good, _) => accent(ui),
        (Level::Note, _) => ui.visuals().weak_text_color(),
        (Level::Warning, true) => Color32::from_rgb(0xF5, 0xB8, 0x3D),
        (Level::Warning, false) => Color32::from_rgb(0x85, 0x54, 0x00),
        (Level::Fault, true) => Color32::from_rgb(0xFF, 0x7B, 0x76),
        (Level::Fault, false) => Color32::from_rgb(0xB7, 0x1C, 0x1C),
    }
}

fn icon(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).family(icons()).size(size)
}

// ---------------------------------------------------------------- App

/// Index of a section, of a group in it, and of a test in the group.
type Place = (usize, usize, usize);

#[derive(Default)]
struct App {
    sections: Vec<Section>,
    selected: usize,
    scan: Option<Receiver<Vec<Section>>>,
    copied: Option<Instant>,
    /// One test at a time, because two would disturb each other's result.
    running: Option<RunningTest>,
    screen_test: Option<ScreenTest>,
    findings: HashMap<Place, Vec<Finding>>,
}

struct RunningTest {
    place: Place,
    control: Arc<Control>,
    findings: Receiver<Vec<Finding>>,
}

struct ScreenTest {
    place: Place,
    monitor: Option<usize>,
    /// 0 shows the instructions, then one step per color.
    step: usize,
}

impl App {
    /// Scans on a thread, so that the window stays responsive.
    fn refresh(&mut self, ctx: &egui::Context) {
        let (sender, receiver) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            _ = sender.send(info::scan());
            ctx.request_repaint();
        });
        self.scan = Some(receiver);
    }

    fn testing(&self) -> Option<Place> {
        let running = self.running.as_ref().map(|test| test.place);
        running.or(self.screen_test.as_ref().map(|test| test.place))
    }

    fn test(&self, (section, group, test): Place) -> Option<&Test> {
        self.sections.get(section)?.details.as_ref().ok()?.groups.get(group)?.tests.get(test)
    }

    fn start_test(&mut self, ctx: &egui::Context, place: Place) {
        self.findings.remove(&place);
        if let Some(Test::Display { device }) = self.test(place) {
            self.screen_test = Some(ScreenTest { place, monitor: device_test::monitor_index(device), step: 0 });
        } else {
            self.run_test(ctx, place);
        }
    }

    fn run_test(&mut self, ctx: &egui::Context, place: Place) {
        let Some(test) = self.test(place).cloned() else { return };
        let (sender, findings) = channel();
        let control = Arc::new(Control::default());
        self.running = Some(RunningTest { place, control: control.clone(), findings });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            _ = sender.send(test.run(&control));
            ctx.request_repaint();
        });
    }

    /// Fills one screen with a color, until the user has seen all of them.
    fn screen_test(&mut self, ctx: &egui::Context) {
        const COLORS: [Color32; 5] = [
            Color32::from_rgb(255, 0, 0),
            Color32::from_rgb(0, 255, 0),
            Color32::from_rgb(0, 0, 255),
            Color32::WHITE,
            Color32::BLACK,
        ];
        let Some(test) = &mut self.screen_test else { return };
        let window = egui::ViewportBuilder::default().with_title("SSX SystemInfo screen test");
        let window = match test.monitor {
            Some(index) => window.with_monitor(index),
            None => window.with_fullscreen(true),
        };
        let step = test.step;
        let (next, stop) = ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("screen test"), window, |ui, _| {
            let color = step.checked_sub(1).map_or(Color32::BLACK, |index| COLORS[index]);
            egui::CentralPanel::default().frame(egui::Frame::new().fill(color)).show(ui, |ui| {
                if step == 0 {
                    let text = "Look for dots with a wrong color on the next 5 screens.\n\nClick or press Space for the next one. Press Esc to stop.";
                    ui.centered_and_justified(|ui| ui.label(RichText::new(text).size(24.0).color(Color32::WHITE)));
                } else {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                }
            });
            ui.input(|input| {
                let next = input.pointer.any_click() || input.key_pressed(egui::Key::Space);
                (next, input.key_pressed(egui::Key::Escape) || input.viewport().close_requested())
            })
        });
        test.step += usize::from(next);
        if stop || test.step > COLORS.len() {
            let place = test.place;
            self.screen_test = None;
            self.run_test(ctx, place);
        }
        if next || stop {
            ctx.request_repaint();
        }
    }

    fn copy_button(&mut self, ui: &mut egui::Ui) {
        const FEEDBACK: Duration = Duration::from_secs(2);
        let left = self.copied.and_then(|time| FEEDBACK.checked_sub(time.elapsed()));
        if let Some(left) = left {
            ui.ctx().request_repaint_after(left);
        }
        let (glyph, label) = if left.is_some() { (CHECK_MARK, "Copied") } else { (COPY, "Copy specs") };
        let button = egui::Button::new((icon(glyph, 14.0), label))
            .min_size(vec2(ui.available_width(), 34.0))
            .corner_radius(6);
        let response = ui
            .add_enabled(!self.sections.is_empty(), button)
            .on_hover_text("Leaves out the computer name, IP and MAC addresses");
        if response.clicked() {
            ui.ctx().copy_text(info::report(&self.sections));
            self.copied = Some(Instant::now());
            ui.ctx().request_repaint(); // This frame already drew the old label.
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let scanning = self.scan.is_some();
        let ready = !scanning && self.testing().is_none();
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let label = if scanning { "Reading system…" } else { "Refresh (F5)" };
            let button = egui::Button::new((icon(REFRESH, 14.0), label))
                .min_size(vec2(ui.available_width(), 34.0))
                .corner_radius(6);
            let clicked = ui.add_enabled(ready, button).clicked();
            if clicked || (ready && ui.input(|input| input.key_pressed(egui::Key::F5))) {
                self.refresh(ui.ctx());
            }
            self.copy_button(ui);
            ui.add_space(8.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (index, section) in self.sections.iter().enumerate() {
                        if section_row(ui, section, index == self.selected).clicked() {
                            self.selected = index;
                        }
                    }
                });
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(sections) = self.scan.as_ref().and_then(|scan| scan.try_recv().ok()) {
            self.scan = None;
            self.sections = sections;
            self.findings.clear(); // The devices may have another order now.
        }
        if let Some((place, findings)) =
            self.running.as_ref().and_then(|test| Some((test.place, test.findings.try_recv().ok()?)))
        {
            self.running = None;
            self.findings.insert(place, findings);
        }
        self.screen_test(ui.ctx());

        let sidebar = egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(12);
        egui::Panel::left("sections")
            .exact_size(270.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(sidebar)
            .show(ui, |ui| self.sidebar(ui));

        let content = egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(24);
        let start = egui::CentralPanel::default().frame(content).show(ui, |ui| match self.sections.get(self.selected) {
            Some(section) => self.section_ui(ui, section),
            None => {
                ui.weak("Reading system…");
                None
            }
        });
        if let Some(place) = start.inner {
            self.start_test(ui.ctx(), place);
        }
    }
}

fn section_row(ui: &mut egui::Ui, section: &Section, selected: bool) -> Response {
    let summary = section.details.as_ref().map_or("Could not be read", |details| &details.summary);
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::click());
    let (visuals, painter) = (ui.visuals(), ui.painter());
    let (text, muted) = (visuals.text_color(), visuals.weak_text_color());
    if selected {
        painter.rect_filled(rect, 6.0, visuals.extreme_bg_color);
    } else if response.hovered() {
        painter.rect_filled(rect, 6.0, visuals.extreme_bg_color.gamma_multiply(0.5));
    }
    if response.has_focus() {
        painter.rect_stroke(rect, 6.0, Stroke::new(2.0, text), StrokeKind::Inside);
    }

    let left = rect.left() + 44.0;
    let center = pos2(rect.left() + 23.0, rect.center().y);
    painter.text(center, Align2::CENTER_CENTER, section.icon, FontId::new(20.0, icons()), accent(ui));
    let title = FontId::new(14.0, semibold());
    painter.text(pos2(left, rect.top() + 17.0), Align2::LEFT_CENTER, section.title, title, text);
    let summary_text = painter.layout_job(LayoutJob {
        wrap: TextWrapping::truncate_at_width(rect.right() - 12.0 - left),
        ..LayoutJob::simple_singleline(summary.to_owned(), FontId::proportional(12.0), muted)
    });
    painter.galley(pos2(left, rect.top() + 35.0 - summary_text.size().y / 2.0), summary_text, muted);

    response.widget_info(|| {
        WidgetInfo::selected(Role::Button, true, selected, format!("{} {summary}", section.title))
    });
    response
}

impl App {
    /// Returns the group whose test the user started.
    fn section_ui(&self, ui: &mut egui::Ui, section: &Section) -> Option<Place> {
        ui.heading(section.title);
        ui.add_space(16.0);
        let details = match &section.details {
            Err(error) => {
                ui.label(format!("Windows could not report this: {error}"));
                return None;
            }
            Ok(details) if details.groups.is_empty() => {
                ui.label("Windows did not report any.");
                return None;
            }
            Ok(details) => details,
        };
        let mut start = None;
        // One scroll position per section.
        egui::ScrollArea::vertical().id_salt(section.title).auto_shrink(false).show(ui, |ui| {
            for (index, group) in details.groups.iter().enumerate() {
                if index > 0 {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);
                }
                group_ui(ui, group, index);
                for (number, test) in group.tests.iter().enumerate() {
                    let place = (self.selected, index, number);
                    if self.test_ui(ui, group, test, place) {
                        start = Some(place);
                    }
                }
            }
        });
        start
    }

    /// Returns true if the user started the test.
    fn test_ui(&self, ui: &mut egui::Ui, group: &Group, test: &Test, place: Place) -> bool {
        ui.add_space(8.0);
        let running = self.running.as_ref().filter(|running| running.place == place);
        let stopping = running.is_some_and(|running| running.control.stop.load(Ordering::Relaxed));
        let can_stop = running.is_some() && test.is_endless();
        let clicked = ui.horizontal(|ui| {
            let (glyph, label) = match (self.testing() == Some(place), can_stop) {
                (true, true) if stopping => (STOP, "Stopping…"),
                (true, true) => (STOP, "Stop"),
                (true, false) => (PLAY, "Testing…"),
                (false, _) => (PLAY, test.label()),
            };
            let enabled = if can_stop { !stopping } else { self.testing().is_none() && self.scan.is_none() };
            let button = egui::Button::new((icon(glyph, 12.0), label)).min_size(vec2(100.0, 30.0)).corner_radius(6);
            let response = ui.add_enabled(enabled, button);
            response.widget_info(|| {
                WidgetInfo::labeled(Role::Button, response.enabled(), format!("{label} {}", group.name))
            });
            match running {
                Some(running) => {
                    ui.spinner();
                    let status = running.control.status.lock().unwrap().clone();
                    ui.add(egui::Label::new(if status.is_empty() { test.about() } else { status }).wrap());
                }
                None => _ = ui.add(egui::Label::new(RichText::new(test.about()).weak()).wrap()),
            }
            response.clicked()
        });
        if let Some(findings) = self.findings.get(&place) {
            findings_ui(ui, findings);
        }
        if can_stop && clicked.inner {
            self.running.iter().for_each(|running| running.control.stop.store(true, Ordering::Relaxed));
            return false;
        }
        clicked.inner
    }
}

/// The findings are sorted, the worst one first.
fn findings_ui(ui: &mut egui::Ui, findings: &[Finding]) {
    let verdict = match findings.first().map(|finding| finding.level) {
        Some(Level::Fault) => "Fault found",
        Some(Level::Warning) => "Needs attention",
        Some(Level::Note) => "No faults found, see the notes",
        _ => "No problems found",
    };
    let level = findings.first().map_or(Level::Good, |finding| finding.level);
    ui.add_space(6.0);
    ui.label(RichText::new(verdict).family(semibold()).size(15.0).color(level_color(ui, level)));
    for finding in findings {
        let glyph = match finding.level {
            Level::Good => CHECK_MARK,
            Level::Note => INFO,
            Level::Warning => WARNING,
            Level::Fault => ERROR,
        };
        ui.horizontal_top(|ui| {
            ui.label(icon(glyph, 14.0).color(level_color(ui, finding.level)));
            ui.add(egui::Label::new(&finding.text).wrap());
        });
    }
}

fn group_ui(ui: &mut egui::Ui, group: &Group, index: usize) {
    ui.label(RichText::new(&group.name).family(semibold()).size(16.0));
    ui.add_space(6.0);
    egui::Grid::new(index).num_columns(2).min_col_width(130.0).spacing([16.0, 8.0]).show(ui, |ui| {
        for row in &group.rows {
            ui.weak(&row.label);
            ui.horizontal(|ui| {
                if let Some(used) = row.used {
                    let (rect, _) = ui.allocate_exact_size(vec2(160.0, 16.0), Sense::hover());
                    let bar = rect.shrink2(vec2(0.0, 5.0));
                    ui.painter().rect_filled(bar, 3.0, ui.visuals().extreme_bg_color);
                    let filled = bar.with_max_x(bar.left() + bar.width() * used.clamp(0.0, 1.0));
                    ui.painter().rect_filled(filled, 3.0, accent(ui));
                    ui.add_space(4.0);
                }
                ui.label(&row.value);
            });
            ui.end_row();
        }
    });
}
