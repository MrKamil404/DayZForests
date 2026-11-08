//! Biblioteka assetów zadokowana pod mapą (jak Content Drawer w Unreal Engine):
//! rośliny i presety z miniaturami, podglądem 3D oraz przeciąganiem do paneli wyboru.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};

use eframe::egui::{
    self, text::LayoutJob, Align2, Color32, ColorImage, FontId, Rect, ScrollArea, Sense, Stroke,
    TextureHandle, TextureOptions, Vec2,
};
use forest_core::mask::Rgb8;
use forest_core::model3d::{self, ModelMesh};
use forest_core::preset::ForestProject;
use forest_core::species::{self, normalize_model_name, PlantFile, SpeciesDef};
use forest_core::user_presets::UserPreset;

use crate::i18n::{tf, tr, Lang};
use crate::preview3d::Viewport;

const THUMBNAIL_SIZE: u32 = 256;
const THUMBNAIL_TEXTURE_LIMIT: u32 = 256;
const PREVIEW_TEXTURE_LIMIT: u32 = 1024;
/// Podnieś przy zmianie wyglądu miniatur, żeby stary cache przestał obowiązywać.
const THUMBNAIL_CACHE_VERSION: u32 = 1;
const MAX_TEXTURE_UPLOADS_PER_FRAME: usize = 12;
const WORK_DRIVE: &str = "P:\\";
const TILE_LABEL_HEIGHT: f32 = 36.0;
const TILE_GAP: f32 = 8.0;
const DOCK_DEFAULT_HEIGHT: f32 = 300.0;
const DOCK_MIN_HEIGHT: f32 = 180.0;
const DROP_ZONE_HEIGHT: f32 = 30.0;
/// Ile najważniejszych gatunków pokazuje miniatura presetu.
const PRESET_TILE_SPECIES: usize = 4;
const PRESET_ROW_HEIGHT: f32 = 44.0;
const VIEWPORT_STATS_HEIGHT: f32 = 15.0;
/// Miejsce pod podglądem 3D: linia statystyk i odstęp między widgetami.
const VIEWPORT_FOOTER: Vec2 = Vec2::new(0.0, VIEWPORT_STATS_HEIGHT + 5.0);

const GROUP_OTHER: &str = "Inne";
const GROUP_DEAD: &str = "Martwe drewno";

/// Polecenia, które wykonuje okno główne (dotyczą stanu spoza biblioteki).
pub enum LibraryAction {
    RemoveSpecies(usize),
    AddZoneFromPreset(String),
    CopyPresetToUser(String),
    ImportSpecies,
    ExportSpecies,
    CheckModels,
}

/// Gatunek przeciągany z biblioteki.
pub struct PlantDrag {
    pub species: SpeciesDef,
    key: String,
}

/// Preset przeciągany z biblioteki (klucz: nazwa presetu).
pub struct PresetDrag {
    pub name: String,
    /// Model pokazywany obok kursora podczas przeciągania.
    key: Option<String>,
}

fn drop_zone<T: std::any::Any + Send + Sync>(ui: &mut egui::Ui, text: String) -> Option<Arc<T>> {
    if !egui::DragAndDrop::has_payload_of_type::<T>(ui.ctx()) {
        return None;
    }
    let size = Vec2::new(ui.available_width().max(60.0), DROP_ZONE_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let hovered = response.dnd_hover_payload::<T>().is_some();
    let accent = Color32::from_rgb(90, 160, 240);
    let (fill, stroke) = if hovered {
        (accent.gamma_multiply(0.35), Stroke::new(2.0_f32, accent))
    } else {
        (accent.gamma_multiply(0.10), Stroke::new(1.0_f32, accent.gamma_multiply(0.7)))
    };
    ui.painter().rect(rect, 4.0, fill, stroke);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(12.0),
        Color32::from_gray(225),
    );
    response.dnd_release_payload::<T>()
}

/// Pole upuszczania gatunku; widoczne tylko podczas przeciągania rośliny.
pub fn plant_drop_zone(ui: &mut egui::Ui, lang: Lang) -> Option<Arc<PlantDrag>> {
    drop_zone(ui, tr(lang, "Upuść tutaj gatunek"))
}

/// Pole upuszczania presetu; widoczne tylko podczas przeciągania presetu.
pub fn preset_drop_zone(ui: &mut egui::Ui, text: String) -> Option<Arc<PresetDrag>> {
    drop_zone(ui, text)
}

/// Indeks gatunku w projekcie; brakujący model jest dopisywany do listy.
pub fn species_index_or_add(project: &mut ForestProject, species: &SpeciesDef) -> usize {
    let key = normalize_model_name(&species.model);
    if let Some(i) = project.species.iter().position(|s| normalize_model_name(&s.model) == key) {
        return i;
    }
    project.species.push(species.clone());
    project.species.len() - 1
}

