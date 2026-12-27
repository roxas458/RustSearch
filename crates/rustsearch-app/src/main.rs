use eframe::egui;
use rustsearch_ntfs::{
    discover_volumes, enumerate_mft_page, query_journal, read_journal_page,
    IndexCheckpoint, IndexStore, IndexedEntry, JournalState,
};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

enum WorkerCommand {
    Search(String),
}

enum UiEvent {
    SearchResults(Vec<IndexedEntry>),
    Status(String),
}

struct RustSearchApp {
    query: String,
    results: Vec<IndexedEntry>,
    status: String,
    command_tx: mpsc::Sender<WorkerCommand>,
    event_rx: mpsc::Receiver<UiEvent>,
    pending_search: Option<Instant>,
    last_submitted_query: String,
}

impl RustSearchApp {
    fn new(command_tx: mpsc::Sender<WorkerCommand>, event_rx: mpsc::Receiver<UiEvent>) -> Self {
        Self {
            query: String::new(),
            results: Vec::new(),
            status: "Opening local index…".into(),
            command_tx,
            event_rx,
            pending_search: None,
            last_submitted_query: String::new(),
        }
    }
}

impl eframe::App for RustSearchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                UiEvent::SearchResults(results) => self.results = results,
                UiEvent::Status(status) => self.status = status,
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
                    .hint_text("Type a filename or its beginning…")
                    .font(egui::TextStyle::Heading),
            );
            if response.changed() {
                self.pending_search = Some(Instant::now() + Duration::from_millis(140));
            }
            if self.pending_search.is_some_and(|deadline| Instant::now() >= deadline) {
                if self.query != self.last_submitted_query {
                    let _ = self.command_tx.send(WorkerCommand::Search(self.query.clone()));
                    self.last_submitted_query = self.query.clone();
                }
                self.pending_search = None;
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status).small().weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(format!("{} results", self.results.len())).small().weak());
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
                        ui.strong("Volume");
                        ui.strong("File reference");
                        ui.end_row();
                        for entry in &self.results {
                            ui.label(&entry.name);
                            ui.label(format!("{:08X}", entry.volume_id));
                            ui.label(format!("{:X}", entry.file_reference_number));
                            ui.end_row();
                        }
                    });
                });
            }

            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Disk-backed index • Prefix search").small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("Windows 10 / 11").small().weak());
                    });
                });
            });
        });

        ctx.request_repaint_after(Duration::from_millis(40));
    }
}

fn database_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    base.join("RustSearch").join("index.redb")
}

