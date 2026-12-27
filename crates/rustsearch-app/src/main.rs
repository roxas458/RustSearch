use eframe::egui;
use rustsearch_ntfs::{
    discover_volumes, enumerate_mft_page, query_journal, read_journal_page, wait_journal_page,
    IndexCheckpoint, IndexStore, IndexedEntry,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

enum WorkerCommand {
    Search(String),
}

enum UiEvent {
    SearchResults(String, Vec<IndexedEntry>),
    Volumes(HashMap<u64, String>),
    Status(String),
    IndexChanged,
}

struct RustSearchApp {
    query: String,
    results: Vec<IndexedEntry>,
    status: String,
    command_tx: mpsc::SyncSender<WorkerCommand>,
    event_rx: mpsc::Receiver<UiEvent>,
    pending_search: Option<Instant>,
    last_submitted_query: String,
    volume_roots: HashMap<u64, String>,
}

impl RustSearchApp {
    fn new(command_tx: mpsc::SyncSender<WorkerCommand>, event_rx: mpsc::Receiver<UiEvent>) -> Self {
        Self {
            query: String::new(),
            results: Vec::new(),
            status: "Opening local index…".into(),
            command_tx,
            event_rx,
            pending_search: None,
            last_submitted_query: String::new(),
            volume_roots: HashMap::new(),
        }
    }
}

impl eframe::App for RustSearchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                UiEvent::SearchResults(query, results) if query == self.query => self.results = results,
                UiEvent::SearchResults(_, _) => {},
                UiEvent::Volumes(volumes) => self.volume_roots = volumes,
                UiEvent::Status(status) => self.status = status,
                UiEvent::IndexChanged => {
                    if !self.query.trim().is_empty() {
                        self.last_submitted_query.clear();
                        self.pending_search = Some(Instant::now() + Duration::from_millis(25));
                    }
                },
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                ui.heading("RustSearch");
                ui.label(egui::RichText::new("0.1.0 DEV")
                    .small().color(egui::Color32::from_rgb(100, 170, 230)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("NTFS").small().weak());
                });
            });
            ui.add_space(6.0);
            ui.label("Search indexed files and folders.");
            ui.add_space(14.0);

            let response = ui.add_sized(
                [ui.available_width(), 42.0],
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Search files…  name:report  path:Users\\Documents")
                    .font(egui::TextStyle::Heading),
            );
            if response.changed() {
                self.pending_search = Some(Instant::now() + Duration::from_millis(140));
            }
            if self.pending_search.is_some_and(|deadline| Instant::now() >= deadline) {
                if self.query != self.last_submitted_query {
                    match self.command_tx.try_send(WorkerCommand::Search(self.query.clone())) {
                        Ok(()) => {
                            self.last_submitted_query = self.query.clone();
                            self.pending_search = None;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(_)) => {
                            self.pending_search = Some(Instant::now() + Duration::from_millis(25));
                            ui.ctx().request_repaint_after(Duration::from_millis(25));
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            self.pending_search = None;
                        }
                    }
                } else {
                    self.pending_search = None;
                }
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status).small().weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(if self.results.len() == 500 { "500+ results (limit reached)".to_owned() } else { format!("{} results", self.results.len()) }).small().weak());
                });
            });
            ui.separator();

            if self.query.trim().is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(46.0);
                    ui.label(egui::RichText::new("⌕").size(42.0).color(egui::Color32::GRAY));
                    ui.heading("Search your indexed files");
                    ui.label("The index is stored on disk and updated from the NTFS USN Journal.");
                });
            } else if self.results.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(30.0);
                    ui.label("No matching files found.");
                });
            } else {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    egui::Grid::new("search_results").striped(true).show(ui, |ui| {
                        ui.strong("Name");
                        ui.strong("Path");
                        ui.strong("Volume");
                                                ui.strong("Open");
                        ui.end_row();
                        for entry in &self.results {
                            let root = self.volume_roots.get(&entry.volume_id).cloned().unwrap_or_default();
                            let full_path = format!("{}\\{}", root.trim_end_matches('\\'), entry.path);
                            let name_response = ui.label(&entry.name).on_hover_text(format!("{}\nFRN: {:X}", full_path, entry.file_reference_number));
                            name_response.context_menu(|ui| {
                                if ui.button("Open").clicked() {
                                    if entry.file_attributes & 0x10 != 0 {
                                        let _ = Command::new("explorer.exe").arg(&full_path).spawn();
                                    } else {
                                        let _ = Command::new("explorer.exe").arg(format!("/select,{}", full_path)).spawn();
                                    }
                                    ui.close_menu();
                                }
                                if ui.button("Open containing folder").clicked() {
                                    let folder = std::path::Path::new(&full_path)
                                        .parent()
                                        .map(std::path::Path::to_path_buf)
                                        .unwrap_or_else(|| std::path::PathBuf::from(&root));
                                    let _ = Command::new("explorer.exe").arg(folder).spawn();
                                    ui.close_menu();
                                }
                                if ui.button("Copy full path").clicked() {
                                    ui.ctx().copy_text(full_path.clone());
                                    ui.close_menu();
                                }
                                if ui.button("Copy filename").clicked() {
                                    ui.ctx().copy_text(entry.name.clone());
                                    ui.close_menu();
                                }
                            });
                            ui.add(egui::Label::new(&entry.path).truncate()).on_hover_text(&full_path);
                            ui.label(if root.is_empty() { format!("{:08X}", entry.volume_id) } else { root.clone() });
                            if ui.small_button("Open").clicked() && !root.is_empty() {
                                if entry.file_attributes & 0x10 != 0 {
                                    let _ = Command::new("explorer.exe").arg(&full_path).spawn();
                                } else {
                                    let _ = Command::new("explorer.exe").arg(format!("/select,{}", full_path)).spawn();
                                }
                            }
                            ui.end_row();
                        }
                    });
                });
            }

            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("NTFS • Name, path and substring search").small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("Windows 10 / 11").small().weak());
                    });
                });
            });
        });

        ctx.request_repaint_after(Duration::from_millis(40));
    }
}

