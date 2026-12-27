#![windows_subsystem = "windows"]

mod benchmark;
mod device_test;
mod figures;
mod info;
mod log;
mod memtest;
mod sensors;
mod stress;

use std::cell::Cell;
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
use benchmark::Speed;
use device_test::{Finding, Level, Test};
use info::{Group, Row, Section};
use log::Log;
use memtest::Control;
use sensors::{LiveRow, Monitor};
use stress::Limits;

const REFRESH: &str = "\u{E72C}";
const COPY: &str = "\u{E8C8}";
const CHECK_MARK: &str = "\u{E73E}";
const PLAY: &str = "\u{E768}";
const STOP: &str = "\u{E71A}";
const WARNING: &str = "\u{E7BA}";
const ERROR: &str = "\u{E783}";
const INFO: &str = "\u{E946}";
const DOCUMENT: &str = "\u{E8A5}";

fn main() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("the bundled icon is a valid PNG");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([800.0, 480.0]),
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

/// Space between the blocks of a device.
const BLOCK: f32 = 18.0;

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

fn level_glyph(level: Level) -> &'static str {
    match level {
        Level::Good => CHECK_MARK,
        Level::Note => INFO,
        Level::Warning => WARNING,
        Level::Fault => ERROR,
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
    speeds: HashMap<Place, Vec<Speed>>,
    stress: StressOptions,
    /// The test that ended in this frame, to bring its result into view.
    finished: Option<Place>,
    /// Live values of every section, so that they are there as soon as the user opens it.
    monitor: Option<Arc<Monitor>>,
}

/// What the user chose for the stress tests.
struct StressOptions {
    minutes: Cell<u64>,
    processor_celsius: Cell<u32>,
    card_celsius: Cell<u32>,
}

impl Default for StressOptions {
    fn default() -> Self {
        // Most processors slow down between 95 and 105 °C, most graphics cards between 83 and 95 °C.
        StressOptions { minutes: Cell::new(5), processor_celsius: Cell::new(95), card_celsius: Cell::new(90) }
    }
}

impl StressOptions {
    fn celsius(&self, test: &Test) -> &Cell<u32> {
        if matches!(test, Test::CardStress { integrated: false, .. }) { &self.card_celsius } else { &self.processor_celsius }
    }

