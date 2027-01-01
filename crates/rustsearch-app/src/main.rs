#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod shell_icons;
mod branding;
use eframe::egui;
use rustsearch_ntfs::{
    discover_volumes, enumerate_mft_page_with_buffer, query_journal, read_journal_page,
    IndexCheckpoint, IndexStore, IndexedEntry,
};
use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct FileDetails {
    size: Option<u64>,
    modified: Option<u64>,
}

enum WorkerCommand {
    Search(u64, String, HashMap<u64, String>),
}

enum UiEvent {
    SearchResults(u64, Vec<IndexedEntry>),
    Metadata(u64, HashMap<(u64, u128), FileDetails>, HashMap<String, shell_icons::Pixels>),
    SearchError(u64, String),
    Volumes(HashMap<u64, String>),
    Status(String),
    IndexOpenFailed(String),
    DatabaseProgress(String, u64, u64),
    IndexChanged,
    IndexCount(u64),
    IndexProgress(String, u64, bool),
    TrayShow,
    TrayExit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language { English, Russian }

struct RustSearchApp {
    query: String,
    column_widths: [f32; 6],
    textures: HashMap<String, egui::TextureHandle>,
    icon_pixels: HashMap<String, shell_icons::Pixels>,
    generation: Arc<AtomicU64>,
    search_pending: bool,
    dark_theme: bool,
    sort_column: u8,
    sort_descending: bool,
    selected_result: usize,
    scroll_to_result: bool,
    results: Vec<IndexedEntry>,
    details: HashMap<(u64, u128), FileDetails>,
    status: String,
    database_progress: Option<(String, u64, u64)>,
    progress: HashMap<String, (u64, bool)>,
    index_count: Option<u64>,
    sort_dirty: bool,
    settings_save_at: Option<Instant>,
    command_tx: mpsc::SyncSender<WorkerCommand>,
    event_rx: mpsc::Receiver<UiEvent>,
    pending_search: Option<Instant>,
    volume_roots: HashMap<u64, String>,
    language: Language,
    exit_requested: bool,
    tray_available: bool,
    shutdown: Arc<AtomicBool>,
}

impl RustSearchApp {
    fn new(command_tx: mpsc::SyncSender<WorkerCommand>, event_rx: mpsc::Receiver<UiEvent>, tray_available: bool, shutdown: Arc<AtomicBool>, generation: Arc<AtomicU64>) -> Self {
        let (dark_theme, column_widths, sort_column, sort_descending) = load_settings();
        Self {
            query: String::new(),
            column_widths,
            textures: HashMap::new(),
            icon_pixels: HashMap::new(),
            generation,
            search_pending: false,
            dark_theme,
            sort_column,
            sort_descending,
            selected_result: 0,
            scroll_to_result: false,
            results: Vec::new(),
            details: HashMap::new(),
            status: "Opening local index…".into(),
            database_progress: None,
            progress: HashMap::new(),
            index_count: None,
            sort_dirty: true,
            settings_save_at: None,
            command_tx,
            event_rx,
            pending_search: None,
            volume_roots: HashMap::new(),
            language: load_language(),
            exit_requested: false,
            tray_available,
            shutdown,
        }
    }
}

impl RustSearchApp {
    fn schedule_settings_save(&mut self) {
        self.settings_save_at = Some(Instant::now() + Duration::from_millis(450));
    }
}

impl Drop for RustSearchApp {
    fn drop(&mut self) { let _ = save_settings(self); self.shutdown.store(true, Ordering::Release); }
}

impl eframe::App for RustSearchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                UiEvent::SearchResults(id, results) if id == self.generation.load(Ordering::Acquire) => { self.results = results; self.details.clear(); self.selected_result = 0; self.sort_dirty = true; self.search_pending = false; },
                UiEvent::SearchResults(_, _) => {},
                UiEvent::Metadata(id, details, icons) if id == self.generation.load(Ordering::Acquire) => {
                    self.details.extend(details);
                    self.sort_dirty = true;
                    let desired: std::collections::HashSet<_> = icons.keys().cloned().collect();
                    for (key, pixels) in icons {
                        if self.icon_pixels.get(&key).is_some_and(|cached| Arc::ptr_eq(cached, &pixels)) {
                            continue;
                        }
                        let image = egui::ColorImage::from_rgba_unmultiplied([shell_icons::ICON_SIZE; 2], pixels.as_slice());
                        if let Some(texture) = self.textures.get_mut(&key) {
                            texture.set(image, egui::TextureOptions::LINEAR);
                            self.icon_pixels.insert(key, pixels);
                            continue;
                        }
                        if self.textures.len() >= shell_icons::CACHE_LIMIT {
                            if let Some(old) = self.textures.keys().find(|old| !desired.contains(*old)).cloned() {
                                self.textures.remove(&old);
                                self.icon_pixels.remove(&old);
                            } else {
                                continue;
                            }
                        }
                        self.textures.insert(key.clone(), ctx.load_texture(format!("shell:{key}"), image, egui::TextureOptions::LINEAR));
                        self.icon_pixels.insert(key, pixels);
                    }
                },
                UiEvent::Metadata(_, _, _) => {},
                UiEvent::SearchError(id, error) if id == self.generation.load(Ordering::Acquire) => { self.search_pending = false; self.status = error; },
                UiEvent::SearchError(_, _) => {},
                UiEvent::Volumes(volumes) => {
                    self.generation.fetch_add(1, Ordering::AcqRel);
                    self.results.retain(|entry| volumes.contains_key(&entry.volume_id));
                    self.progress.retain(|drive, _| volumes.values().any(|root| root == drive));
                    self.volume_roots = volumes;
                    self.selected_result = 0;
                    self.search_pending = false;
                    if !self.query.trim().is_empty() { self.pending_search = Some(Instant::now()); }
                },
                UiEvent::IndexCount(count) => self.index_count = Some(count),
                UiEvent::Status(status) => {
                    if status == "Index database ready." { self.database_progress = None; }
                    self.status = status;
                }
                UiEvent::DatabaseProgress(stage, done, total) => {
                    self.database_progress = Some((stage, done, total));
                }
                UiEvent::IndexOpenFailed(error) => {
                    self.database_progress = None;
                    self.generation.fetch_add(1, Ordering::AcqRel);
                    self.search_pending = false;
                    self.pending_search = None;
                    self.status = error;
                },
                UiEvent::IndexProgress(drive, count, complete) => { self.progress.insert(drive, (count, complete)); },
                UiEvent::TrayShow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                UiEvent::TrayExit => {
                    self.exit_requested = true;
                    self.shutdown.store(true, Ordering::Release);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                },
                UiEvent::IndexChanged => {
                    if !self.query.trim().is_empty() {
                        if self.pending_search.is_none() { self.pending_search = Some(Instant::now() + Duration::from_millis(750)); }
                    }
                },
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(15.0));
            ui.style_mut().text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(15.0));
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                ui.heading("RustSearch");
                if ui.button(if self.dark_theme { "☀" } else { "☾" }).clicked() {
                    self.dark_theme = !self.dark_theme;
                    self.schedule_settings_save();
                    ctx.set_visuals(if self.dark_theme { egui::Visuals::dark() } else { egui::Visuals::light() });
                }
                if ui.small_button(match self.language { Language::English => "RU", Language::Russian => "EN" }).clicked() {
                    self.language = match self.language { Language::English => Language::Russian, Language::Russian => Language::English };
                    if let Err(error) = save_language(self.language) {
                        self.status = format!("Cannot save language preference: {error}");
                    }
                }
                ui.label(egui::RichText::new("0.1.0")
                    .small().color(egui::Color32::from_rgb(100, 170, 230)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("NTFS").small().weak());
                });
            });
            ui.add_space(6.0);
            ui.label(match self.language { Language::English => "Search indexed files and folders.", Language::Russian => "Поиск по проиндексированным файлам и папкам." });
            ui.add_space(14.0);

            let response = ui.add_sized(
                [ui.available_width(), 42.0],
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text(match self.language { Language::English => "Search files…  name:report  ext:pdf  type:folder  volume:C:", Language::Russian => "Поиск файлов…  name:report  ext:pdf  type:folder  volume:C:" })
                    .font(egui::TextStyle::Heading),
            );
            if response.changed() {
                self.results.clear(); self.details.clear(); self.selected_result = 0;
                self.generation.fetch_add(1, Ordering::AcqRel);
                self.search_pending = false;
                self.pending_search = (!self.query.trim().is_empty()).then(|| Instant::now() + Duration::from_millis(90));
                ctx.request_repaint_after(Duration::from_millis(90));
            }
            if !self.results.is_empty() && response.has_focus() && ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                response.surrender_focus();
                self.selected_result = 0;
                self.scroll_to_result = true;
            } else if !self.results.is_empty() && !response.has_focus() {
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) { self.selected_result = (self.selected_result + 1).min(self.results.len() - 1); self.scroll_to_result = true; }
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) { self.selected_result = self.selected_result.saturating_sub(1); self.scroll_to_result = true; }
                if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    if let Some(entry) = self.results.get(self.selected_result) {
                        if let Some(root) = self.volume_roots.get(&entry.volume_id) {
                            if !entry.path.is_empty() {
                                open_path_async(format!("{}\\{}", root.trim_end_matches('\\'), entry.path));
                            }
                        }
                    }
                }
            }
            if !self.search_pending && self.pending_search.is_some_and(|deadline| Instant::now() >= deadline) {
                if !self.query.trim().is_empty() {
                    let id = self.generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
                    match self.command_tx.try_send(WorkerCommand::Search(id, self.query.clone(), self.volume_roots.clone())) {
                        Ok(()) => {
                            self.search_pending = true;
                            self.pending_search = None;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(_)) => {
                            self.pending_search = Some(Instant::now() + Duration::from_millis(25));
                            ui.ctx().request_repaint_after(Duration::from_millis(25));
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            self.search_pending = false;
                            self.pending_search = None;
                            self.status = "Search worker unavailable. Restart RustSearch.".into();
                        }
                    }
                } else {
                    self.pending_search = None;
                }
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let searching = self.search_pending || self.pending_search.is_some();
                let status = if self.search_pending {
                    match self.language { Language::English => "Searching…".to_owned(), Language::Russian => "Выполняется поиск…".to_owned() }
                } else if self.pending_search.is_some() {
                    match self.language { Language::English => "Preparing search…".to_owned(), Language::Russian => "Подготовка поиска…".to_owned() }
                } else {
                    localized_status(&self.status, self.language)
                };
                if searching || (self.database_progress.is_some() && self.status != "Index database ready.") {
                    ui.spinner();
                }
                ui.label(egui::RichText::new(status).size(14.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(match (self.language, self.results.len()) { (Language::Russian, 500) => "500 результатов (достигнут лимит)".to_owned(), (Language::English, 500) => "500 results (limit reached)".to_owned(), (Language::Russian, n) => format!("Результатов: {n}"), (Language::English, n) => format!("Results: {n}") }).small().weak());
                });
            });
            if let Some((stage, done, total)) = self.database_progress.as_ref() {
                let label = localized_status(stage, self.language);
                if *total > 0 {
                    let fraction = (*done as f32 / *total as f32).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(fraction)
                        .text(format!("{label}: {done}/{total}")));
                } else {
                    ui.label(egui::RichText::new(label).small().weak());
                }
            }
            if self.status.contains("Windows error 5:") {
                ui.label(egui::RichText::new(match self.language {
                    Language::English => "NTFS access denied. Restart RustSearch as administrator.",
                    Language::Russian => "Нет доступа к NTFS. Перезапустите RustSearch от имени администратора.",
                }).color(egui::Color32::from_rgb(240, 170, 75)));
            }
            if let Some(count) = self.index_count {
                ui.label(match self.language { Language::English => format!("Indexed files and folders: {count}"), Language::Russian => format!("Всего файлов и папок в индексе: {count}") });
            }
            for (drive, (count, complete)) in &self.progress {
                ui.horizontal(|ui| {
                    if !complete { ui.spinner(); }
                    ui.label(match self.language {
                        Language::English => format!("{drive} — {count} records processed this session"),
                        Language::Russian => format!("{drive} — обработано записей за сеанс: {count}"),
                    });
                });
            }
            ui.separator();

            if self.query.trim().is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(46.0);
                    let (icon_rect, _) = ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::hover());
                    let painter = ui.painter();
                    let center = icon_rect.center() - egui::vec2(3.0, 3.0);
                    let stroke = egui::Stroke::new(2.2, ui.visuals().weak_text_color());
                    painter.circle_stroke(center, 12.0, stroke);
                    painter.line_segment([center + egui::vec2(9.0, 9.0), center + egui::vec2(18.0, 18.0)], stroke);
                    ui.heading(match self.language { Language::English => "Search your indexed files", Language::Russian => "Поиск по вашим файлам" });
                    ui.label(match self.language { Language::English => "The index is stored on disk and updated from the NTFS USN Journal.", Language::Russian => "Индекс хранится на диске и обновляется через журнал NTFS USN." });
                });
            } else if self.results.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(30.0);
                    if self.search_pending { ui.spinner(); }
                    ui.label(match (self.language, self.search_pending) {
                        (Language::English, true) => "Searching…", (Language::Russian, true) => "Поиск…",
                        (Language::English, false) => "No matching files found.", (Language::Russian, false) => "Совпадений не найдено.",
                    });
                });
            } else {
                let headers = match self.language {
                    Language::English => ["Name", "Path", "Volume", "Type", "Size", "Modified (UTC)"],
                    Language::Russian => ["Имя", "Путь", "Том", "Тип", "Размер", "Изменён (UTC)"],
                };
                ui.collapsing(match self.language { Language::English => "Column widths", Language::Russian => "Ширина столбцов" }, |ui| {
                    for (label, width) in headers.iter().zip(self.column_widths.iter_mut()) {
                        if ui.add(egui::Slider::new(width, 70.0..=700.0).text(*label)).changed() {
                            self.settings_save_at = Some(Instant::now() + Duration::from_millis(450));
                        }
                    }
                });
                egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| {
                    let [name_width, path_width, volume_width, type_width, size_width, date_width] = self.column_widths;
                    ui.set_min_width(self.column_widths.iter().sum::<f32>() + 160.0);
                    ui.horizontal(|ui| {
                        for (column, label) in headers.iter().enumerate() {
                            let arrow = if self.sort_column as usize == column { if self.sort_descending { " ↓" } else { " ↑" } } else { "" };
                            let width = self.column_widths[column];
                            let response = ui.add_sized([width - 10.0 - ui.spacing().item_spacing.x, 26.0], egui::Button::new(format!("{label}{arrow}")));
                            if response.clicked() {
                                self.sort_descending = self.sort_column as usize == column && !self.sort_descending;
                                self.sort_column = column as u8; self.sort_dirty = true;
                                self.schedule_settings_save();
                            }
                            {
                                let grip = ui.add_sized([10.0, 26.0], egui::Label::new("⋮").sense(egui::Sense::drag()).selectable(false));
                                if grip.dragged() {
                                    self.column_widths[column] = (self.column_widths[column] + ctx.input(|i| i.pointer.delta().x)).clamp(70.0, 700.0);
                                    self.schedule_settings_save();
                                    ctx.request_repaint();
                                }
                                grip.on_hover_text(match self.language { Language::English => "Drag to resize this column", Language::Russian => "Перетащите, чтобы изменить ширину столбца" });
                            }
                        }
                        ui.strong(match self.language { Language::English => "Open", Language::Russian => "Открыть" });
                    });
                    ui.separator();
                        if self.sort_dirty {
                            let selected = self.results.get(self.selected_result).map(entry_key);
                            let column = self.sort_column;
                            let descending = self.sort_descending;
                            let details = &self.details;
                            self.results.sort_by(|a, b| {
                                let da = details.get(&entry_key(a));
                                let db = details.get(&entry_key(b));
                                let order = match column {
                                    1 => a.path.cmp(&b.path), 2 => a.volume_id.cmp(&b.volume_id),
                                    3 => file_kind_key(a).cmp(&file_kind_key(b)),
                                    4 => da.and_then(|d| d.size).cmp(&db.and_then(|d| d.size)),
                                    5 => da.and_then(|d| d.modified).cmp(&db.and_then(|d| d.modified)),
                                    _ => a.name.cmp(&b.name),
                                }.then_with(|| entry_key(a).cmp(&entry_key(b)));
                                if descending { order.reverse() } else { order }
                            });
                            self.selected_result = selected.and_then(|key| self.results.iter().position(|e| entry_key(e) == key)).unwrap_or(0);
                            self.sort_dirty = false;
                        }
                        let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
                        if self.scroll_to_result {
                            let row_height = 26.0 + ui.spacing().item_spacing.y;
                            scroll = scroll.vertical_scroll_offset(self.selected_result as f32 * row_height);
                            self.scroll_to_result = false;
                        }
                        scroll.show_rows(ui, 26.0, self.results.len(), |ui, range| {
                        for row_index in range {
                            let entry = &self.results[row_index];
                            ui.horizontal(|ui| {
                            let root = self.volume_roots.get(&entry.volume_id).cloned().unwrap_or_default();
                            let full_path = if entry.path.is_empty() || root.is_empty() {
                                String::new()
                            } else {
                                format!("{}\\{}", root.trim_end_matches('\\'), entry.path.trim_start_matches('\\'))
                            };
                            let selected = row_index == self.selected_result;
                            let name_response = ui.allocate_ui_with_layout(egui::vec2(name_width, 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                let key = icon_cache_key(entry, &full_path);
                                if let Some(texture) = self.textures.get(&key) {
                                    ui.add(egui::Image::new(texture).fit_to_exact_size(egui::vec2(16.0, 16.0)));
                                } else {
                                    ui.label(if entry.file_attributes & 0x10 != 0 { "▣" } else { "▪" });
                                }
                                ui.add_sized([(name_width - 26.0).max(20.0), 26.0], egui::Label::new(highlighted_name(&entry.name, &self.query, selected, ui.visuals().text_color())).truncate().sense(egui::Sense::click()))
                            }).inner.on_hover_text(format!("{}\nFRN: {:X}", full_path, entry.file_reference_number));
                            if name_response.clicked() { self.selected_result = row_index; }
                            if name_response.double_clicked() && !full_path.is_empty() { open_path_async(full_path.clone()); }
                            name_response.context_menu(|ui| {
                                if ui.add_enabled(!full_path.is_empty(), egui::Button::new(match self.language { Language::English => "Open", Language::Russian => "Открыть" })).clicked() {
                                    open_path_async(full_path.clone());
                                    ui.close_menu();
                                }
                                if ui.add_enabled(!full_path.is_empty(), egui::Button::new(match self.language { Language::English => "Open containing folder", Language::Russian => "Открыть папку" })).clicked() {
                                    let folder = if entry.file_attributes & 0x10 != 0 {
                                        std::path::PathBuf::from(&full_path)
                                    } else {
                                        std::path::Path::new(&full_path)
                                            .parent()
                                            .map(std::path::Path::to_path_buf)
                                            .unwrap_or_else(|| std::path::PathBuf::from(&root))
                                    };
                                    if !root.is_empty() { open_path_async(folder.to_string_lossy().into_owned()); }
                                    ui.close_menu();
                                }
                                if ui.add_enabled(!full_path.is_empty(), egui::Button::new(match self.language { Language::English => "Copy full path", Language::Russian => "Копировать путь" })).clicked() {
                                    ui.ctx().copy_text(full_path.clone());
                                    ui.close_menu();
                                }
                                if ui.button(match self.language { Language::English => "Copy filename", Language::Russian => "Копировать имя" }).clicked() {
                                    ui.ctx().copy_text(entry.name.clone());
                                    ui.close_menu();
                                }
                            });
                            let path_label = if full_path.is_empty() {
                                match self.language { Language::English => "Full path unavailable", Language::Russian => "Полный путь недоступен" }
                            } else { full_path.as_str() };
                            let path_response = ui.add_sized([path_width, 26.0], egui::Label::new(egui::RichText::new(path_label).size(14.0)).truncate()).on_hover_text(path_label);
                            path_response.context_menu(|ui| {
                                if ui.add_enabled(!full_path.is_empty(), egui::Button::new(match self.language { Language::English => "Copy full path", Language::Russian => "Копировать полный путь" })).clicked() {
                                    ui.ctx().copy_text(full_path.clone());
                                    ui.close_menu();
                                }
                            });
                            ui.add_sized([volume_width, 26.0], egui::Label::new(if root.is_empty() { format!("{:08X}", entry.volume_id) } else { root.clone() }).truncate());
                            let directory = entry.file_attributes & 0x10 != 0;
                            let kind = if directory {
                                match self.language { Language::English => "Folder", Language::Russian => "Папка" }.to_owned()
                            } else {
                                std::path::Path::new(&entry.name).extension().and_then(|v| v.to_str()).map(|v| v.to_uppercase()).unwrap_or_else(|| match self.language { Language::English => "File".into(), Language::Russian => "Файл".into() })
                            };
                            ui.add_sized([type_width, 26.0], egui::Label::new(kind).truncate());
                            let details = self.details.get(&(entry.volume_id, entry.file_reference_number));
                            ui.add_sized([size_width, 26.0], egui::Label::new(details.and_then(|d| d.size).map(format_size).unwrap_or_else(|| "—".into())).truncate());
                            ui.add_sized([date_width, 26.0], egui::Label::new(details.and_then(|d| d.modified).map(format_utc).unwrap_or_else(|| "—".into())).truncate());
                            if ui.add_enabled(!full_path.is_empty(), egui::Button::new(match self.language { Language::English => "Open", Language::Russian => "Открыть" })).clicked() {
                                open_path_async(full_path.clone());
                            }
                            });
                        }
                    });
                });
            }

            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(match self.language { Language::English => "NTFS • Name, path and substring search", Language::Russian => "NTFS • Поиск по имени, пути и фрагменту" }).small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("Windows 10 / 11").small().weak());
                    });
                });
            });
        });

        #[cfg(windows)]
        if ctx.input(|input| input.viewport().close_requested()) && !self.exit_requested && self.tray_available {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if self.settings_save_at.is_some_and(|deadline| Instant::now() >= deadline) {
            match save_settings(self) {
                Ok(()) => self.settings_save_at = None,
                Err(error) => {
                    self.settings_save_at = None;
                    self.status = format!("Cannot save settings: {error}");
                }
            }
        }
        ctx.request_repaint_after(Duration::from_millis(if self.search_pending || self.pending_search.is_some() || self.settings_save_at.is_some() { 50 } else { 350 }));
    }
}

