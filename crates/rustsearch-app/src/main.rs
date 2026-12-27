use eframe::egui;

#[derive(Default)]
struct RustSearchApp {
    query: String,
}

impl eframe::App for RustSearchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(24.0);
            ui.horizontal(|ui| {
                ui.heading("RustSearch");
                ui.label(egui::RichText::new("0.1.0 DEV").small().color(egui::Color32::from_rgb(100, 170, 230)));
            });
            ui.add_space(8.0);
            ui.label("Instant file search, powered by NTFS metadata.");
            ui.add_space(20.0);
            ui.add_sized(
                [ui.available_width(), 42.0],
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Search files and folders…")
                    .font(egui::TextStyle::Heading),
            );
            ui.add_space(24.0);
            ui.group(|ui| {
                ui.set_min_height(150.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(28.0);
                    ui.label(egui::RichText::new("⌕").size(38.0).color(egui::Color32::GRAY));
                    ui.heading("Search index is not connected yet");
                    ui.label("The next development step will add native NTFS volume enumeration.");
                });
            });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Read-only metadata access").small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("Windows 10 / 11").small().weak());
                    });
                });
            });
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("RustSearch")
            .with_inner_size([900.0, 620.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };

    eframe::run_native(
        "RustSearch",
        options,
        Box::new(|_creation_context| Ok(Box::<RustSearchApp>::default())),
    )
}