    fn show(&self, ui: &mut egui::Ui, test: &Test, place: Place) {
        fn choice<T: Copy + PartialEq>(ui: &mut egui::Ui, id: (Place, &str), value: &Cell<T>, options: &[T], text: impl Fn(T) -> String) {
            let mut selected = value.get();
            egui::ComboBox::from_id_salt(id).width(76.0).selected_text(text(selected)).show_ui(ui, |ui| {
                for option in options {
                    ui.selectable_value(&mut selected, *option, text(*option));
                }
            });
            value.set(selected);
        }
        ui.horizontal(|ui| {
            ui.weak("Run for");
            let minutes = |minutes| if minutes == 60 { "1 hour".into() } else { format!("{minutes} min") };
            choice(ui, (place, "time"), &self.minutes, &[1, 5, 15, 30, 60], minutes);
            ui.weak("and stop at");
            choice(ui, (place, "heat"), self.celsius(test), &[75, 80, 85, 90, 95, 100], |celsius| format!("{celsius} °C"));
        });
    }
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
        self.speeds.remove(&place);
        if let Some(Test::Display { device }) = self.test(place) {
            self.screen_test = Some(ScreenTest { place, monitor: device_test::monitor_index(device), step: 0 });
        } else {
            self.run_test(ctx, place);
        }
    }

    fn run_test(&mut self, ctx: &egui::Context, place: Place) {
        let Some(test) = self.test(place).cloned() else { return };
        let groups = self.sections[place.0].details.iter().flat_map(|details| &details.groups);
        let device = groups.map(|group| group.name.clone()).nth(place.1).unwrap_or_default();
        let (sender, findings) = channel();
        let limits = Limits { minutes: self.stress.minutes.get(), celsius: self.stress.celsius(&test).get() };
        let control = Arc::new(Control { limits, ..Default::default() });
        self.running = Some(RunningTest { place, control: control.clone(), findings });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            _ = sender.send(test.run_logged(&device, &control, Log::open()));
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

    /// Reads the sensors of all sections from now on.
    fn watch(&mut self, ctx: &egui::Context) {
        let mut sensors = Vec::new();
        for (section, details) in self.sections.iter().enumerate().filter_map(|(index, s)| Some((index, s.details.as_ref().ok()?))) {
            let groups = details.groups.iter().enumerate();
            sensors.extend(groups.filter_map(|(group, g)| Some(((section, group), g.sensor.clone()?))));
        }
        // A refresh keeps the history if the devices are the same.
        if self.monitor.as_ref().is_none_or(|monitor| monitor.sensors != sensors) {
            let ctx = ctx.clone();
            self.monitor = Some(Monitor::start(sensors, move || ctx.request_repaint()));
        }
    }

    fn copy_button(&mut self, ui: &mut egui::Ui) {
        const FEEDBACK: Duration = Duration::from_secs(2);
        let left = self.copied.and_then(|time| FEEDBACK.checked_sub(time.elapsed()));
        if let Some(left) = left {
            ui.ctx().request_repaint_after(left);
        }
        let (glyph, label) = if left.is_some() { (CHECK_MARK, "Copied") } else { (COPY, "Copy specs") };
        let response = side_button(ui, !self.sections.is_empty(), glyph, label)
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
            let clicked = side_button(ui, ready, REFRESH, label).clicked();
            if clicked || (ready && ui.input(|input| input.key_pressed(egui::Key::F5))) {
                self.refresh(ui.ctx());
            }
            self.copy_button(ui);
            let log = log::path();
            let button = side_button(ui, log.is_some(), DOCUMENT, "Open test log");
            if let Some(path) = log.filter(|_| button.clicked()) {
                device_test::open(path.as_os_str());
            }
            ui.add_space(8.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for (index, section) in self.sections.iter().enumerate() {
                        let tests = self.findings.iter().filter(|((section, ..), _)| *section == index);
                        let worst = tests.flat_map(|(_, findings)| findings).map(|finding| finding.level).max();
                        if section_row(ui, section, worst, index == self.selected).clicked() {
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
            self.speeds.clear();
            self.watch(ui.ctx());
        }
        self.finished = None;
        if let Some(findings) = self.running.as_ref().and_then(|test| test.findings.try_recv().ok())
            && let Some(RunningTest { place, control, .. }) = self.running.take()
        {
            self.speeds.insert(place, control.speeds.lock().unwrap().clone());
            self.findings.insert(place, findings);
            self.finished = Some(place);
        }
        self.screen_test(ui.ctx());

        let sidebar = egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(12);
        egui::Panel::left("sections")
            .exact_size(256.0)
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

fn side_button(ui: &mut egui::Ui, enabled: bool, glyph: &str, label: &str) -> Response {
    let button =
        egui::Button::new((icon(glyph, 14.0), label)).min_size(vec2(ui.available_width(), 34.0)).corner_radius(6);
    ui.add_enabled(enabled, button)
}

fn section_row(ui: &mut egui::Ui, section: &Section, tested: Option<Level>, selected: bool) -> Response {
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

    if let Some(level) = tested {
        let place = pos2(rect.right() - 18.0, rect.top() + 17.0);
        painter.text(place, Align2::CENTER_CENTER, level_glyph(level), FontId::new(14.0, icons()), level_color(ui, level));
    }

    response.widget_info(|| {
        let result = tested.map_or("", Level::verdict);
        WidgetInfo::selected(Role::Button, true, selected, format!("{} {summary} {result}", section.title))
    });
    response
}

impl App {
    /// Returns the test that the user started.
    fn section_ui(&self, ui: &mut egui::Ui, section: &Section) -> Option<Place> {
        let empty = match &section.details {
            Err(error) => Some(format!("Windows could not report this: {error}")),
            Ok(details) => details.groups.is_empty().then(|| "Windows did not report any.".into()),
        };
        if let Some(text) = empty {
            ui.heading(section.title);
            ui.add_space(8.0);
            ui.label(text);
            return None;
        }
        let mut start = None;
        // One scroll position per section.
        egui::ScrollArea::vertical().id_salt(section.title).auto_shrink(false).show(ui, |ui| {
            // Room for the scroll bar, and related values close together in a wide window.
            ui.set_max_width((ui.available_width() - 14.0).min(960.0));
            for (index, group) in section.details.iter().flat_map(|details| details.groups.iter().enumerate()) {
                if index > 0 {
                    ui.add_space(BLOCK);
                    ui.separator();
                    ui.add_space(BLOCK);
                }
                start = start.or(self.device_ui(ui, group, index));
            }
        });
        start
    }

    fn device_ui(&self, ui: &mut egui::Ui, group: &Group, index: usize) -> Option<Place> {
        let monitored = self.monitor.as_ref().map(|monitor| (&monitor.sensors, monitor.rows.lock().unwrap()));
        let live = monitored.as_ref().and_then(|(sensors, rows)| {
            let number = sensors.iter().position(|(place, _)| *place == (self.selected, index))?;
            Some(rows[number].as_slice())
        });
        let live = live.unwrap_or(&[]);

        // Long values and bars get their own line.
        let is_wide = |row: &&Row| row.used.is_some() || row.value.len() > 32;
        let (wide, short): (Vec<_>, Vec<_>) = group.rows.iter().partition(is_wide);
        let mut start = None;
        ui.horizontal_top(|ui| {
            if let Some(figure) = &group.figure {
                figure.show(ui, live);
                ui.add_space(20.0);
            }
            ui.vertical(|ui| {
                let size = if group.figure.is_some() { 24.0 } else { 18.0 };
                ui.add(egui::Label::new(RichText::new(&group.name).family(semibold()).size(size)).wrap());
                ui.add_space(8.0);
                facts(ui, &short);
                for row in wide {
                    wide_fact(ui, row);
                    ui.add_space(6.0);
                }
                if group.sensor.is_none() {
                    start = self.tests_ui(ui, group, index);
                }
            });
        });
        if group.sensor.is_some() {
            ui.add_space(BLOCK);
            live_ui(ui, live);
            start = self.tests_ui(ui, group, index);
        }
        start
    }

    /// Returns the test that the user started.
    fn tests_ui(&self, ui: &mut egui::Ui, group: &Group, index: usize) -> Option<Place> {
        let mut start = None;
        for (number, test) in group.tests.iter().enumerate() {
            let place = (self.selected, index, number);
            if self.test_ui(ui, group, test, place) {
                start = Some(place);
            }
        }
        start
    }

    /// Returns true if the user started the test.
    fn test_ui(&self, ui: &mut egui::Ui, group: &Group, test: &Test, place: Place) -> bool {
        ui.add_space(8.0);
        let running = self.running.as_ref().filter(|running| running.place == place);
        let stopping = running.is_some_and(|running| running.control.stop.load(Ordering::Relaxed));
        let can_stop = running.is_some() && test.is_long();
        let clicked = ui.horizontal(|ui| {
            let (glyph, label) = match (self.testing() == Some(place), can_stop) {
                (true, true) if stopping => (STOP, "Stopping…"),
                (true, true) => (STOP, "Stop"),
                (true, false) => (PLAY, "Testing…"),
                (false, _) => (PLAY, test.label()),
            };
            let enabled = if can_stop { !stopping } else { self.testing().is_none() && self.scan.is_none() };
            let glyph = icon(glyph, 12.0).color(accent(ui));
            let button = egui::Button::new((glyph, label)).min_size(vec2(112.0, 32.0)).corner_radius(6);
            let response = ui.add_enabled(enabled, button);
            response.widget_info(|| {
                WidgetInfo::labeled(Role::Button, response.enabled(), format!("{label} {}", group.name))
            });
            ui.add_space(4.0);
            match running {
                Some(running) => {
                    ui.spinner();
                    let status = running.control.status.lock().unwrap().clone();
                    ui.add(egui::Label::new(if status.is_empty() { test.about() } else { status }).wrap());
                }
                None => {
                    let about = egui::Label::new(RichText::new(test.about()).weak()).wrap();
                    if test.is_stress() {
                        ui.vertical(|ui| {
                            ui.add(about);
                            self.stress.show(ui, test, place);
                        });
                    } else {
                        ui.add(about);
                    }
                }
            }
            response.clicked()
        });
        match running {
            Some(running) => speeds_ui(ui, &running.control.speeds.lock().unwrap(), "…"),
            None => speeds_ui(ui, self.speeds.get(&place).map_or(&[], Vec::as_slice), "–"),
        }
        if let Some(findings) = self.findings.get(&place) {
            ui.add_space(8.0);
            let result = findings_ui(ui, findings);
            if self.finished == Some(place) {
                result.scroll_to_me(None);
            }
        }
        if can_stop && clicked.inner {
            self.running.iter().for_each(|running| running.control.stop.store(true, Ordering::Relaxed));
            return false;
        }
        clicked.inner
    }
}

/// One line for each kind of access, which fills while the test runs. The bars share one scale.
fn speeds_ui(ui: &mut egui::Ui, speeds: &[Speed], not_measured: &str) {
    if speeds.is_empty() {
        return;
    }
    let fastest = speeds.iter().flat_map(|speed| [speed.read, speed.write]).flatten().fold(1.0, f64::max);
    ui.add_space(12.0);
    ui.columns(3, |cells| {
        for (ui, title) in cells.iter_mut().zip(["", "Read", "Write"]) {
            fact_label(ui, title);
        }
    });
    for speed in speeds {
        ui.columns(3, |cells| {
            for ui in cells.iter_mut() {
                ui.spacing_mut().item_spacing.y = 2.0;
            }
            cells[0].label(speed.name);
            fact_label(&mut cells[0], speed.code);
            for (ui, value) in cells[1..].iter_mut().zip([speed.read, speed.write]) {
                let Some(value) = value else {
                    ui.weak(not_measured);
                    continue;
                };
                ui.label(RichText::new(benchmark::speed_text(value)).family(semibold()).size(16.0));
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width() - 16.0, 6.0), Sense::hover());
                ui.painter().rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
                let filled = rect.with_max_x(rect.left() + (rect.width() * (value / fastest) as f32).max(3.0));
                ui.painter().rect_filled(filled, 3.0, accent(ui));
                if let Some(requests) = speed.requests(value) {
                    fact_label(ui, &requests);
                }
            }
        });
        ui.add_space(4.0);
    }
}

/// The findings are sorted, the worst one first.
fn findings_ui(ui: &mut egui::Ui, findings: &[Finding]) -> Response {
    let worst = findings.first().map_or(Level::Good, |finding| finding.level);
    let color = level_color(ui, worst);
    let panel = egui::Frame::new().fill(color.gamma_multiply(0.12)).corner_radius(6).inner_margin(12).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(worst.verdict()).family(semibold()).size(16.0).color(color));
        for finding in findings {
            ui.add_space(2.0);
            ui.horizontal_top(|ui| {
                ui.label(icon(level_glyph(finding.level), 14.0).color(level_color(ui, finding.level)));
                ui.add(egui::Label::new(&finding.text).wrap());
            });
        }
    });
    panel.response
}