fn entry_key(entry: &IndexedEntry) -> (u64, u128) {
    (entry.volume_id, entry.file_reference_number)
}

#[derive(Default)]
struct QueryFilters {
    extension: Option<String>,
    kind: Option<bool>,
    volume: Option<String>,
}

fn split_query_filters(query: &str) -> (String, QueryFilters) {
    let mut terms = Vec::new();
    let mut filters = QueryFilters::default();
    for token in query.split_whitespace() {
        let Some((key, value)) = token.split_once(':') else {
            terms.push(token);
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "ext" => {
                let extension = value.trim_start_matches('.').to_ascii_lowercase();
                if extension.is_empty() { terms.push(token); }
                else { filters.extension = Some(extension); }
            }
            "type" => match value.to_ascii_lowercase().as_str() {
                "file" | "files" => filters.kind = Some(false),
                "folder" | "folders" | "dir" => filters.kind = Some(true),
                _ => terms.push(token),
            },
            "volume" if !value.is_empty() => filters.volume = Some(value.to_ascii_lowercase()),
            _ => terms.push(token),
        }
    }
    (terms.join(" "), filters)
}

fn matches_query_filters(entry: &rustsearch_ntfs::UnifiedEntry, roots: &HashMap<u64, String>, filters: &QueryFilters) -> bool {
    if !roots.contains_key(&entry.volume_id) { return false; }
    if let Some(want_directory) = filters.kind {
        if (entry.file_attributes & 0x10 != 0) != want_directory { return false; }
    }
    if let Some(extension) = filters.extension.as_deref() {
        if entry.file_attributes & 0x10 != 0 { return false; }
        let actual = std::path::Path::new(&entry.name).extension()
            .and_then(|v| v.to_str()).unwrap_or("").to_lowercase();
        if actual != extension { return false; }
    }
    if let Some(volume) = filters.volume.as_deref() {
        let Some(root) = roots.get(&entry.volume_id) else { return false; };
        if !root.trim_end_matches(['\\', ':']).eq_ignore_ascii_case(volume.trim_end_matches(['\\', ':'])) { return false; }
    }
    true
}