/// Dodaje gatunek z wagą startową, jeśli jeszcze go nie ma na liście.
pub fn add_species_weight(weights: &mut Vec<(usize, f32)>, species: usize) -> bool {
    if weights.iter().any(|(i, _)| *i == species) {
        return false;
    }
    weights.push((species, 1.0));
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DockTab {
    Plants,
    Presets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailsTab {
    Preview,
    Properties,
}

#[derive(Clone, PartialEq, Eq)]
enum PresetFolder {
    All,
    User,
    Group(String),
}

#[derive(Clone)]
struct PresetEntry {
    name: String,
    group: String,
    density_per_ha: f32,
    /// (model, waga), od najważniejszego gatunku.
    weights: Vec<(String, f32)>,
    user: bool,
}

fn sorted_by_weight(mut weights: Vec<(String, f32)>) -> Vec<(String, f32)> {
    weights.sort_by(|a, b| b.1.total_cmp(&a.1));
    weights
}

fn builtin_preset_entries() -> Vec<PresetEntry> {
    species::zone_presets()
        .iter()
        .map(|p| {
            let preset = UserPreset::from_builtin(p);
            PresetEntry {
                name: preset.name,
                group: preset.group,
                density_per_ha: preset.density_per_ha,
                weights: sorted_by_weight(preset.weights),
                user: false,
            }
        })
        .collect()
}

/// Presety użytkownika jako pierwsze; zasłaniają wbudowane o tej samej nazwie,
/// tak jak przy wyszukiwaniu presetu po nazwie w panelach.
fn merge_presets(user: &[UserPreset], builtin: &[PresetEntry]) -> Vec<PresetEntry> {
    let mut all: Vec<PresetEntry> = user
        .iter()
        .map(|p| PresetEntry {
            name: p.name.clone(),
            group: p.group.clone(),
            density_per_ha: p.density_per_ha,
            weights: sorted_by_weight(p.weights.clone()),
            user: true,
        })
        .collect();
    all.extend(builtin.iter().filter(|b| !user.iter().any(|u| u.name == b.name)).cloned());
    all
}

fn matches_preset_folder(entry: &PresetEntry, folder: &PresetFolder) -> bool {
    match folder {
        PresetFolder::All => true,
        PresetFolder::User => entry.user,
        PresetFolder::Group(g) => &entry.group == g,
    }
}

/// Udział gatunku w presecie (0..1).
fn weight_share(weights: &[(String, f32)], weight: f32) -> f32 {
    let total: f32 = weights.iter().map(|(_, w)| w.max(0.0)).sum();
    if total > 0.0 {
        weight.max(0.0) / total
    } else {
        0.0
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Folder {
    All,
    InProject,
    NotInProject,
    Group(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Name,
    Model,
}

/// Pozycja biblioteki: gatunek projektu i/lub plik znaleziony na dysku.
#[derive(Clone)]
struct Entry {
    key: String,
    label: String,
    model: String,
    group: String,
    species: Option<usize>,
    file: Option<PathBuf>,
}

enum DiskIndex {
    NotLoaded,
    Loading(Receiver<Result<Vec<PlantFile>, String>>),
    Ready(HashMap<String, PlantFile>),
    Failed(String),
}

enum Thumb {
    Pending,
    Ready(TextureHandle),
    Failed(String),
}

struct ThumbJob {
    key: String,
    path: PathBuf,
}

type ThumbResult = (String, Result<Vec<u8>, String>);

#[derive(Default)]
struct ThumbQueue {
    jobs: Mutex<Vec<ThumbJob>>,
    ready: Condvar,
}

impl ThumbQueue {
    fn push(&self, job: ThumbJob) {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).push(job);
        self.ready.notify_one();
    }

    /// Najnowsze zgłoszenie jako pierwsze — to kafelki widoczne teraz na ekranie.
    fn pop(&self) -> ThumbJob {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = jobs.pop() {
                return job;
            }
            jobs = self.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("DayZForests").join("thumbnails")
}

/// Nazwa pliku cache zależna od rozmiaru i daty modelu, więc podmieniony model
/// dostaje nową miniaturę bez ręcznego czyszczenia.
fn cache_file(dir: &Path, key: &str, model: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(model).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let safe: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    Some(dir.join(format!(
        "{safe}-{:x}-{modified:x}-v{THUMBNAIL_CACHE_VERSION}.png",
        meta.len()
    )))
}

fn read_cached_thumbnail(path: &Path) -> Option<Vec<u8>> {
    let image = image::open(path).ok()?.to_rgba8();
    (image.width() == THUMBNAIL_SIZE && image.height() == THUMBNAIL_SIZE)
        .then(|| image.into_raw())
}

fn render_new_thumbnail(path: &Path) -> Result<Vec<u8>, String> {
    let mesh = model3d::load_model(path, Path::new(WORK_DRIVE), THUMBNAIL_TEXTURE_LIMIT)?;
    Ok(model3d::render_thumbnail(&mesh, THUMBNAIL_SIZE))
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    let detail = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    format!("Błąd odczytu modelu: {detail}")
}

fn thumbnail_for(job: &ThumbJob, dir: &Path) -> Result<Vec<u8>, String> {
    let cached = cache_file(dir, &job.key, &job.path);
    if let Some(rgba) = cached.as_deref().and_then(read_cached_thumbnail) {
        return Ok(rgba);
    }
    let rgba = render_new_thumbnail(&job.path)?;
    if let Some(file) = cached {
        // Cache jest tylko przyspieszeniem: nieudany zapis nie psuje miniatury.
        let _ = std::fs::create_dir_all(dir);
        let _ = image::save_buffer(
            file,
            &rgba,
            THUMBNAIL_SIZE,
            THUMBNAIL_SIZE,
            image::ColorType::Rgba8,
        );
    }
    Ok(rgba)
}

fn spawn_thumbnail_workers(
    queue: Arc<ThumbQueue>,
    tx: Sender<ThumbResult>,
    ctx: egui::Context,
) {
    let threads = std::thread::available_parallelism()
        .map_or(2, |n| n.get() / 2)
        .clamp(1, 4);
    let dir = cache_dir();
    for _ in 0..threads {
        let (queue, tx, ctx, dir) = (queue.clone(), tx.clone(), ctx.clone(), dir.clone());
        std::thread::spawn(move || loop {
            let job = queue.pop();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                thumbnail_for(&job, &dir)
            }))
            .unwrap_or_else(|p| Err(panic_message(p)));
            if tx.send((job.key, result)).is_err() {
                return;
            }
            ctx.request_repaint();
        });
    }
}

struct Thumbnails {
    items: HashMap<String, Thumb>,
    queue: Arc<ThumbQueue>,
    tx: Sender<ThumbResult>,
    rx: Receiver<ThumbResult>,
    workers_started: bool,
}

impl Default for Thumbnails {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self {
            items: HashMap::new(),
            queue: Arc::default(),
            tx,
            rx,
            workers_started: false,
        }
    }
}

impl Thumbnails {
    fn request(&mut self, ctx: &egui::Context, key: &str, path: &Path) {
        if self.items.contains_key(key) {
            return;
        }
        if !self.workers_started {
            self.workers_started = true;
            spawn_thumbnail_workers(self.queue.clone(), self.tx.clone(), ctx.clone());
        }
        self.items.insert(key.to_string(), Thumb::Pending);
        self.queue.push(ThumbJob { key: key.to_string(), path: path.to_path_buf() });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        for _ in 0..MAX_TEXTURE_UPLOADS_PER_FRAME {
            let Ok((key, result)) = self.rx.try_recv() else {
                return;
            };
            let thumb = match result {
                Ok(rgba) => {
                    let size = [THUMBNAIL_SIZE as usize; 2];
                    let image = ColorImage::from_rgba_unmultiplied(size, &rgba);
                    Thumb::Ready(ctx.load_texture(
                        format!("asset-{key}"),
                        image,
                        TextureOptions::LINEAR,
                    ))
                }
                Err(e) => Thumb::Failed(e),
            };
            self.items.insert(key, thumb);
        }
        // Reszta wyników czeka w kolejce na następną klatkę.
        ctx.request_repaint();
    }
}

type PreviewResult = Result<Arc<ModelMesh>, String>;

#[derive(Default)]
struct Preview {
    viewport: Viewport,
    /// Model pokazywany albo właśnie wczytywany. Ścieżka należy do tożsamości, bo
    /// plik może się znaleźć dopiero po zakończeniu skanowania dysku.
    current: Option<(String, Option<PathBuf>)>,
    rx: Option<Receiver<PreviewResult>>,
    error: Option<String>,
}

impl Preview {
    fn request(&mut self, ctx: &egui::Context, key: &str, path: Option<&Path>) {
        let requested = (key.to_string(), path.map(Path::to_path_buf));
        if self.current.as_ref() == Some(&requested) {
            return;
        }
        self.current = Some(requested);
        self.viewport.set_mesh(None);
        self.error = None;
        self.rx = None;
        let Some(path) = path else {
            return;
        };
        let (tx, rx) = channel();
        self.rx = Some(rx);
        let path = path.to_path_buf();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                model3d::load_model(&path, Path::new(WORK_DRIVE), PREVIEW_TEXTURE_LIMIT)
            }))
            .unwrap_or_else(|p| Err(panic_message(p)));
            let _ = tx.send(result.map(Arc::new));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(mesh)) => {
                self.viewport.set_mesh(Some(mesh));
                self.rx = None;
            }
            Ok(Err(e)) => {
                self.error = Some(e);
                self.rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.rx = None,
        }
    }

    fn loading(&self) -> bool {
        self.rx.is_some()
    }
}

pub struct AssetLibrary {
    pub open: bool,
    disk: DiskIndex,
    tab: DockTab,
    details_tab: DetailsTab,
    show_folders: bool,
    builtin_presets: Option<Vec<PresetEntry>>,
    preset_folder: PresetFolder,
    selected_preset: Option<String>,
    /// Drzewo presetu pokazywane w podglądzie 3D (klucz modelu).
    preset_tree: Option<String>,
    vanilla: HashMap<String, SpeciesDef>,
    thumbs: Thumbnails,
    preview: Preview,
    search: String,
    folder: Folder,
    sort: SortBy,
    tile_size: f32,
    selected: Option<String>,
    confirm_remove: Option<String>,
}

impl Default for AssetLibrary {
    fn default() -> Self {
        Self {
            open: true,
            disk: DiskIndex::NotLoaded,
            tab: DockTab::Plants,
            details_tab: DetailsTab::Preview,
            show_folders: true,
            builtin_presets: None,
            preset_folder: PresetFolder::All,
            selected_preset: None,
            preset_tree: None,
            vanilla: species::vanilla_library()
                .into_iter()
                .map(|s| (normalize_model_name(&s.model), s))
                .collect(),
            thumbs: Thumbnails::default(),
            preview: Preview::default(),
            search: String::new(),
            folder: Folder::All,
            sort: SortBy::Name,
            tile_size: 96.0,
            selected: None,
            confirm_remove: None,
        }
    }
}

fn group_rank(group: &str) -> u8 {
    match group {
        "Iglaste" => 0,
        "Liściaste" => 1,
        "Krzewy" => 2,
        GROUP_DEAD => 3,
        "Bliss (lato)" => 4,
        "Sakhal (zima/mrok)" => 5,
        GROUP_OTHER => 99,
        _ => 50,
    }
}

/// Grupa modelu spoza biblioteki wbudowanej, na podstawie katalogu i prefiksu nazwy.
fn guess_group(file: &PlantFile) -> String {
    let path = file.path.to_string_lossy().to_lowercase();
    let group = if path.contains("plants_bliss") {
        "Bliss (lato)"
    } else if path.contains("plants_sakhal") {
        "Sakhal (zima/mrok)"
    } else if file.model.to_lowercase().starts_with("d_") {
        GROUP_DEAD
    } else if file.model.to_lowercase().starts_with("b_") {
        "Krzewy"
    } else {
        GROUP_OTHER
    };
    group.to_string()
}