fn fact_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).small().weak());
}

/// Number of columns that gives lines of about the same length, instead of a last one with a single value.
fn balanced_columns(count: usize, most: usize) -> usize {
    let lines = count.div_ceil(most).max(1);
    count.div_ceil(lines).max(most.div_ceil(2))
}

/// Short values side by side, as many as fit.
fn facts(ui: &mut egui::Ui, rows: &[&Row]) {
    let columns = balanced_columns(rows.len(), (ui.available_width() / 145.0).clamp(1.0, 4.0) as usize);
    for line in rows.chunks(columns) {
        ui.columns(columns, |cells| {
            for (ui, row) in cells.iter_mut().zip(line) {
                ui.spacing_mut().item_spacing.y = 1.0;
                fact_label(ui, &row.label);
                ui.add(egui::Label::new(RichText::new(&row.value).family(semibold())).wrap());
            }
        });
        ui.add_space(6.0);
    }
}

fn wide_fact(ui: &mut egui::Ui, row: &Row) {
    let Some(used) = row.used else {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            fact_label(ui, &row.label);
            ui.add(egui::Label::new(RichText::new(&row.value).family(semibold())).wrap());
        });
        return;
    };
    ui.horizontal(|ui| {
        ui.label(RichText::new(&row.label).family(semibold()));
        // Leaves room for the text in a small window.
        let width = (ui.available_width() - 210.0).clamp(48.0, 200.0);
        let (rect, _) = ui.allocate_exact_size(vec2(width, 16.0), Sense::hover());
        let bar = rect.shrink2(vec2(0.0, 4.0));
        ui.painter().rect_filled(bar, 4.0, ui.visuals().extreme_bg_color);
        let filled = bar.with_max_x(bar.left() + bar.width() * used.clamp(0.0, 1.0));
        ui.painter().rect_filled(filled, 4.0, accent(ui));
        ui.add_space(4.0);
        ui.add(egui::Label::new(&row.value).wrap());
    });
}