fn file_kind_key(entry: &IndexedEntry) -> String {
    shell_icons::key(&entry.name, entry.file_attributes & 0x10 != 0)
}

fn icon_cache_key(entry: &IndexedEntry, full_path: &str) -> String {
    if entry.file_attributes & 0x10 == 0
        && !entry.path.is_empty()
        && !full_path.is_empty()
        && std::path::Path::new(&entry.name).extension().and_then(|v| v.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("ico"))
    {
        full_path.to_owned()
    } else {
        file_kind_key(entry)
    }
}

fn highlighted_name(name: &str, query: &str, selected: bool, color: egui::Color32) -> egui::text::LayoutJob {
    let (base_query, _) = split_query_filters(query);
    let query = base_query.trim();
    let normalized_query = query.to_lowercase();
    let needle = normalized_query.strip_prefix("name:").or_else(|| normalized_query.strip_prefix("contains:")).unwrap_or(&normalized_query).to_owned();
    let mut folded = String::new();
    let mut spans = Vec::new();
    for (offset, ch) in name.char_indices() {
        let start = folded.len();
        folded.extend(ch.to_lowercase());
        spans.push((offset, ch.len_utf8(), start, folded.len()));
    }
    let matches: Vec<_> = if needle.is_empty() { Vec::new() } else {
        folded.match_indices(&needle).map(|(i, m)| (i, i + m.len())).collect()
    };
    let mut job = egui::text::LayoutJob::default();
    for (offset, len, start, end) in spans {
        let matched = matches.iter().any(|&(a, b)| a < end && b > start);
        let background = if matched { egui::Color32::from_rgb(240, 190, 65) }
            else if selected { egui::Color32::from_rgb(45, 85, 125) } else { egui::Color32::TRANSPARENT };
        let foreground = if matched { egui::Color32::BLACK } else if selected { egui::Color32::WHITE } else { color };
        job.append(&name[offset..offset+len], 0.0, egui::TextFormat {
            font_id: egui::FontId::proportional(15.0), color: foreground, background, ..Default::default()
        });
    }
    job
}