fn build_entries(
    project: &ForestProject,
    disk: Option<&HashMap<String, PlantFile>>,
    vanilla: &HashMap<String, SpeciesDef>,
) -> Vec<Entry> {
    let file_of = |key: &str| disk.and_then(|d| d.get(key)).map(|f| f.path.clone());
    let mut entries: Vec<Entry> = project
        .species
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let key = normalize_model_name(&s.model);
            Entry {
                file: file_of(&key),
                label: s.label.clone(),
                model: s.model.clone(),
                group: if s.group.is_empty() { GROUP_OTHER.into() } else { s.group.clone() },
                species: Some(i),
                key,
            }
        })
        .collect();

    if let Some(disk) = disk {
        let in_project: std::collections::HashSet<String> =
            entries.iter().map(|e| e.key.clone()).collect();
        for (key, file) in disk.iter().filter(|(k, _)| !in_project.contains(*k)) {
            let known = vanilla.get(key);
            entries.push(Entry {
                key: key.clone(),
                label: known.map_or_else(|| file.model.clone(), |s| s.label.clone()),
                model: file.model.clone(),
                group: known
                    .filter(|s| !s.group.is_empty())
                    .map_or_else(|| guess_group(file), |s| s.group.clone()),
                species: None,
                file: Some(file.path.clone()),
            });
        }
    }
    entries
}

fn matches_folder(entry: &Entry, folder: &Folder) -> bool {
    match folder {
        Folder::All => true,
        Folder::InProject => entry.species.is_some(),
        Folder::NotInProject => entry.species.is_none(),
        Folder::Group(g) => &entry.group == g,
    }
}

fn matches_search(entry: &Entry, query: &str) -> bool {
    query.is_empty()
        || entry.label.to_lowercase().contains(query)
        || entry.model.to_lowercase().contains(query)
}

fn new_species_from(entry: &Entry, vanilla: &HashMap<String, SpeciesDef>) -> SpeciesDef {
    vanilla.get(&entry.key).cloned().unwrap_or_else(|| {
        SpeciesDef::grouped(&entry.label, &entry.model, 0.9, 1.1, &entry.group)
    })
}

/// Liczba stref i obszarów, które używają gatunku.
fn usage_of(project: &ForestProject, index: usize) -> (usize, usize) {
    let uses = |w: &[(usize, f32)]| w.iter().any(|(i, _)| *i == index);
    let zones = project.zones.iter().filter(|z| uses(&z.species_weights)).count();
    let areas = project
        .areas
        .iter()
        .filter(|a| {
            uses(&a.species_weights) || a.preset_mix.iter().any(|m| uses(&m.species_weights))
        })
        .count();
    (zones, areas)
}

/// Ustawia wagę gatunku w strefie; waga 0 oznacza, że gatunku w strefie nie ma.
fn set_zone_weight(weights: &mut Vec<(usize, f32)>, species: usize, weight: f32) {
    let position = weights.iter().position(|(i, _)| *i == species);
    match position {
        Some(p) if weight <= 0.0 => {
            weights.remove(p);
        }
        Some(p) => weights[p].1 = weight,
        None if weight > 0.0 => weights.push((species, weight)),
        None => {}
    }
}