/// Each value with the line of the last minute, and its lowest and highest number.
fn live_ui(ui: &mut egui::Ui, rows: &[LiveRow]) {
    let rows: Vec<_> = rows.iter().filter(|row| row.parts.is_none()).collect();
    if rows.is_empty() {
        // As high as one line of values, so that the page does not jump.
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 84.0), Sense::hover());
        let muted = ui.visuals().weak_text_color();
        ui.painter().text(rect.left_top(), Align2::LEFT_TOP, "Reading live values…", FontId::proportional(14.0), muted);
        return;
    }
    let columns = balanced_columns(rows.len(), (ui.available_width() / 132.0).clamp(2.0, 6.0) as usize);
    for line in rows.chunks(columns) {
        ui.columns(columns, |cells| {
            for (ui, row) in cells.iter_mut().zip(line) {
                ui.spacing_mut().item_spacing.y = 2.0;
                fact_label(ui, row.label);
                let size = if row.range.is_some() { 18.0 } else { 14.0 };
                ui.add(egui::Label::new(RichText::new(&row.now).family(semibold()).size(size)).wrap());
                if let Some(range) = &row.range {
                    let size = vec2(ui.available_width() - 8.0, 24.0);
                    figures::sparkline(ui, &row.history, row.scale, size);
                    fact_label(ui, range);
                }
            }
        });
        ui.add_space(8.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_are_balanced() {
        // Count and most columns, then the columns to use.
        for (count, most, columns) in [(5, 5, 5), (5, 4, 3), (8, 5, 4), (4, 3, 2), (7, 3, 3), (1, 1, 1), (0, 4, 2)] {
            assert_eq!(balanced_columns(count, most), columns, "{count} values in {most} columns");
        }
    }
}