fn load_settings() -> (bool, [f32; 6], u8, bool) {
    let mut settings = (true, [230.0, 520.0, 75.0, 110.0, 110.0, 170.0], 0, false);
    if let Ok(value) = std::fs::read_to_string(database_path().with_file_name("ui-settings.txt")) {
        let mut fields = value.split_whitespace();
        if let Some(theme) = fields.next() { settings.0 = theme != "light"; }
        for width in &mut settings.1 {
            if let Some(parsed) = fields.next().and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite()) { *width = parsed.clamp(70.0, 700.0); }
        }
        if let Some(column) = fields.next().and_then(|v| v.parse::<u8>().ok()) { settings.2 = column.min(5); }
        settings.3 = fields.next() == Some("desc");
    }
    settings
}

fn save_settings(app: &RustSearchApp) -> std::io::Result<()> {
    let path = database_path().with_file_name("ui-settings.txt");
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let widths = app.column_widths.iter().map(|w| w.to_string()).collect::<Vec<_>>().join(" ");
    std::fs::write(path,
        format!("{} {} {} {}", if app.dark_theme { "dark" } else { "light" }, widths, app.sort_column, if app.sort_descending { "desc" } else { "asc" }))
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 { return format!("{bytes} B"); }
    let mut value = bytes as f64;
    for unit in ["KB", "MB", "GB", "TB"] {
        value /= 1024.0;
        if value < 1024.0 || unit == "TB" { return format!("{value:.1} {unit}"); }
    }
    unreachable!()
}

fn format_utc(seconds: u64) -> String {
    let z = (seconds / 86400) as i64 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", seconds / 3600 % 24, seconds / 60 % 60)
}