fn one_line(text: &str, font: FontId, color: Color32, width: f32) -> LayoutJob {
    let mut job = LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping {
        max_width: width,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    job
}

impl AssetLibrary {
    fn poll_disk(&mut self) {
        if matches!(self.disk, DiskIndex::NotLoaded) {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let _ = tx.send(species::game_plant_files());
            });
            self.disk = DiskIndex::Loading(rx);
        }
        if let DiskIndex::Loading(rx) = &self.disk {
            match rx.try_recv() {
                Ok(Ok(files)) => {
                    let mut map = HashMap::with_capacity(files.len());
                    for file in files {
                        map.entry(normalize_model_name(&file.model)).or_insert(file);
                    }
                    self.disk = DiskIndex::Ready(map);
                }
                Ok(Err(e)) => self.disk = DiskIndex::Failed(e),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.disk = DiskIndex::Failed("Skanowanie dysku P: przerwane".into())
                }
            }
        }
    }

    /// Wymusza ponowne skanowanie dysku (np. po zamontowaniu P:).
    fn rescan(&mut self) {
        self.disk = DiskIndex::NotLoaded;
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        lang: Lang,
        project: &mut ForestProject,
        histogram: Option<&[(Rgb8, usize)]>,
        user_presets: &[UserPreset],
    ) -> Vec<LibraryAction> {
        let mut actions = Vec::new();
        if !self.open {
            return actions;
        }
        self.poll_disk();
        self.thumbs.poll(ctx);
        self.preview.poll();

        let disk = match &self.disk {
            DiskIndex::Ready(map) => Some(map),
            _ => None,
        };
        let entries = build_entries(project, disk, &self.vanilla);
        let builtin = self.builtin_presets.get_or_insert_with(builtin_preset_entries);
        let presets = merge_presets(user_presets, builtin);

        let max_height = (ctx.screen_rect().height() * 0.75).max(DOCK_MIN_HEIGHT);
        egui::TopBottomPanel::bottom("asset-dock")
            .resizable(true)
            .default_height(DOCK_DEFAULT_HEIGHT)
            .height_range(DOCK_MIN_HEIGHT..=max_height)
            .show(ctx, |ui| {
                ui.add_space(2.0);
                self.ui_dock_header(ui, lang, project, &mut actions);
                ui.separator();
                match self.tab {
                    DockTab::Plants => {
                        if self.show_folders {
                            egui::SidePanel::left("asset-sources")
                                .resizable(true)
                                .default_width(118.0)
                                .width_range(90.0..=280.0)
                                .show_inside(ui, |ui| self.ui_sources(ui, lang, &entries));
                        }
                        egui::SidePanel::right("asset-details")
                            .resizable(true)
                            .default_width(250.0)
                            .width_range(200.0..=640.0)
                            .show_inside(ui, |ui| {
                                self.ui_details(ui, lang, project, &entries, histogram, &mut actions)
                            });
                        egui::CentralPanel::default().show_inside(ui, |ui| {
                            self.ui_browser(ui, lang, project, &entries, &mut actions)
                        });
                    }
                    DockTab::Presets => {
                        if self.show_folders {
                            egui::SidePanel::left("asset-sources")
                                .resizable(true)
                                .default_width(118.0)
                                .width_range(90.0..=280.0)
                                .show_inside(ui, |ui| self.ui_preset_sources(ui, lang, &presets));
                        }
                        egui::SidePanel::right("asset-details")
                            .resizable(true)
                            .default_width(250.0)
                            .width_range(200.0..=640.0)
                            .show_inside(ui, |ui| {
                                self.ui_preset_details(ui, lang, project, &entries, &presets, &mut actions)
                            });
                        egui::CentralPanel::default().show_inside(ui, |ui| {
                            self.ui_preset_browser(ui, lang, project, &entries, &presets, &mut actions)
                        });
                    }
                }
            });
        self.paint_drag_ghost(ctx, lang, &entries);
        actions
    }

    /// Miniatura i nazwa przy kursorze w trakcie przeciągania.
    fn paint_drag_ghost(&self, ctx: &egui::Context, lang: Lang, entries: &[Entry]) {
        let (key, text) = if let Some(p) = egui::DragAndDrop::payload::<PlantDrag>(ctx) {
            let label = entries
                .iter()
                .find(|e| e.key == p.key)
                .map_or_else(|| p.species.label.clone(), |e| e.label.clone());
            (Some(p.key.clone()), label)
        } else if let Some(p) = egui::DragAndDrop::payload::<PresetDrag>(ctx) {
            (p.key.clone(), tr(lang, &p.name))
        } else {
            return;
        };
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        let Some(pointer) = ctx.pointer_latest_pos() else {
            return;
        };
        egui::Area::new(egui::Id::new("asset-drag-ghost"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pointer + Vec2::new(14.0, 14.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(Thumb::Ready(t)) = key.as_ref().and_then(|k| self.thumbs.items.get(k)) {
                            ui.image(egui::load::SizedTexture::new(t.id(), Vec2::splat(48.0)));
                        }
                        ui.label(text);
                    });
                });
            });
    }

    fn ui_dock_header(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &mut ForestProject,
        actions: &mut Vec<LibraryAction>,
    ) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, DockTab::Plants, tr(lang, "Rośliny"));
            ui.selectable_value(&mut self.tab, DockTab::Presets, tr(lang, "Presety"));
            ui.separator();
            if ui
                .selectable_label(self.show_folders, "☰")
                .on_hover_text(tr(lang, "Pokaż foldery"))
                .clicked()
            {
                self.show_folders = !self.show_folders;
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .desired_width(150.0)
                    .hint_text(tr(lang, "Szukaj...")),
            );
            if !self.search.is_empty() && ui.small_button("✖").clicked() {
                self.search.clear();
            }
            if self.tab == DockTab::Plants {
                egui::ComboBox::from_id_source("asset-sort")
                    .width(110.0)
                    .selected_text(match self.sort {
                        SortBy::Name => tr(lang, "Sortuj: nazwa"),
                        SortBy::Model => tr(lang, "Sortuj: model"),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.sort, SortBy::Name, tr(lang, "Sortuj: nazwa"));
                        ui.selectable_value(&mut self.sort, SortBy::Model, tr(lang, "Sortuj: model"));
                    });
            }
            ui.add_sized(
                [90.0, 18.0],
                egui::Slider::new(&mut self.tile_size, 72.0..=200.0).show_value(false),
            )
            .on_hover_text(tr(lang, "Rozmiar kafelków"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✖").on_hover_text(tr(lang, "Zamknij bibliotekę")).clicked() {
                    self.open = false;
                }
                ui.menu_button(tr(lang, "Opcje"), |ui| {
                    match &self.disk {
                        DiskIndex::Loading(_) | DiskIndex::NotLoaded => {
                            ui.label(tr(lang, "Skanuję P:\\..."));
                        }
                        DiskIndex::Ready(map) => {
                            ui.label(tf(lang, "Modele na P:\\: {0}", &[&map.len().to_string()]));
                        }
                        DiskIndex::Failed(e) => {
                            ui.colored_label(Color32::from_rgb(230, 120, 110), e.as_str());
                        }
                    }
                    ui.separator();
                    if ui.button(tr(lang, "Skanuj ponownie")).clicked() {
                        self.rescan();
                        ui.close_menu();
                    }
                    if ui.button(tr(lang, "+ Własny model"))
                        .on_hover_text(tr(lang, "Dodaj wpis z ręcznie wpisaną nazwą modelu"))
                        .clicked()
                    {
                        let species = SpeciesDef::new("Nowy", "model_1f", 0.9, 1.1);
                        self.selected = Some(normalize_model_name(&species.model));
                        self.tab = DockTab::Plants;
                        self.details_tab = DetailsTab::Properties;
                        project.species.push(species);
                        ui.close_menu();
                    }
                    if ui.button(tr(lang, "Import...")).clicked() {
                        actions.push(LibraryAction::ImportSpecies);
                        ui.close_menu();
                    }
                    if ui.button(tr(lang, "Eksport...")).clicked() {
                        actions.push(LibraryAction::ExportSpecies);
                        ui.close_menu();
                    }
                    if ui
                        .button(tr(lang, "Sprawdź modele"))
                        .on_hover_text(tr(lang, "TB wymaga wpisu w Template Library dla każdego modelu."))
                        .clicked()
                    {
                        actions.push(LibraryAction::CheckModels);
                        ui.close_menu();
                    }
                });
                match &self.disk {
                    DiskIndex::Loading(_) | DiskIndex::NotLoaded => {
                        ui.spinner();
                    }
                    DiskIndex::Failed(e) => {
                        ui.colored_label(Color32::from_rgb(230, 120, 110), tr(lang, "Dysk P:\\ niedostępny"))
                            .on_hover_text(e.as_str());
                    }
                    DiskIndex::Ready(_) => {}
                }
            });
        });
    }

    fn ui_sources(&mut self, ui: &mut egui::Ui, lang: Lang, entries: &[Entry]) {
        let mut groups: Vec<String> = entries.iter().map(|e| e.group.clone()).collect();
        groups.sort_by(|a, b| group_rank(a).cmp(&group_rank(b)).then_with(|| a.cmp(b)));
        groups.dedup();

        let count = |f: &Folder| entries.iter().filter(|e| matches_folder(e, f)).count();
        let mut folder_row = |ui: &mut egui::Ui, folder: Folder, name: String| {
            let text = format!("{name} ({})", count(&folder));
            if ui.selectable_label(self.folder == folder, text).clicked() {
                self.folder = folder;
            }
        };
        ScrollArea::vertical()
            .id_source("asset-folders")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                folder_row(ui, Folder::All, tr(lang, "Wszystkie"));
                folder_row(ui, Folder::InProject, tr(lang, "W projekcie"));
                folder_row(ui, Folder::NotInProject, tr(lang, "Spoza projektu"));
                ui.separator();
                for group in groups {
                    folder_row(ui, Folder::Group(group.clone()), tr(lang, &group));
                }
            });
    }

    fn ui_browser(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &mut ForestProject,
        entries: &[Entry],
        actions: &mut Vec<LibraryAction>,
    ) {
        let query = self.search.trim().to_lowercase();
        let mut visible: Vec<&Entry> = entries
            .iter()
            .filter(|e| matches_folder(e, &self.folder) && matches_search(e, &query))
            .collect();
        match self.sort {
            SortBy::Name => visible.sort_by_cached_key(|e| e.label.to_lowercase()),
            SortBy::Model => visible.sort_by_cached_key(|e| e.key.clone()),
        }

        if self.selected.is_none() {
            self.selected = visible.first().map(|e| e.key.clone());
        }
        if visible.is_empty() {
            ui.centered_and_justified(|ui| ui.weak(tr(lang, "Brak assetów do wyświetlenia")));
            return;
        }

        let tile = Vec2::new(self.tile_size, self.tile_size + TILE_LABEL_HEIGHT);
        let columns = (((ui.available_width() + TILE_GAP) / (tile.x + TILE_GAP)).floor() as usize).max(1);
        let rows = visible.len().div_ceil(columns);
        ui.spacing_mut().item_spacing = Vec2::splat(TILE_GAP);
        ScrollArea::vertical()
            .id_source("asset-grid")
            .auto_shrink([false, false])
            .drag_to_scroll(false)
            .show_rows(ui, tile.y, rows, |ui, range| {
                for row in range {
                    ui.horizontal(|ui| {
                        for entry in visible.iter().skip(row * columns).take(columns) {
                            self.ui_tile(ui, lang, project, entry, tile, actions);
                        }
                    });
                }
            });
    }

    fn ui_tile(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &mut ForestProject,
        entry: &Entry,
        size: Vec2,
        actions: &mut Vec<LibraryAction>,
    ) {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        if !ui.is_rect_visible(rect) {
            return;
        }
        if let Some(file) = &entry.file {
            self.thumbs.request(ui.ctx(), &entry.key, file);
        }
        if response.dragged() && !egui::DragAndDrop::has_any_payload(ui.ctx()) {
            let species = match entry.species {
                Some(i) => project.species[i].clone(),
                None => new_species_from(entry, &self.vanilla),
            };
            egui::DragAndDrop::set_payload(ui.ctx(), PlantDrag { species, key: entry.key.clone() });
        }

        let selected = self.selected.as_deref() == Some(entry.key.as_str());
        let painter = ui.painter_at(rect);
        let background = if response.hovered() {
            Color32::from_rgb(58, 61, 67)
        } else {
            Color32::from_rgb(44, 46, 51)
        };
        painter.rect_filled(rect, 4.0, background);

        let image_rect =
            Rect::from_min_size(rect.min, Vec2::splat(size.x)).shrink(4.0);
        match self.thumbs.items.get(&entry.key) {
            Some(Thumb::Ready(texture)) => {
                let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                painter.image(texture.id(), image_rect, uv, Color32::WHITE);
            }
            Some(Thumb::Pending) => {
                painter.text(
                    image_rect.center(),
                    Align2::CENTER_CENTER,
                    "…",
                    FontId::proportional(22.0),
                    Color32::GRAY,
                );
            }
            Some(Thumb::Failed(_)) | None => {
                painter.text(
                    image_rect.center(),
                    Align2::CENTER_CENTER,
                    "?",
                    FontId::proportional(30.0),
                    Color32::from_gray(110),
                );
            }
        }

        // Pasek typu pod obrazkiem, jak w Content Browserze: kolor gatunku z podglądu mapy.
        let strip_color = entry.species.map_or(Color32::from_gray(80), |i| {
            let c = project.species[i].effective_color(i);
            Color32::from_rgb(c[0], c[1], c[2])
        });
        let strip = Rect::from_min_size(
            egui::pos2(rect.left(), rect.top() + size.x),
            Vec2::new(size.x, 3.0),
        );
        painter.rect_filled(strip, 0.0, strip_color);

        paint_tile_text(ui, &painter, rect, size, &entry.label, &entry.model);

        if entry.species.is_some() {
            painter.text(
                rect.left_top() + Vec2::new(6.0, 4.0),
                Align2::LEFT_TOP,
                "✔",
                FontId::proportional(14.0),
                Color32::from_rgb(120, 210, 140),
            );
        }
        if entry.file.is_none() && matches!(self.disk, DiskIndex::Ready(_)) {
            painter.text(
                rect.right_top() + Vec2::new(-6.0, 4.0),
                Align2::RIGHT_TOP,
                "⚠",
                FontId::proportional(14.0),
                Color32::from_rgb(235, 190, 90),
            );
        }
        if selected {
            painter.rect_stroke(rect.shrink(1.0), 4.0, Stroke::new(2.0_f32, Color32::from_rgb(90, 160, 240)));
        } else if response.hovered() {
            painter.rect_stroke(rect.shrink(0.5), 4.0, Stroke::new(1.0_f32, Color32::from_gray(120)));
        }

        if response.clicked() {
            self.selected = Some(entry.key.clone());
            self.confirm_remove = None;
        }
        if response.double_clicked() && entry.species.is_none() {
            project.species.push(new_species_from(entry, &self.vanilla));
        }
        let failure = match self.thumbs.items.get(&entry.key) {
            Some(Thumb::Failed(e)) => Some(e.clone()),
            _ => None,
        };
        let response = response.on_hover_ui(|ui| {
            ui.strong(entry.label.as_str());
            ui.monospace(entry.model.as_str());
            ui.label(tr(lang, &entry.group));
            match &entry.file {
                Some(file) => ui.small(file.display().to_string()),
                None => ui.colored_label(
                    Color32::from_rgb(235, 190, 90),
                    tr(lang, "Brak pliku modelu na P:\\"),
                ),
            };
            if let Some(e) = &failure {
                ui.colored_label(Color32::from_rgb(230, 120, 110), e.as_str());
            }
        });
        response.context_menu(|ui| {
            match entry.species {
                None => {
                    if ui.button(tr(lang, "Dodaj do projektu")).clicked() {
                        project.species.push(new_species_from(entry, &self.vanilla));
                        ui.close_menu();
                    }
                }
                Some(i) => {
                    if ui.button(tr(lang, "Usuń z projektu")).clicked() {
                        actions.push(LibraryAction::RemoveSpecies(i));
                        ui.close_menu();
                    }
                }
            }
            if ui.button(tr(lang, "Kopiuj nazwę modelu")).clicked() {
                ui.output_mut(|o| o.copied_text = entry.model.clone());
                ui.close_menu();
            }
        });
    }

    fn ui_details(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &mut ForestProject,
        entries: &[Entry],
        histogram: Option<&[(Rgb8, usize)]>,
        actions: &mut Vec<LibraryAction>,
    ) {
        let entry = self
            .selected
            .as_ref()
            .and_then(|key| entries.iter().find(|e| &e.key == key))
            .cloned();
        let Some(entry) = entry else {
            ui.centered_and_justified(|ui| ui.weak(tr(lang, "Wybierz asset, aby zobaczyć podgląd")));
            return;
        };
        self.preview.request(ui.ctx(), &entry.key, entry.file.as_deref());

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.details_tab, DetailsTab::Preview, tr(lang, "Podgląd 3D"));
            ui.selectable_value(&mut self.details_tab, DetailsTab::Properties, tr(lang, "Właściwości"));
        });
        ui.separator();
        match self.details_tab {
            DetailsTab::Preview => {
                let size = ui.available_size() - VIEWPORT_FOOTER;
                self.ui_viewport(ui, lang, size.max(Vec2::splat(40.0)), entry.file.is_some());
            }
            DetailsTab::Properties => {
                ScrollArea::vertical()
                    .id_source("asset-properties")
                    .auto_shrink([false, false])
                    .show(ui, |ui| match entry.species {
                        None => {
                            ui.strong(entry.label.as_str());
                            ui.monospace(entry.model.as_str());
                            ui.label(tr(lang, &entry.group));
                            ui.add_space(6.0);
                            if ui.button(tr(lang, "+ Dodaj do projektu")).clicked() {
                                project.species.push(new_species_from(&entry, &self.vanilla));
                            }
                            ui.small(tr(lang, "Model nie jest jeszcze gatunkiem projektu."));
                        }
                        Some(index) => {
                            self.ui_species_properties(ui, lang, project, index, histogram, actions)
                        }
                    });
            }
        }
    }

    /// Podgląd 3D z komunikatem o stanie wczytywania i statystykami modelu.
    fn ui_viewport(&mut self, ui: &mut egui::Ui, lang: Lang, size: Vec2, has_file: bool) {
        let top_left = ui.cursor().min;
        self.preview.viewport.show(ui, size).on_hover_text(tr(
            lang,
            "LPM: obrót, PPM/środkowy: przesuwanie, kółko: przybliżenie, dwuklik: reset",
        ));
        let center = top_left + size * 0.5;
        let error = self.preview.error.clone().or_else(|| self.preview.viewport.error());
        if self.preview.loading() {
            ui.painter().text(
                center,
                Align2::CENTER_CENTER,
                tr(lang, "Wczytywanie modelu..."),
                FontId::proportional(14.0),
                Color32::LIGHT_GRAY,
            );
        } else if let Some(e) = error {
            let galley = egui::WidgetText::from(e)
                .color(Color32::from_rgb(230, 120, 110))
                .into_galley(ui, Some(true), size.x - 24.0, egui::TextStyle::Small);
            ui.painter().galley(top_left + Vec2::new(12.0, 12.0), galley, Color32::WHITE);
        } else if !has_file {
            ui.painter().text(
                center,
                Align2::CENTER_CENTER,
                tr(lang, "Brak pliku modelu na P:\\"),
                FontId::proportional(13.0),
                Color32::LIGHT_GRAY,
            );
        }
        // Stała wysokość: zawinięty tekst powiększałby panel w każdej klatce.
        let (line, _) = ui.allocate_exact_size(Vec2::new(size.x, VIEWPORT_STATS_HEIGHT), Sense::hover());
        if let Some(mesh) = self.preview.viewport.mesh() {
            let stats = tf(
                lang,
                "{0} trójkątów | tekstury: {1} | wysokość: {2} m",
                &[
                    &mesh.triangles().to_string(),
                    &mesh.textures.len().to_string(),
                    &format!("{:.1}", mesh.height()),
                ],
            );
            let job = one_line(&stats, FontId::proportional(10.5), Color32::from_gray(150), size.x);
            let galley = ui.fonts(|f| f.layout_job(job));
            ui.painter().galley(line.min, galley, Color32::WHITE);
        }
    }

    fn ui_species_properties(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &mut ForestProject,
        index: usize,
        histogram: Option<&[(Rgb8, usize)]>,
        actions: &mut Vec<LibraryAction>,
    ) {
        let (zones, areas) = usage_of(project, index);
        let species = &mut project.species[index];
        egui::Grid::new("asset-props").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
            ui.label(tr(lang, "Nazwa"));
            ui.text_edit_singleline(&mut species.label);
            ui.end_row();
            ui.label(tr(lang, "Model TB"));
            if ui.text_edit_singleline(&mut species.model).changed() {
                // Klucz biblioteki pochodzi z modelu: zaznaczenie idzie za edycją.
                self.selected = Some(normalize_model_name(&species.model));
            }
            ui.end_row();
            ui.label(tr(lang, "Grupa"));
            ui.text_edit_singleline(&mut species.group);
            ui.end_row();
            ui.label(tr(lang, "Skala"));
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut species.scale_min).speed(0.01).clamp_range(0.1..=5.0));
                ui.label("..");
                ui.add(egui::DragValue::new(&mut species.scale_max).speed(0.01).clamp_range(0.1..=5.0));
            });
            ui.end_row();
            ui.label(tr(lang, "Przechył [°]"));
            ui.add(egui::DragValue::new(&mut species.tilt_max_deg).speed(0.1).clamp_range(0.0..=45.0));
            ui.end_row();
            ui.label(tr(lang, "Kolor"));
            ui.horizontal(|ui| {
                let mut rgb = species.effective_color(index);
                if ui.color_edit_button_srgb(&mut rgb).changed() {
                    species.color = Some(Rgb8(rgb));
                }
                if ui
                    .add_enabled(species.color.is_some(), egui::Button::new("⟲ auto").small())
                    .clicked()
                {
                    species.color = None;
                }
            });
            ui.end_row();
        });

        if let Some(hist) = histogram.filter(|h| !h.is_empty()) {
            egui::CollapsingHeader::new(tr(lang, "Kolor z maski"))
                .id_source("asset-mask-colors")
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (color, count) in hist.iter().take(24) {
                            let [r, g, b] = color.0;
                            let (rect, response) =
                                ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
                            ui.painter().rect_filled(rect, 2.0, Color32::from_rgb(r, g, b));
                            if response
                                .on_hover_text(format!("#{r:02X}{g:02X}{b:02X} ({count})"))
                                .clicked()
                            {
                                species.color = Some(*color);
                            }
                        }
                    });
                });
        }

        ui.separator();
        ui.strong(tr(lang, "Użycie"));
        ui.small(tf(
            lang,
            "Stref: {0}, obszarów: {1}",
            &[&zones.to_string(), &areas.to_string()],
        ));
        if project.zones.is_empty() {
            ui.small(tr(lang, "Projekt nie ma jeszcze stref."));
        }
        for zone in &mut project.zones {
            ui.horizontal(|ui| {
                let position = zone.species_weights.iter().position(|(i, _)| *i == index);
                let mut weight: f32 = position.map_or(0.0, |p| zone.species_weights[p].1);
                if ui
                    .add(egui::DragValue::new(&mut weight).speed(0.05).clamp_range(0.0..=20.0))
                    .on_hover_text(tr(lang, "Waga gatunku w strefie; 0 = nie występuje"))
                    .changed()
                {
                    set_zone_weight(&mut zone.species_weights, index, weight);
                }
                ui.label(zone.label.as_str());
            });
        }

        ui.separator();
        let key = self.selected.clone().unwrap_or_default();
        if self.confirm_remove.as_deref() == Some(key.as_str()) {
            ui.colored_label(
                Color32::from_rgb(235, 190, 90),
                tr(lang, "Gatunek jest używany. Usunięcie zdejmie go ze stref i obszarów."),
            );
            ui.horizontal(|ui| {
                if ui.button(tr(lang, "Usuń mimo to")).clicked() {
                    actions.push(LibraryAction::RemoveSpecies(index));
                    self.confirm_remove = None;
                }
                if ui.button(tr(lang, "Anuluj")).clicked() {
                    self.confirm_remove = None;
                }
            });
        } else if ui.button(tr(lang, "Usuń z projektu")).clicked() {
            if zones + areas > 0 {
                self.confirm_remove = Some(key);
            } else {
                actions.push(LibraryAction::RemoveSpecies(index));
            }
        }
    }
}

