#![windows_subsystem = "windows"]

mod info;

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Layout, Response, RichText, Role, Sense,
    Stroke, StrokeKind, TextStyle, Theme, WidgetInfo, pos2, vec2,
};
use info::{Group, Section};

const REFRESH: &str = "\u{E72C}";
const COPY: &str = "\u{E8C8}";
const CHECK_MARK: &str = "\u{E73E}";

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
            let mut app = App { sections: Vec::new(), selected: 0, scan: None, copied: None };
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

fn icon(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).family(icons()).size(size)
}

// ---------------------------------------------------------------- App

struct App {
    sections: Vec<Section>,
    selected: usize,
    scan: Option<Receiver<Vec<Section>>>,
    copied: Option<Instant>,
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
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let label = if scanning { "Reading system…" } else { "Refresh (F5)" };
            let button = egui::Button::new((icon(REFRESH, 14.0), label))
                .min_size(vec2(ui.available_width(), 34.0))
                .corner_radius(6);
            let clicked = ui.add_enabled(!scanning, button).clicked();
            if clicked || (!scanning && ui.input(|input| input.key_pressed(egui::Key::F5))) {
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
        }

        let sidebar = egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(12);
        egui::Panel::left("sections")
            .exact_size(270.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(sidebar)
            .show(ui, |ui| self.sidebar(ui));

        let content = egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(24);
        egui::CentralPanel::default().frame(content).show(ui, |ui| match self.sections.get(self.selected) {
            Some(section) => section_ui(ui, section),
            None => _ = ui.weak("Reading system…"),
        });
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

fn section_ui(ui: &mut egui::Ui, section: &Section) {
    ui.heading(section.title);
    ui.add_space(16.0);
    match &section.details {
        Err(error) => _ = ui.label(format!("Windows could not report this: {error}")),
        Ok(details) if details.groups.is_empty() => _ = ui.label("Windows did not report any."),
        // One scroll position per section.
        Ok(details) => {
            egui::ScrollArea::vertical().id_salt(section.title).auto_shrink(false).show(ui, |ui| {
                for (index, group) in details.groups.iter().enumerate() {
                    if index > 0 {
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(10.0);
                    }
                    group_ui(ui, group, index);
                }
            });
        }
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