fn localized_status(status: &str, language: Language) -> String {
    if language == Language::English { return status.to_owned(); }
    let translations = [
        ("Opening local index", "Открытие локального индекса"),
        ("Opening database", "Открытие базы данных"),
        ("Preparing database tables", "Подготовка таблиц базы данных"),
        ("Preparing existing index", "Подготовка существующего индекса"),
        ("Copying existing index", "Копирование существующего индекса"),
        ("Verifying existing index", "Проверка существующего индекса"),
        ("Finalizing index storage", "Завершение подготовки индекса"),
        ("Index ready", "Индекс готов"),
        ("Opening index database", "Открытие базы индекса"),
        ("Index database ready.", "База индекса готова."),
        ("Cannot open RustSearch index", "Не удалось открыть индекс RustSearch"),
        ("Search worker unavailable. Restart RustSearch.", "Поиск недоступен. Перезапустите RustSearch."),
        ("Cannot save language preference", "Не удалось сохранить язык интерфейса"),
        ("Cannot save settings", "Не удалось сохранить настройки"),
        ("Building index for", "Индексация диска"),
        ("journal unavailable", "журнал недоступен"),
        ("checkpoint read failed", "ошибка чтения контрольной точки"),
        ("MFT page write failed", "ошибка записи MFT"),
        ("Search failed", "Ошибка поиска"),
        ("cannot reset stale index", "не удалось сбросить устаревший индекс"),
        ("cannot initialize index", "не удалось создать индекс"),
        ("MFT enumeration stopped", "перечисление MFT остановлено"),
        ("progress saved", "прогресс сохранён"),
        ("cannot refresh USN journal", "не удалось обновить журнал USN"),
        ("cannot read replay cursor", "не удалось прочитать курсор USN"),
        ("journal changed; scheduling a safe rebuild", "журнал изменился; запланирована переиндексация"),
        ("journal update failed", "ошибка обновления журнала"),
        ("journal replay stopped", "чтение журнала остановлено"),
        ("NTFS volume discovery failed", "ошибка обнаружения томов NTFS"),
        ("Index synchronized. Waiting for native NTFS change notifications", "Индекс синхронизирован. Ожидание изменений NTFS"),
        ("index live", "индекс обновлён"),
        ("change records", "записей изменений"),
        ("No accessible local NTFS volumes found.", "Нет доступных локальных томов NTFS."),
        ("No accessible fixed NTFS volumes found.", "Нет доступных локальных томов NTFS."),
    ];
    let mut result = status.to_owned();
    for (en, ru) in translations { result = result.replace(en, ru); }
    result
}

fn open_path_async(path: String) {
    // Launch through the Windows shell so registered file associations are honored.
    thread::spawn(move || {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let file: Vec<u16> = std::ffi::OsStr::new(&path).encode_wide().chain(Some(0)).collect();
            let operation: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
            let result = unsafe {
                windows_sys::Win32::UI::Shell::ShellExecuteW(
                    std::ptr::null_mut(),
                    operation.as_ptr(),
                    file.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
                )
            };
            if (result as isize) <= 32 {
                let (message_text, title_text) = match load_language() {
                    Language::English => (
                        format!("Windows could not open this item (Shell error {}).\n\n{}", result as isize, path),
                        "RustSearch — Open item",
                    ),
                    Language::Russian => (
                        format!("Не удалось открыть объект через Windows Shell (ошибка {}).\n\n{}", result as isize, path),
                        "RustSearch — Открытие объекта",
                    ),
                };
                let message: Vec<u16> = message_text.encode_utf16().chain(Some(0)).collect();
                let title: Vec<u16> = title_text.encode_utf16().chain(Some(0)).collect();
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                        std::ptr::null_mut(), message.as_ptr(), title.as_ptr(),
                        windows_sys::Win32::UI::WindowsAndMessaging::MB_OK | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONWARNING,
                    );
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let Err(error) = Command::new("xdg-open").arg(&path).spawn() {
                eprintln!("Cannot open {path}: {error}");
            }
        }
    });
}

fn volume_key(volume: &rustsearch_ntfs::NtfsVolume) -> u64 {
    // The NTFS serial is not guaranteed globally unique. Mix in the drive
    // letter so simultaneously mounted volumes cannot overwrite each other's
    // FRN/checkpoint namespace.
    ((volume.serial_number as u64) << 8) | volume.drive.as_bytes().first().copied().unwrap_or(0) as u64
}

fn load_language() -> Language {
    match std::fs::read_to_string(database_path().with_file_name("language.txt")) {
        Ok(value) if value.trim() == "ru" => Language::Russian,
        _ => Language::English,
    }
}

fn save_language(language: Language) -> std::io::Result<()> {
    let path = database_path().with_file_name("language.txt");
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let value = match language { Language::English => "en", Language::Russian => "ru" };
    std::fs::write(path, value)
}

fn database_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("RustSearch").join("index.redb")
}

fn sync_volume(index: &IndexStore, volume: &rustsearch_ntfs::NtfsVolume,
    events: &mpsc::Sender<UiEvent>, shutdown: &AtomicBool, buffer: &mut [u8], progress: &mut HashMap<u64, u64>) {
    if shutdown.load(Ordering::Acquire) { return; }
    let volume_id = volume_key(volume);
    let send = |message: String| { let _ = events.send(UiEvent::Status(message)); };
    let journal = match query_journal(volume) {
        Ok(journal) => journal,
        Err(error) => {
            if let Some(count) = progress.get(&volume_id).copied() {
                let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), count, true));
            }
            send(format!("{}: journal unavailable ({error})", volume.drive));
            return;
        }
    };

    let saved = match index.checkpoint(volume_id) {
        Ok(saved) => saved,
        Err(error) => {
            if let Some(count) = progress.get(&volume_id).copied() {
                let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), count, true));
            }
            send(format!("{}: checkpoint read failed ({error})", volume.drive));
            return;
        }
    };

    let resumable = saved.filter(|checkpoint| {
        checkpoint.journal_id == journal.journal_id
            && checkpoint.last_usn >= journal.lowest_valid_usn.max(journal.first_usn)
            && checkpoint.last_usn <= journal.next_usn
    });

    if resumable.is_some_and(|checkpoint| checkpoint.mft_complete && checkpoint.last_usn == journal.next_usn) { return; }
    let mut baseline = match resumable {
        Some(checkpoint) if checkpoint.mft_complete => None,
        Some(checkpoint) => Some(checkpoint),
        None => {
            send(format!("Building index for {}…", volume.drive));
            progress.remove(&volume_id);
            let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), 0, false));
            if let Err(error) = index.clear_volume(volume_id) {
                let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), 0, true));
                send(format!("{}: cannot reset stale index ({error})", volume.drive));
                return;
            }
            let initial = IndexCheckpoint {
                journal_id: journal.journal_id,
                last_usn: journal.next_usn,
                next_file_reference_number: 0,
                mft_complete: false,
            };
            if let Err(error) = index.apply_usn_page(volume_id, &[], initial) {
                let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), 0, true));
                send(format!("{}: cannot initialize index ({error})", volume.drive));
                return;
            }
            let _ = events.send(UiEvent::IndexChanged);
            Some(initial)
        }
    };

    if let Some(mut checkpoint) = baseline.take() {
        let mut processed = progress.get(&volume_id).copied().unwrap_or(0);
        let mut last_update = Instant::now() - Duration::from_secs(1);
        let snapshot_usn = checkpoint.last_usn;
        let mut cursor = rustsearch_ntfs::EnumerationCheckpoint {
            next_file_reference_number: checkpoint.next_file_reference_number,
            low_usn: 0,
            high_usn: snapshot_usn,
        };
        // Time-slice initial scans so other volumes and journal replay are not starved.
        let slice_started = Instant::now();
        loop {
            if shutdown.load(Ordering::Acquire) { return; }
            match enumerate_mft_page_with_buffer(volume, cursor, buffer) {
                Ok((records, next, page_completed)) => {
                    checkpoint.next_file_reference_number = next.next_file_reference_number;
                    checkpoint.mft_complete = page_completed;
                    if let Err(error) = index.apply_mixed_page(volume_id, &records.v2, &records.v3, &records.v4, checkpoint) {
                        let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), processed, true));
                        send(format!("{}: MFT page write failed ({error})", volume.drive));
                        return;
                    }
                    cursor = next;
                    processed = processed.saturating_add(records.len() as u64);
                    progress.insert(volume_id, processed);
                    if page_completed || last_update.elapsed() >= Duration::from_millis(250) {
                        let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), processed, page_completed));
                        if let Ok(count) = index.entry_count() { let _ = events.send(UiEvent::IndexCount(count)); }
                        let _ = events.send(UiEvent::IndexChanged);
                        last_update = Instant::now();
                    }
                    if page_completed {
                        send(format!("{}: index live", volume.drive));
                        progress.remove(&volume_id);
                        break;
                    }
                    if slice_started.elapsed() >= Duration::from_secs(2) { return; }
                    // Yield between bounded MFT pages to keep CPU usage modest.
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    let _ = events.send(UiEvent::IndexProgress(volume.drive.clone(), processed, true));
                    send(format!("{}: MFT enumeration stopped ({error}); progress saved.", volume.drive));
                    return;
                }
            }
        }
    }

    let current = match query_journal(volume) {
        Ok(journal) => journal,
        Err(error) => { send(format!("{}: cannot refresh USN journal ({error})", volume.drive)); return; }
    };
    let mut checkpoint = match index.checkpoint(volume_id) {
        Ok(Some(checkpoint)) if checkpoint.mft_complete => checkpoint,
        Ok(_) => return,
        Err(error) => { send(format!("{}: cannot read replay cursor ({error})", volume.drive)); return; }
    };

    if checkpoint.journal_id != current.journal_id
        || checkpoint.last_usn < current.lowest_valid_usn.max(current.first_usn)
        || checkpoint.last_usn > current.next_usn {
        send(format!("{}: journal changed; scheduling a safe rebuild.", volume.drive));
        return;
    }

    if checkpoint.last_usn < current.next_usn {
        let mut start_usn = checkpoint.last_usn;
        for _ in 0..16 {
            if start_usn >= current.next_usn || shutdown.load(Ordering::Acquire) { break; }
            match read_journal_page(volume, current, start_usn, u32::MAX, buffer) {
                Ok((next_usn, records)) if next_usn > start_usn => {
                    checkpoint.last_usn = next_usn;
                    if let Err(error) = index.apply_mixed_page(volume_id, &records.v2, &records.v3, &records.v4, checkpoint) {
                        send(format!("{}: journal update failed ({error})", volume.drive));
                        return;
                    }
                    start_usn = next_usn;
                    let _ = events.send(UiEvent::IndexChanged);
                }
                Ok(_) => break,
                Err(error) => {
                    send(format!("{}: journal replay stopped ({error})", volume.drive));
                    return;
                }
            }
        }
    }
}