impl AssetLibrary {
    fn ui_preset_sources(&mut self, ui: &mut egui::Ui, lang: Lang, presets: &[PresetEntry]) {
        let mut groups: Vec<String> = Vec::new();
        for p in presets {
            if !groups.contains(&p.group) {
                groups.push(p.group.clone());
            }
        }
        let count = |f: &PresetFolder| presets.iter().filter(|p| matches_preset_folder(p, f)).count();
        let mut row = |ui: &mut egui::Ui, folder: PresetFolder, name: String| {
            let text = format!("{name} ({})", count(&folder));
            if ui.selectable_label(self.preset_folder == folder, text).clicked() {
                self.preset_folder = folder;
            }
        };
        ScrollArea::vertical()
            .id_source("preset-folders")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                row(ui, PresetFolder::All, tr(lang, "Wszystkie"));
                row(ui, PresetFolder::User, tr(lang, "Moje presety"));
                ui.separator();
                for group in groups {
                    row(ui, PresetFolder::Group(group.clone()), tr(lang, &group));
                }
            });
    }

    fn ui_preset_browser(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &ForestProject,
        entries: &[Entry],
        presets: &[PresetEntry],
        actions: &mut Vec<LibraryAction>,
    ) {
        let query = self.search.trim().to_lowercase();
        let visible: Vec<&PresetEntry> = presets
            .iter()
            .filter(|p| {
                matches_preset_folder(p, &self.preset_folder)
                    && (query.is_empty()
                        || p.name.to_lowercase().contains(&query)
                        || tr(lang, &p.name).to_lowercase().contains(&query)
                        || p.group.to_lowercase().contains(&query))
            })
            .collect();
        if self.selected_preset.is_none() {
            self.selected_preset = visible.first().map(|p| p.name.clone());
        }
        if visible.is_empty() {
            ui.centered_and_justified(|ui| ui.weak(tr(lang, "Brak assetów do wyświetlenia")));
            return;
        }
        let tile = Vec2::new(self.tile_size, self.tile_size + TILE_LABEL_HEIGHT);
        let columns = (((ui.available_width() + TILE_GAP) / (tile.x + TILE_GAP)).floor() as usize).max(1);
        let rows = visible.len().div_ceil(columns);
        ui.spacing_mut().item_spacing = Vec2::splat(TILE_GAP);
        ScrollArea::vertical()
            .id_source("preset-grid")
            .auto_shrink([false, false])
            .drag_to_scroll(false)
            .show_rows(ui, tile.y, rows, |ui, range| {
                for row in range {
                    ui.horizontal(|ui| {
                        for preset in visible.iter().skip(row * columns).take(columns) {
                            self.ui_preset_tile(ui, lang, project, entries, preset, tile, actions);
                        }
                    });
                }
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn ui_preset_tile(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &ForestProject,
        entries: &[Entry],
        preset: &PresetEntry,
        size: Vec2,
        actions: &mut Vec<LibraryAction>,
    ) {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let top: Vec<&(String, f32)> = preset.weights.iter().take(PRESET_TILE_SPECIES).collect();
        let keys: Vec<String> = top.iter().map(|(m, _)| normalize_model_name(m)).collect();
        for key in &keys {
            if let Some(file) = entries.iter().find(|e| &e.key == key).and_then(|e| e.file.as_ref()) {
                self.thumbs.request(ui.ctx(), key, file);
            }
        }
        if response.dragged() && !egui::DragAndDrop::has_any_payload(ui.ctx()) {
            egui::DragAndDrop::set_payload(
                ui.ctx(),
                PresetDrag { name: preset.name.clone(), key: keys.first().cloned() },
            );
        }

        let selected = self.selected_preset.as_deref() == Some(preset.name.as_str());
        let painter = ui.painter_at(rect);
        let background = if response.hovered() {
            Color32::from_rgb(58, 61, 67)
        } else {
            Color32::from_rgb(44, 46, 51)
        };
        painter.rect_filled(rect, 4.0, background);

        // Mozaika najważniejszych gatunków presetu.
        let area = Rect::from_min_size(rect.min, Vec2::splat(size.x)).shrink(3.0);
        let grid = if keys.len() > 1 { 2 } else { 1 };
        let cell = area.width() / grid as f32;
        let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        for (i, key) in keys.iter().enumerate() {
            let min = area.min + Vec2::new((i % grid) as f32, (i / grid) as f32) * cell;
            if let Some(Thumb::Ready(t)) = self.thumbs.items.get(key) {
                painter.image(t.id(), Rect::from_min_size(min, Vec2::splat(cell)), uv, Color32::WHITE);
            }
        }

        // Pasek składu: szerokość segmentu = udział gatunku.
        let strip_y = rect.top() + size.x;
        let mut x = rect.left();
        for (model, weight) in &preset.weights {
            let width = weight_share(&preset.weights, *weight) * size.x;
            let color = project
                .species
                .iter()
                .enumerate()
                .find(|(_, s)| s.model.eq_ignore_ascii_case(model))
                .map_or(Color32::from_gray(90), |(i, s)| {
                    let c = s.effective_color(i);
                    Color32::from_rgb(c[0], c[1], c[2])
                });
            painter.rect_filled(
                Rect::from_min_size(egui::pos2(x, strip_y), Vec2::new(width, 3.0)),
                0.0,
                color,
            );
            x += width;
        }

        let name = tr(lang, &preset.name);
        let details = tf(
            lang,
            "{0}/ha · {1} gatunków",
            &[&format!("{:.0}", preset.density_per_ha), &preset.weights.len().to_string()],
        );
        paint_tile_text(ui, &painter, rect, size, &name, &details);
        if preset.user {
            painter.text(
                rect.left_top() + Vec2::new(6.0, 4.0),
                Align2::LEFT_TOP,
                "★",
                FontId::proportional(13.0),
                Color32::from_rgb(235, 190, 90),
            );
        }
        if selected {
            painter.rect_stroke(rect.shrink(1.0), 4.0, Stroke::new(2.0_f32, Color32::from_rgb(90, 160, 240)));
        } else if response.hovered() {
            painter.rect_stroke(rect.shrink(0.5), 4.0, Stroke::new(1.0_f32, Color32::from_gray(120)));
        }

        if response.clicked() {
            self.selected_preset = Some(preset.name.clone());
            self.preset_tree = None;
        }
        let response = response.on_hover_ui(|ui| {
            ui.strong(name.as_str());
            ui.label(tr(lang, &preset.group));
            ui.small(details.as_str());
        });
        response.context_menu(|ui| {
            if ui.button(tr(lang, "Nowa strefa")).clicked() {
                actions.push(LibraryAction::AddZoneFromPreset(preset.name.clone()));
                ui.close_menu();
            }
            if ui.button(tr(lang, "Do Moich presetów")).clicked() {
                actions.push(LibraryAction::CopyPresetToUser(preset.name.clone()));
                ui.close_menu();
            }
        });
    }

    fn ui_preset_details(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &ForestProject,
        entries: &[Entry],
        presets: &[PresetEntry],
        actions: &mut Vec<LibraryAction>,
    ) {
        let preset = self
            .selected_preset
            .as_ref()
            .and_then(|name| presets.iter().find(|p| &p.name == name))
            .cloned();
        let Some(preset) = preset else {
            ui.centered_and_justified(|ui| ui.weak(tr(lang, "Wybierz asset, aby zobaczyć podgląd")));
            return;
        };

        ui.strong(tr(lang, &preset.name));
        ui.horizontal(|ui| {
            ui.small(format!("{:.0}/ha", preset.density_per_ha));
            if ui.small_button(tr(lang, "Nowa strefa")).clicked() {
                actions.push(LibraryAction::AddZoneFromPreset(preset.name.clone()));
            }
            if ui.small_button(tr(lang, "Do Moich presetów")).clicked() {
                actions.push(LibraryAction::CopyPresetToUser(preset.name.clone()));
            }
        });
        ui.separator();

        let tree_in_preset = |key: &String| {
            preset.weights.iter().any(|(m, _)| &normalize_model_name(m) == key)
        };
        if !self.preset_tree.as_ref().is_some_and(tree_in_preset) {
            self.preset_tree = preset.weights.first().map(|(m, _)| normalize_model_name(m));
        }
        let tree = self.preset_tree.clone();
        let file = tree
            .as_ref()
            .and_then(|key| entries.iter().find(|e| &e.key == key))
            .and_then(|e| e.file.clone());
        if let Some(key) = &tree {
            self.preview.request(ui.ctx(), key, file.as_deref());
        }

        ui.columns(2, |columns| {
            let (left, right) = columns.split_at_mut(1);
            let size = (left[0].available_size() - VIEWPORT_FOOTER).max(Vec2::splat(40.0));
            self.ui_viewport(&mut left[0], lang, size, file.is_some());
            ScrollArea::vertical()
                .id_source("preset-species")
                .auto_shrink([false, false])
                .drag_to_scroll(false)
                .show(&mut right[0], |ui| {
                    for (model, weight) in &preset.weights {
                        self.ui_preset_species_row(ui, lang, project, entries, &preset, model, *weight);
                    }
                });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn ui_preset_species_row(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        project: &ForestProject,
        entries: &[Entry],
        preset: &PresetEntry,
        model: &str,
        weight: f32,
    ) {
        let key = normalize_model_name(model);
        let entry = entries.iter().find(|e| e.key == key);
        let label = entry.map_or_else(|| model.to_string(), |e| e.label.clone());
        let size = Vec2::new(ui.available_width(), PRESET_ROW_HEIGHT);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        if !ui.is_rect_visible(rect) {
            return;
        }
        if let Some(file) = entry.and_then(|e| e.file.as_ref()) {
            self.thumbs.request(ui.ctx(), &key, file);
        }
        if response.dragged() && !egui::DragAndDrop::has_any_payload(ui.ctx()) {
            let species = project
                .species
                .iter()
                .find(|s| normalize_model_name(&s.model) == key)
                .cloned()
                .or_else(|| self.vanilla.get(&key).cloned())
                .unwrap_or_else(|| SpeciesDef::new(&label, model, 0.9, 1.1));
            egui::DragAndDrop::set_payload(ui.ctx(), PlantDrag { species, key: key.clone() });
        }

        let selected = self.preset_tree.as_deref() == Some(key.as_str());
        let painter = ui.painter_at(rect);
        if selected {
            painter.rect_filled(rect, 3.0, Color32::from_rgb(40, 62, 92));
        } else if response.hovered() {
            painter.rect_filled(rect, 3.0, Color32::from_rgb(58, 61, 67));
        }
        let thumb = Rect::from_min_size(rect.min + Vec2::splat(2.0), Vec2::splat(PRESET_ROW_HEIGHT - 4.0));
        if let Some(Thumb::Ready(t)) = self.thumbs.items.get(&key) {
            let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            painter.image(t.id(), thumb, uv, Color32::WHITE);
        }
        let text_x = thumb.right() + 6.0;
        let width = (rect.right() - text_x - 2.0).max(10.0);
        let name = one_line(&label, FontId::proportional(12.0), Color32::from_gray(225), width);
        let share = format!("{:.0}%", weight_share(&preset.weights, weight) * 100.0);
        let share = one_line(&share, FontId::proportional(10.5), Color32::from_gray(150), width);
        let name = ui.fonts(|f| f.layout_job(name));
        let share = ui.fonts(|f| f.layout_job(share));
        painter.galley(egui::pos2(text_x, rect.top() + 6.0), name, Color32::WHITE);
        painter.galley(egui::pos2(text_x, rect.top() + 24.0), share, Color32::WHITE);

        if response.clicked() {
            self.preset_tree = Some(key.clone());
        }
        let _ = response.on_hover_text(tr(lang, "Kliknij, aby zobaczyć model; przeciągnij, aby dodać gatunek"));
    }
}

/// Dwie linie tekstu pod obrazkiem kafelka.
fn paint_tile_text(
    ui: &egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    size: Vec2,
    title: &str,
    subtitle: &str,
) {
    let width = size.x - 8.0;
    let title = one_line(title, FontId::proportional(12.5), Color32::from_gray(225), width);
    let subtitle = one_line(subtitle, FontId::proportional(10.0), Color32::from_gray(140), width);
    let top = rect.top() + size.x + 6.0;
    let title = ui.fonts(|f| f.layout_job(title));
    let subtitle = ui.fonts(|f| f.layout_job(subtitle));
    painter.galley(egui::pos2(rect.left() + 4.0, top), title, Color32::WHITE);
    painter.galley(egui::pos2(rect.left() + 4.0, top + 16.0), subtitle, Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(model: &str, path: &str) -> PlantFile {
        PlantFile { model: model.into(), path: PathBuf::from(path) }
    }

    fn project_with(species: Vec<SpeciesDef>) -> ForestProject {
        ForestProject { species, ..Default::default() }
    }

    fn disk(files: Vec<PlantFile>) -> HashMap<String, PlantFile> {
        files.into_iter().map(|f| (normalize_model_name(&f.model), f)).collect()
    }

    #[test]
    fn project_and_disk_merge_without_duplicates() {
        let project = project_with(vec![SpeciesDef::new("Brzoza", "t_Betula_2f", 0.9, 1.1)]);
        let disk = disk(vec![
            file("t_betula_2F", "P:/DZ/plants/tree/t_betula_2F.p3d"),
            file("b_rosa_1s", "P:/DZ/plants/bush/b_rosa_1s.p3d"),
        ]);
        let entries = build_entries(&project, Some(&disk), &HashMap::new());
        assert_eq!(entries.len(), 2);
        let birch = entries.iter().find(|e| e.key == "t_betula_2f").unwrap();
        assert_eq!(birch.species, Some(0));
        assert!(birch.file.is_some());
        let rose = entries.iter().find(|e| e.key == "b_rosa_1s").unwrap();
        assert_eq!(rose.species, None);
        assert_eq!(rose.group, "Krzewy");
    }

    #[test]
    fn project_species_are_listed_without_disk() {
        let project = project_with(vec![SpeciesDef::new("A", "t_a_1f", 0.9, 1.1)]);
        let entries = build_entries(&project, None, &HashMap::new());
        assert_eq!(entries.len(), 1);
        assert!(entries[0].file.is_none());
        assert_eq!(entries[0].group, GROUP_OTHER);
    }

    #[test]
    fn groups_are_guessed_from_location_and_prefix() {
        assert_eq!(guess_group(&file("t_x", "P:/DZ/plants_bliss/Tree/t_x.p3d")), "Bliss (lato)");
        assert_eq!(guess_group(&file("t_x", "P:/DZ/plants_sakhal/dark/t_x.p3d")), "Sakhal (zima/mrok)");
        assert_eq!(guess_group(&file("d_x", "P:/DZ/plants/tree/d_x.p3d")), GROUP_DEAD);
        assert_eq!(guess_group(&file("b_x", "P:/DZ/plants/bush/b_x.p3d")), "Krzewy");
        assert_eq!(guess_group(&file("t_x", "P:/DZ/plants/tree/t_x.p3d")), GROUP_OTHER);
    }

    #[test]
    fn folder_and_search_filters() {
        let entry = Entry {
            key: "t_a".into(),
            label: "Brzoza".into(),
            model: "t_A".into(),
            group: "Liściaste".into(),
            species: None,
            file: None,
        };
        assert!(matches_folder(&entry, &Folder::NotInProject));
        assert!(!matches_folder(&entry, &Folder::InProject));
        assert!(matches_folder(&entry, &Folder::Group("Liściaste".into())));
        assert!(matches_search(&entry, "brz"));
        assert!(matches_search(&entry, "t_a"));
        assert!(!matches_search(&entry, "dąb"));
    }

    #[test]
    fn usage_counts_zones_areas_and_mixes() {
        use forest_core::preset::{AreaDef, MixEntry, ZoneDef};
        let mut project = project_with(vec![SpeciesDef::new("A", "a", 1.0, 1.0)]);
        project.zones.push(ZoneDef { species_weights: vec![(0, 1.0)], ..Default::default() });
        project.areas.push(AreaDef {
            preset_mix: vec![MixEntry { species_weights: vec![(0, 1.0)], ..Default::default() }],
            ..Default::default()
        });
        project.areas.push(AreaDef::default());
        assert_eq!(usage_of(&project, 0), (1, 1));
    }

    /// Klatka egui z ręcznie podanymi zdarzeniami wskaźnika.
    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, ui_fn: impl FnMut(&mut egui::Ui)) {
        let mut ui_fn = ui_fn;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0))),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| ui_fn(ui));
        });
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn clicking_a_tile_selects_it_and_double_click_adds_it_to_the_project() {
        let ctx = egui::Context::default();
        let mut library = AssetLibrary::default();
        let mut project = project_with(Vec::new());
        let entry = Entry {
            key: "b_rosa_1s".into(),
            label: "Róża".into(),
            model: "b_rosa_1s".into(),
            group: "Krzewy".into(),
            species: None,
            file: None,
        };
        let pos = egui::pos2(60.0, 60.0);
        let steps = [
            vec![egui::Event::PointerMoved(pos)],
            vec![button(pos, true)],
            vec![button(pos, false)],
        ];
        for events in steps.clone() {
            frame(&ctx, events, |ui| {
                let size = Vec2::new(128.0, 164.0);
                library.ui_tile(ui, Lang::Pl, &mut project, &entry, size, &mut Vec::new());
            });
        }
        assert_eq!(library.selected.as_deref(), Some("b_rosa_1s"));
        assert!(project.species.is_empty(), "pojedynczy klik tylko zaznacza");

        for events in steps {
            frame(&ctx, events, |ui| {
                let size = Vec2::new(128.0, 164.0);
                library.ui_tile(ui, Lang::Pl, &mut project, &entry, size, &mut Vec::new());
            });
        }
        assert_eq!(project.species.len(), 1, "dwuklik dodaje do projektu");
        assert_eq!(project.species[0].model, "b_rosa_1s");
    }

    #[test]
    fn zone_weight_edit_adds_updates_and_removes_the_species() {
        let mut weights = vec![(1, 2.0)];
        set_zone_weight(&mut weights, 0, 3.0);
        assert_eq!(weights, vec![(1, 2.0), (0, 3.0)]);
        set_zone_weight(&mut weights, 1, 0.5);
        assert_eq!(weights, vec![(1, 0.5), (0, 3.0)]);
        set_zone_weight(&mut weights, 1, 0.0);
        assert_eq!(weights, vec![(0, 3.0)]);
        set_zone_weight(&mut weights, 7, 0.0);
        assert_eq!(weights, vec![(0, 3.0)], "waga 0 nie dodaje wpisu");
    }

    #[test]
    fn dragging_a_tile_onto_a_drop_zone_delivers_the_species() {
        let ctx = egui::Context::default();
        let mut library = AssetLibrary::default();
        let mut project = project_with(Vec::new());
        let entry = Entry {
            key: "b_rosa_1s".into(),
            label: "Róża".into(),
            model: "b_rosa_1s".into(),
            group: "Krzewy".into(),
            species: None,
            file: None,
        };
        let start = egui::pos2(50.0, 50.0);
        // pole upuszczania pojawia się pod kafelkiem (96 + opis)
        let target = egui::pos2(60.0, 158.0);
        let mut received = None;
        for events in [
            vec![egui::Event::PointerMoved(start)],
            vec![button(start, true)],
            vec![egui::Event::PointerMoved(egui::pos2(70.0, 80.0))],
            vec![egui::Event::PointerMoved(target)],
            vec![egui::Event::PointerMoved(target)],
            vec![button(target, false)],
        ] {
            frame(&ctx, events, |ui| {
                let size = Vec2::new(96.0, 132.0);
                library.ui_tile(ui, Lang::Pl, &mut project, &entry, size, &mut Vec::new());
                if let Some(drop) = plant_drop_zone(ui, Lang::Pl) {
                    received = Some(drop);
                }
            });
        }
        let drop = received.expect("upuszczenie dostarcza gatunek");
        assert_eq!(drop.species.model, "b_rosa_1s");
        assert!(!egui::DragAndDrop::has_any_payload(&ctx), "ładunek zdjęty po upuszczeniu");
    }

    #[test]
    fn drop_zones_stay_hidden_without_a_matching_drag() {
        let ctx = egui::Context::default();
        egui::DragAndDrop::set_payload(&ctx, PresetDrag { name: "P".into(), key: None });
        frame(&ctx, Vec::new(), |ui| {
            let before = ui.cursor().min;
            assert!(plant_drop_zone(ui, Lang::Pl).is_none());
            assert_eq!(ui.cursor().min, before, "pole gatunku ukryte przy przeciąganiu presetu");
            let _ = preset_drop_zone(ui, "x".into());
            assert!(ui.cursor().min.y > before.y, "pole presetu widoczne");
        });
    }

    #[test]
    fn dropped_species_joins_the_project_once() {
        let mut project = project_with(vec![SpeciesDef::new("A", "T_a_1f", 1.0, 1.0)]);
        let known = SpeciesDef::new("Inna nazwa", "t_A_1F", 0.5, 0.6);
        assert_eq!(species_index_or_add(&mut project, &known), 0);
        assert_eq!(project.species.len(), 1);
        let new = SpeciesDef::new("B", "t_b_1f", 1.0, 1.0);
        assert_eq!(species_index_or_add(&mut project, &new), 1);
        assert_eq!(project.species.len(), 2);

        let mut weights = vec![(0, 3.0)];
        assert!(!add_species_weight(&mut weights, 0), "istniejąca waga bez zmian");
        assert!(add_species_weight(&mut weights, 1));
        assert_eq!(weights, vec![(0, 3.0), (1, 1.0)]);
    }

    #[test]
    fn user_presets_hide_builtin_with_the_same_name_and_sort_species() {
        let builtin = vec![
            PresetEntry { name: "Bór".into(), group: "G".into(), density_per_ha: 1.0, weights: vec![], user: false },
            PresetEntry { name: "Las".into(), group: "G".into(), density_per_ha: 1.0, weights: vec![], user: false },
        ];
        let user = vec![UserPreset {
            group: "Moje".into(),
            name: "Bór".into(),
            density_per_ha: 200.0,
            weights: vec![("a".into(), 1.0), ("b".into(), 3.0)],
        }];
        let all = merge_presets(&user, &builtin);
        assert_eq!(all.len(), 2);
        assert!(all[0].user);
        assert_eq!(all[0].weights[0].0, "b", "najważniejszy gatunek pierwszy");
        assert_eq!(all[1].name, "Las");
        assert!(matches_preset_folder(&all[0], &PresetFolder::User));
        assert!(!matches_preset_folder(&all[1], &PresetFolder::User));
        assert!(matches_preset_folder(&all[1], &PresetFolder::Group("G".into())));
    }

    #[test]
    fn builtin_presets_resolve_their_trees() {
        let presets = builtin_preset_entries();
        assert!(!presets.is_empty());
        assert!(presets.iter().all(|p| !p.weights.is_empty()));
        let w = &presets[0].weights;
        assert!(w.windows(2).all(|p| p[0].1 >= p[1].1));
        let total: f32 = w.iter().map(|(_, x)| weight_share(w, *x)).sum();
        assert!((total - 1.0).abs() < 1e-4);
    }

    #[test]
    fn cache_name_changes_with_model_file() {
        let dir = tempfile_dir();
        let model = dir.join("m.p3d");
        std::fs::write(&model, b"abc").unwrap();
        let first = cache_file(&dir, "t_a/b", &model).unwrap();
        assert!(first.file_name().unwrap().to_string_lossy().starts_with("t_a_b-3-"));
        std::fs::write(&model, b"abcd").unwrap();
        assert_ne!(first, cache_file(&dir, "t_a/b", &model).unwrap());
        assert!(cache_file(&dir, "x", &dir.join("missing.p3d")).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forest-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