fn run_indexing(index: Arc<IndexStore>, events: mpsc::Sender<UiEvent>) {
    let send_status = |message: String| {
        let _ = events.send(UiEvent::Status(message));
    };

    let volumes = match discover_volumes() {
        Ok(volumes) => volumes,
        Err(error) => {
            send_status(format!("NTFS volume discovery failed: {error}"));
            return;
        }
    };

    if volumes.is_empty() {
        send_status("No accessible fixed NTFS volumes found.".into());
        return;
    }

    for volume in volumes {
        let volume_id = volume.serial_number as u64;
        send_status(format!("Checking {}…", volume.drive));
        let initial_journal = match query_journal(&volume) {
            Ok(journal) => journal,
            Err(error) => {
                send_status(format!("{}: journal unavailable ({error})", volume.drive));
                continue;
            }
        };

        let state = match index.journal_state(volume_id, initial_journal) {
            Ok(state) => state,
            Err(error) => {
                send_status(format!("{}: index check failed ({error})", volume.drive));
                continue;
            }
        };

        let mut saved = match index.checkpoint(volume_id) {
            Ok(value) => value.unwrap_or_default(),
            Err(error) => {
                send_status(format!("{}: checkpoint read failed ({error})", volume.drive));
                continue;
            }
        };

        if state == JournalState::FullRescanRequired {
            send_status(format!("Building initial index for {}…", volume.drive));
            if let Err(error) = index.clear_volume(volume_id) {
                send_status(format!("{}: cannot reset stale index ({error})", volume.drive));
                continue;
            }
            saved = IndexCheckpoint {
                journal_id: initial_journal.journal_id,
                last_usn: initial_journal.next_usn,
                next_file_reference_number: 0,
            };
            if let Err(error) = index.apply_usn_page(volume_id, &[], saved) {
                send_status(format!("{}: cannot initialize index ({error})", volume.drive));
                continue;
            }

            let mut cursor = rustsearch_ntfs::EnumerationCheckpoint::from_journal(initial_journal);
            loop {
                match enumerate_mft_page(&volume, cursor) {
                    Ok((records, next, completed)) => {
                        let checkpoint = IndexCheckpoint {
                            journal_id: initial_journal.journal_id,
                            last_usn: initial_journal.next_usn,
                            next_file_reference_number: next.next_file_reference_number,
                        };
                        if let Err(error) = index.apply_usn_page(volume_id, &records, checkpoint) {
                            send_status(format!("{}: MFT page write failed ({error})", volume.drive));
                            break;
                        }
                        cursor = next;
                        if completed {
                            saved = checkpoint;
                            break;
                        }
                    }
                    Err(error) => {
                        send_status(format!("{}: MFT enumeration stopped ({error})", volume.drive));
                        break;
                    }
                }
            }
        }

        // Re-read the journal after the baseline pass. The saved USN cursor
        // points to the journal position captured before MFT enumeration.
        let current_journal = match query_journal(&volume) {
            Ok(journal) => journal,
            Err(error) => {
                send_status(format!("{}: cannot refresh USN journal ({error})", volume.drive));
                continue;
            }
        };
        let checkpoint = match index.checkpoint(volume_id) {
            Ok(Some(checkpoint)) => checkpoint,
            Ok(None) => continue,
            Err(error) => {
                send_status(format!("{}: cannot read replay cursor ({error})", volume.drive));
                continue;
            }
        };

        if checkpoint.journal_id != current_journal.journal_id
            || checkpoint.last_usn < current_journal.lowest_valid_usn
        {
            send_status(format!("{}: journal rolled over; a fresh index is required.", volume.drive));
            continue;
        }

        if checkpoint.last_usn < current_journal.next_usn {
            send_status(format!("Applying recent changes on {}…", volume.drive));
            let mut start_usn = checkpoint.last_usn;
            let mut buffer = vec![0u8; 1024 * 1024];
            while start_usn < current_journal.next_usn {
                match read_journal_page(&volume, current_journal, start_usn, u32::MAX, &mut buffer) {
                    Ok((next_usn, records)) if next_usn > start_usn => {
                        let update = IndexCheckpoint {
                            journal_id: current_journal.journal_id,
                            last_usn: next_usn,
                            next_file_reference_number: checkpoint.next_file_reference_number,
                        };
                        if let Err(error) = index.apply_usn_page(volume_id, &records, update) {
                            send_status(format!("{}: journal update failed ({error})", volume.drive));
                            break;
                        }
                        start_usn = next_usn;
                    }
                    Ok(_) => break,
                    Err(error) => {
                        send_status(format!("{}: journal replay stopped ({error})", volume.drive));
                        break;
                    }
                }
            }
        }
        let _ = saved;
    }

    send_status("Index ready. Search is available.".into());
}

fn main() -> eframe::Result<()> {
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

    let (command_tx, command_rx) = mpsc::channel::<WorkerCommand>();
    let (event_tx, event_rx) = mpsc::channel::<UiEvent>();

    let search_index = Arc::clone(&index);
    let search_events = event_tx.clone();
    thread::spawn(move || {
        while let Ok(command) = command_rx.recv() {
            match command {
                WorkerCommand::Search(query) => {
                    let result = search_index.search(&query, 500);
                    match result {
                        Ok(results) => { let _ = search_events.send(UiEvent::SearchResults(results)); }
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