fn run_indexing(index: Arc<IndexStore>, events: mpsc::Sender<UiEvent>, shutdown: Arc<AtomicBool>) {
    let mut volumes = Vec::new();
    let mut roots: HashMap<u64, String> = HashMap::new();
    let mut last_discovery = None::<Instant>;
    let mut last_count = None;
    let mut replay_buffer = vec![0u8; 1024 * 1024];
    let mut progress = HashMap::new();
    while !shutdown.load(Ordering::Acquire) {
        if last_discovery.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            last_discovery = Some(Instant::now());
            match discover_volumes() {
                Ok(found) => {
                    let next: HashMap<u64, String> = found.iter().map(|v| (volume_key(v), v.drive.clone())).collect();
                    if next != roots || last_count.is_none() {
                        roots = next;
                        let _ = events.send(UiEvent::Volumes(roots.clone()));
                        let _ = events.send(UiEvent::IndexChanged);
                    }
                    if found.is_empty() && (!volumes.is_empty() || last_count.is_none()) {
                        let _ = events.send(UiEvent::Status("No accessible local NTFS volumes found.".into()));
                    }
                    progress.retain(|id, _| roots.contains_key(id));
                    volumes = found;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!("NTFS volume discovery failed: {error}")));
                }
            }
        }
        for volume in &volumes {
            if shutdown.load(Ordering::Acquire) { break; }
            sync_volume(&index, volume, &events, &shutdown, &mut replay_buffer, &mut progress);
        }
        if let Ok(count) = index.entry_count() {
            if last_count != Some(count) {
                last_count = Some(count);
                let _ = events.send(UiEvent::IndexCount(count));
            }
        }
        for _ in 0..10 {
            if shutdown.load(Ordering::Acquire) { break; }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(windows)]
fn ensure_elevated() -> Result<bool, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let is_admin = unsafe { IsUserAnAdmin() } != 0;
    if is_admin { return Ok(false); }
    if std::env::args_os().any(|arg| arg == "--elevated-relaunch") {
        return Err("Elevated relaunch did not obtain administrator rights.".into());
    }

    let executable = std::env::current_exe()
        .map_err(|error| format!("Cannot locate executable: {error}"))?;
    let operation: Vec<u16> = "runas".encode_utf16().chain(Some(0)).collect();
    let file: Vec<u16> = executable.as_os_str().encode_wide().chain(Some(0)).collect();
    let parameters: Vec<u16> = "--elevated-relaunch".encode_utf16().chain(Some(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            parameters.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        return Err("Administrator permission was not granted; NTFS indexing was not started.".into());
    }
    Ok(true)
}

#[cfg(windows)]
fn cancel_worker_io(worker: &thread::JoinHandle<()>) {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn CancelSynchronousIo(thread: *mut std::ffi::c_void) -> i32;
    }
    if !worker.is_finished() {
        // ERROR_NOT_FOUND is normal when the thread has no pending synchronous I/O.
        unsafe { CancelSynchronousIo(worker.as_raw_handle()); }
    }
}

fn wait_for_index(index: &std::sync::OnceLock<Result<Arc<IndexStore>, String>>, shutdown: &AtomicBool) -> Option<Arc<IndexStore>> {
    while !shutdown.load(Ordering::Acquire) {
        if let Some(result) = index.get() { return result.as_ref().ok().cloned(); }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

fn main() -> eframe::Result<()> {
    let result = run_app();
    #[cfg(windows)]
    if let Err(error) = &result {
        let raw = error.to_string();
        let description = match load_language() {
            Language::Russian if raw.contains("Administrator permission") =>
                "Для индексации NTFS необходимы права администратора. Запустите RustSearch повторно и подтвердите запрос UAC.",
            Language::Russian if raw.contains("Elevated relaunch") =>
                "Windows не предоставила приложению права администратора. Повторите запуск RustSearch.",
            _ => raw.as_str(),
        };
        let message: Vec<u16> = format!("RustSearch: {description}").encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "RustSearch".encode_utf16().chain(Some(0)).collect();
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(std::ptr::null_mut(), message.as_ptr(), title.as_ptr(), windows_sys::Win32::UI::WindowsAndMessaging::MB_OK | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR); }
    }
    result
}

#[cfg(windows)]
struct InstanceGuard(*mut std::ffi::c_void);
#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0); }
    }
}
#[cfg(windows)]
fn acquire_instance() -> Option<InstanceGuard> {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attributes: *const std::ffi::c_void, owner: i32, name: *const u16) -> *mut std::ffi::c_void;
        fn SetLastError(error: u32);
    }
    let name: Vec<u16> = "Local\\RustSearch-Instance".encode_utf16().chain(Some(0)).collect();
    unsafe { SetLastError(0); }
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    if !handle.is_null() && error != 183 { return Some(InstanceGuard(handle)); }
    if !handle.is_null() { unsafe { windows_sys::Win32::Foundation::CloseHandle(handle); } }
    let text = match (load_language(), error == 183) {
        (Language::Russian, true) => "RustSearch уже запущен. Откройте его через значок в системном трее.",
        (Language::Russian, false) => "Не удалось создать блокировку единственного экземпляра RustSearch.",
        (Language::English, true) => "RustSearch is already running. Open it from the system tray.",
        (Language::English, false) => "Cannot acquire RustSearch instance lock.",
    };
    let message: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "RustSearch".encode_utf16().chain(Some(0)).collect();
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(std::ptr::null_mut(), message.as_ptr(), title.as_ptr(), 0x40); }
    None
}