fn volume_key(volume: &rustsearch_ntfs::NtfsVolume) -> u64 {
    // The NTFS serial is not guaranteed globally unique. Mix in the drive
    // letter so simultaneously mounted volumes cannot overwrite each other's
    // FRN/checkpoint namespace.
    ((volume.serial_number as u64) << 8) | volume.drive.as_bytes().first().copied().unwrap_or(0) as u64
}

fn database_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("RustSearch").join("index.redb")
}

fn sync_volume(index: &IndexStore, volume: &rustsearch_ntfs::NtfsVolume,
    events: &mpsc::Sender<UiEvent>) {
    let volume_id = volume_key(volume);
    let send = |message: String| { let _ = events.send(UiEvent::Status(message)); };
    let journal = match query_journal(volume) {
        Ok(journal) => journal,
        Err(error) => { send(format!("{}: journal unavailable ({error})", volume.drive)); return; }
    };

    let saved = match index.checkpoint(volume_id) {
        Ok(saved) => saved,
        Err(error) => {
            send(format!("{}: checkpoint read failed ({error})", volume.drive));
            return;
        }
    };

    let resumable = saved.filter(|checkpoint| {
        checkpoint.journal_id == journal.journal_id
            && checkpoint.last_usn >= journal.lowest_valid_usn
            && checkpoint.last_usn <= journal.next_usn
    });

    let mut baseline = match resumable {
        Some(checkpoint) if checkpoint.mft_complete => None,
        Some(checkpoint) => Some(checkpoint),
        None => {
            send(format!("Building index for {}…", volume.drive));
            if let Err(error) = index.clear_volume(volume_id) {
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
                send(format!("{}: cannot initialize index ({error})", volume.drive));
                return;
            }
            Some(initial)
        }
    };

    if let Some(mut checkpoint) = baseline.take() {
        let snapshot_usn = checkpoint.last_usn;
        let mut cursor = rustsearch_ntfs::EnumerationCheckpoint {
            next_file_reference_number: checkpoint.next_file_reference_number,
            low_usn: 0,
            high_usn: snapshot_usn,
        };
        loop {
            match enumerate_mft_page(volume, cursor) {
                Ok((records, next, page_completed)) => {
                    checkpoint.next_file_reference_number = next.next_file_reference_number;
                    if let Err(error) = index.apply_mixed_page(volume_id, &records.v2, &records.v3, &records.v4, checkpoint) {
                        send(format!("{}: MFT page write failed ({error})", volume.drive));
                        return;
                    }
                    cursor = next;
                    if page_completed {
                        checkpoint.mft_complete = true;
                        if let Err(error) = index.apply_usn_page(volume_id, &[], checkpoint) {
                            send(format!("{}: cannot finalize initial index ({error})", volume.drive));
                            return;
                        }
                        break;
                    }
                    // Yield between bounded MFT pages to keep CPU usage modest.
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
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
        || checkpoint.last_usn < current.lowest_valid_usn
        || checkpoint.last_usn > current.next_usn {
        send(format!("{}: journal changed; scheduling a safe rebuild.", volume.drive));
        return;
    }

    if checkpoint.last_usn < current.next_usn {
        let mut start_usn = checkpoint.last_usn;
        let mut buffer = vec![0u8; 1024 * 1024];
        while start_usn < current.next_usn {
            match read_journal_page(volume, current, start_usn, u32::MAX, &mut buffer) {
                Ok((next_usn, records)) if next_usn > start_usn => {
                    checkpoint.last_usn = next_usn;
                    if let Err(error) = index.apply_mixed_page(volume_id, &records.v2, &records.v3, &records.v4, checkpoint) {
                        send(format!("{}: journal update failed ({error})", volume.drive));
                        return;
                    }
                    start_usn = next_usn;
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

fn monitor_volume(index: &IndexStore, volume: &rustsearch_ntfs::NtfsVolume,
    events: &mpsc::Sender<UiEvent>) {
    let volume_id = volume_key(volume);
    let send = |message: String| { let _ = events.send(UiEvent::Status(message)); };
    let mut buffer = vec![0u8; 256 * 1024];
    let journal = match query_journal(volume) {
            Ok(journal) => journal,
            Err(error) => { send(format!("{}: USN monitor reconnecting ({error})", volume.drive)); return; }
        };
        let mut checkpoint = match index.checkpoint(volume_id) {
            Ok(Some(checkpoint)) if checkpoint.mft_complete => checkpoint,
            _ => { send(format!("{}: index checkpoint unavailable; returning to synchronization.", volume.drive)); return; }
        };
        if checkpoint.journal_id != journal.journal_id
            || checkpoint.last_usn < journal.lowest_valid_usn
            || checkpoint.last_usn > journal.next_usn {
            send(format!("{}: USN journal changed; monitor requires index recovery.", volume.drive));
            return;
        }
        match wait_journal_page(volume, journal, checkpoint.last_usn, u32::MAX, 1_000, &mut buffer) {
            Ok((next_usn, records)) if next_usn > checkpoint.last_usn => {
                checkpoint.last_usn = next_usn;
                if let Err(error) = index.apply_mixed_page(volume_id, &records.v2, &records.v3, &records.v4, checkpoint) {
                    send(format!("{}: live index update failed ({error})", volume.drive));
                } else {
                    send(format!("{}: index live • {} change records", volume.drive, records.len()));
                    let _ = events.send(UiEvent::IndexChanged);
                }
            }
            Ok(_) => {}
            Err(error) => {
                send(format!("{}: USN monitor reconnecting ({error})", volume.drive));
            }
        }
}

fn run_indexing(index: Arc<IndexStore>, events: mpsc::Sender<UiEvent>) {
    let volumes = match discover_volumes() {
        Ok(volumes) => volumes,
        Err(error) => {
            let _ = events.send(UiEvent::Status(format!("NTFS volume discovery failed: {error}")));
            return;
        }
    };
    let roots = volumes.iter().map(|volume| (volume_key(volume), volume.drive.clone())).collect();
    let _ = events.send(UiEvent::Volumes(roots));
    if volumes.is_empty() {
        let _ = events.send(UiEvent::Status("No accessible fixed NTFS volumes found.".into()));
        return;
    }

    for volume in &volumes {
        sync_volume(&index, volume, &events);
    }
    let _ = events.send(UiEvent::Status("Index synchronized. Waiting for native NTFS change notifications…".into()));
    // Each volume uses a blocking USN Journal read with a bounded timeout.
    // The timeout lets the worker rotate across mounted volumes without polling
    // the filesystem or consuming a CPU core while the machine is idle.
    loop {
        for volume in &volumes {
            monitor_volume(&index, volume, &events);
            sync_volume(&index, volume, &events);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn main() -> eframe::Result<()> {
    // Keep parallel page parsing bounded so indexing does not monopolize CPUs.
    let _ = rayon::ThreadPoolBuilder::new().num_threads(2).build_global();
    let path = database_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let index = match IndexStore::open(&path) {
        Ok(index) => Arc::new(index),
        Err(error) => {
            eprintln!("Cannot open RustSearch index: {error}");
            return Err(eframe::Error::AppCreation(Box::new(error)));
        }
    };

    let (command_tx, command_rx) = mpsc::sync_channel::<WorkerCommand>(1);
    let (event_tx, event_rx) = mpsc::channel::<UiEvent>();

    let search_index = Arc::clone(&index);
    let search_events = event_tx.clone();
    thread::spawn(move || {
        while let Ok(command) = command_rx.recv() {
            match command {
                WorkerCommand::Search(query) => {
                    let result = search_index.search(&query, 500);
                    match result {
                        Ok(results) => { let _ = search_events.send(UiEvent::SearchResults(query, results)); }
                        Err(error) => { let _ = search_events.send(UiEvent::Status(format!("Search failed: {error}"))); }
                    }
                }
            }
        }
    });

    let indexing_index = Arc::clone(&index);
    let indexing_events = event_tx.clone();
    thread::spawn(move || run_indexing(indexing_index, indexing_events));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("RustSearch")
            .with_inner_size([980.0, 680.0])
            .with_min_inner_size([680.0, 460.0]),
        ..Default::default()
    };

    eframe::run_native(
        "RustSearch",
        options,
        Box::new(move |_creation_context| Ok(Box::new(RustSearchApp::new(command_tx, event_rx)))),
    )
}