fn run_app() -> eframe::Result<()> {
    #[cfg(windows)]
    match ensure_elevated() {
        Ok(true) => return Ok(()),
        Ok(false) => {},
        Err(message) => { return Err(eframe::Error::AppCreation(Box::new(std::io::Error::new(std::io::ErrorKind::PermissionDenied, message)))); }
    }

    #[cfg(windows)]
    let _instance_guard = match acquire_instance() {
        Some(guard) => guard,
        None => return Ok(()),
    };

    // Keep parallel page parsing bounded so indexing does not monopolize CPUs.
    let _ = rayon::ThreadPoolBuilder::new().num_threads(2).build_global();
    let path = database_path();
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            return Err(eframe::Error::AppCreation(Box::new(error)));
        }
    }
    let index = Arc::new(std::sync::OnceLock::<Result<Arc<IndexStore>, String>>::new());

    let (command_tx, command_rx) = mpsc::sync_channel::<WorkerCommand>(1);
    let (event_tx, event_rx) = mpsc::channel::<UiEvent>();

    let shutdown = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicU64::new(0));
    let init_index = Arc::clone(&index);
    let init_events = event_tx.clone();
    let _ = event_tx.send(UiEvent::Status("Opening index database…".into()));
    let initializer = thread::spawn(move || {
        let progress_events = init_events.clone();
        let result = IndexStore::open_with_progress(&path, move |stage, done, total| {
            let _ = progress_events.send(UiEvent::DatabaseProgress(stage.to_owned(), done, total));
        }).map(Arc::new).map_err(|error| format!("Cannot open RustSearch index: {error}"));
        let event = match &result { Ok(_) => UiEvent::Status("Index database ready.".into()), Err(error) => UiEvent::IndexOpenFailed(error.clone()) };
        let _ = init_index.set(result);
        let _ = init_events.send(event);
    });
    let search_generation = Arc::clone(&generation);
    let metadata_generation = Arc::clone(&generation);
    let search_shutdown = Arc::clone(&shutdown);
    let search_index = Arc::clone(&index);
    let search_events = event_tx.clone();
    let metadata_queue = Arc::new((Mutex::new(None::<(u64, Vec<IndexedEntry>, HashMap<u64, String>)>), std::sync::Condvar::new()));
    let search_metadata = Arc::clone(&metadata_queue);
    let metadata_shutdown = Arc::clone(&shutdown);
    let metadata_events = event_tx.clone();
    let metadata_worker = thread::spawn(move || {
        #[cfg(windows)]
        let com_initialized = unsafe { windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32) } >= 0;
        let mut icon_cache = shell_icons::IconCache::default();
        let mut metadata_cache: HashMap<(u64, u128), (i64, Instant, FileDetails)> = HashMap::new();
        let (lock, wake) = &*metadata_queue;
        while !metadata_shutdown.load(Ordering::Acquire) {
            let Ok(pending) = lock.lock() else { break; };
            let Ok((mut pending, _)) = wake.wait_timeout_while(pending, Duration::from_millis(100), |p| p.is_none() && !metadata_shutdown.load(Ordering::Acquire)) else { break; };
            let Some((id, results, roots)) = pending.take() else { continue; };
            drop(pending);
            let mut details = HashMap::new();
            let mut icons: HashMap<String, shell_icons::Pixels> = HashMap::new();
            let mut last_update = Instant::now();
            for entry in &results {
                if metadata_shutdown.load(Ordering::Acquire) || metadata_generation.load(Ordering::Acquire) != id { break; }
                let key = entry_key(entry);
                let Some(root) = roots.get(&entry.volume_id) else { continue; };
                let path = if entry.path.is_empty() {
                    String::new()
                } else {
                    format!("{}\\{}", root.trim_end_matches('\\'), entry.path.trim_start_matches('\\'))
                };
                let kind = file_kind_key(entry);
                let icon_key = icon_cache_key(entry, &path);
                if icons.len() < shell_icons::CACHE_LIMIT && !icons.contains_key(&icon_key) {
                    let pixels = if icon_key == path {
                        icon_cache.get_path(&path).or_else(|| icon_cache.get(&kind))
                    } else {
                        icon_cache.get(&kind)
                    };
                    if let Some(pixels) = pixels { icons.insert(icon_key, pixels); }
                }
                if let Some((usn, loaded, cached)) = metadata_cache.get(&key) {
                    if *usn == entry.usn && loaded.elapsed() < Duration::from_secs(5) {
                        details.insert(key, cached.clone()); continue;
                    }
                }
                let metadata_path = std::path::PathBuf::from(&path);
                // Never fall back to root\\filename: an incomplete parent chain
                // could otherwise return metadata for an unrelated same-named file.
                let metadata = if path.is_empty() {
                    None
                } else {
                    std::fs::metadata(&metadata_path)
                        .or_else(|_| std::fs::symlink_metadata(&metadata_path)).ok()
                };
                let detail = match metadata {
                    Some(meta) => FileDetails {
                        size: meta.is_file().then(|| meta.len()),
                        modified: meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|t| t.as_secs()),
                    },
                    None => FileDetails { size: None, modified: None },
                };
                if metadata_cache.len() >= 4096 && !metadata_cache.contains_key(&key) {
                    if let Some(old) = metadata_cache.keys().next().copied() { metadata_cache.remove(&old); }
                }
                metadata_cache.insert(key, (entry.usn, Instant::now(), detail.clone()));
                details.insert(key, detail);
                if last_update.elapsed() >= Duration::from_millis(120) && metadata_generation.load(Ordering::Acquire) == id {
                    let _ = metadata_events.send(UiEvent::Metadata(id, details.clone(), icons.clone()));
                    last_update = Instant::now();
                }
            }
            if metadata_generation.load(Ordering::Acquire) == id && !metadata_shutdown.load(Ordering::Acquire) {
                let _ = metadata_events.send(UiEvent::Metadata(id, details, icons));
            }
        }
        #[cfg(windows)]
        if com_initialized { unsafe { windows_sys::Win32::System::Com::CoUninitialize(); } }
    });
    let search_worker = thread::spawn(move || {
        let Some(search_index) = wait_for_index(&search_index, &search_shutdown) else {
            // The initializer owns the authoritative database error event.
            // Avoid replacing its useful message with a generic shutdown error.
            drop(command_rx);
            return;
        };
        while !search_shutdown.load(Ordering::Acquire) {
            let command = match command_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(command) => command,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if search_shutdown.load(Ordering::Acquire) { break; }
            match command {
                WorkerCommand::Search(id, query, roots) => {
                    if search_generation.load(Ordering::Acquire) != id { continue; }
                    let (base_query, filters) = split_query_filters(&query);
                    let result = search_index.search_filtered(&base_query, 500, || {
                        search_shutdown.load(Ordering::Acquire) || search_generation.load(Ordering::Acquire) != id
                    }, |entry| matches_query_filters(entry, &roots, &filters));
                    if search_generation.load(Ordering::Acquire) != id { continue; }
                    match result {
                        Ok(results) => {
                            let _ = search_events.send(UiEvent::SearchResults(id, results.clone()));
                            let (lock, wake) = &*search_metadata;
                            if let Ok(mut pending) = lock.lock() { *pending = Some((id, results, roots)); wake.notify_one(); }

                        }
                        Err(error) => { let _ = search_events.send(UiEvent::SearchError(id, format!("Search failed: {error}"))); }
                    }
                }
            }
        }
    });

    let indexing_index = Arc::clone(&index);
    let indexing_events = event_tx.clone();
    let indexing_shutdown = Arc::clone(&shutdown);
    let indexing_worker = thread::spawn(move || {
        if let Some(index) = wait_for_index(&indexing_index, &indexing_shutdown) {
            run_indexing(index, indexing_events, indexing_shutdown);
        }
    });

    let event_context = Arc::new(Mutex::new(None::<egui::Context>));
    #[cfg(windows)]
    let tray_context = Arc::clone(&event_context);
    #[cfg(windows)]
    let create_tray = move || {
        use tray_icon::{menu::{Menu, MenuItem, MenuEvent}, Icon, TrayIconBuilder};
        let menu = Menu::new();
        let language = load_language();
        let show = MenuItem::new(if language == Language::Russian { "Открыть RustSearch" } else { "Open RustSearch" }, true, None);
        let exit = MenuItem::new(if language == Language::Russian { "Выход" } else { "Exit" }, true, None);
        let _ = menu.append(&show);
        let _ = menu.append(&exit);
        let show_id = show.id().clone();
        let exit_id = exit.id().clone();
        let tray_events = event_tx.clone();
        let repaint = Arc::clone(&tray_context);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == show_id { let _ = tray_events.send(UiEvent::TrayShow); }
            if event.id == exit_id { let _ = tray_events.send(UiEvent::TrayExit); }
            if let Ok(context) = repaint.lock() { if let Some(context) = context.as_ref() { context.request_repaint(); } }
        }));
        let icon = Icon::from_rgba(branding::rgba(32), 32, 32).expect("valid tray icon");
        match TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("RustSearch").with_icon(icon).build() {
            Ok(icon) => Some(icon),
            Err(error) => { eprintln!("Cannot create system tray icon: {error}"); None }
        }
    };

    #[cfg(windows)]
    let tray_storage = std::rc::Rc::new(std::cell::RefCell::new(None));
    #[cfg(windows)]
    let tray_for_app = tray_storage.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("RustSearch")
            .with_icon(Arc::new(egui::IconData { rgba: branding::rgba(64), width: 64, height: 64 }))
            .with_inner_size([980.0, 680.0])
            .with_min_inner_size([680.0, 460.0]),
        ..Default::default()
    };

    let app_shutdown = Arc::clone(&shutdown);
    let result = eframe::run_native(
        "RustSearch",
        options,
        Box::new(move |creation_context| {
            if let Ok(mut context) = event_context.lock() { *context = Some(creation_context.egui_ctx.clone()); }
            #[cfg(windows)]
            let tray_available = { let tray = create_tray(); let available = tray.is_some(); *tray_for_app.borrow_mut() = tray; available };
            #[cfg(not(windows))]
            let tray_available = false;
            let app = RustSearchApp::new(command_tx, event_rx, tray_available, app_shutdown, generation);
            creation_context.egui_ctx.set_visuals(if app.dark_theme { egui::Visuals::dark() } else { egui::Visuals::light() });
            Ok(Box::new(app))
        }),
    );
    shutdown.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !(search_worker.is_finished() && indexing_worker.is_finished() && metadata_worker.is_finished()) && Instant::now() < deadline {
        #[cfg(windows)]
        {
            cancel_worker_io(&indexing_worker);
            cancel_worker_io(&metadata_worker);
        }
        thread::sleep(Duration::from_millis(20));
    }
    if search_worker.is_finished() { let _ = search_worker.join(); }
    if indexing_worker.is_finished() { let _ = indexing_worker.join(); }
    if metadata_worker.is_finished() { let _ = metadata_worker.join(); }
    if initializer.is_finished() { let _ = initializer.join(); }
    result
}

 
#[cfg(test)]
mod app_tests {
    use super::*;

    #[test]
    fn query_filters_are_case_insensitive() {
        let (query, filters) = split_query_filters("EXT:.PDF TYPE:FOLDER VOLUME:c:");
        assert!(query.is_empty());
        assert_eq!(filters.extension.as_deref(), Some("pdf"));
        assert_eq!(filters.kind, Some(true));
        assert_eq!(filters.volume.as_deref(), Some("c:"));
    }

    #[test]
    fn invalid_empty_extension_is_not_treated_as_a_filter() {
        let (query, filters) = split_query_filters("ext:.. report");
        assert_eq!(query, "ext:.. report");
        assert!(filters.extension.is_none());
    }

    #[test]
    fn ordinary_scoped_queries_are_preserved() {
        let (query, filters) = split_query_filters(r"name:report C:\Users");
        assert_eq!(query, r"name:report C:\Users");
        assert!(filters.extension.is_none());
        assert!(filters.kind.is_none());
        assert!(filters.volume.is_none());
    }

    #[test]
    fn size_and_utc_formatting_are_stable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_utc(0), "1970-01-01 00:00");
    }

    #[test]
    fn uppercase_search_operator_highlights_filename_matches() {
        let job = highlighted_name("AnnualReport.pdf", "NAME:REPORT", false, egui::Color32::WHITE);
        assert!(job.sections.iter().any(|section| section.format.background == egui::Color32::from_rgb(240, 190, 65)));
    }

    #[test]
    fn icon_cache_uses_shared_type_icons_for_regular_files() {
        let entry = IndexedEntry {
            volume_id: 1,
            file_reference_number: 2,
            parent_file_reference_number: 5,
            usn: 10,
            reason: 0,
            file_attributes: 0x80,
            name: "report.pdf".into(),
            path: "docs\\report.pdf".into(),
        };
        assert_eq!(icon_cache_key(&entry, r"C:\docs\report.pdf"), "pdf");
    }

    #[test]
    fn icon_cache_uses_individual_icons_only_for_executables_and_ico_files() {
        let exe = IndexedEntry {
            volume_id: 1, file_reference_number: 2, parent_file_reference_number: 5,
            usn: 10, reason: 0, file_attributes: 0x80,
            name: "tool.EXE".into(), path: "tool.EXE".into(),
        };
        assert_eq!(icon_cache_key(&exe, r"C:\tool.EXE"), r"C:\tool.EXE");
    }
}
