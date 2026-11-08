//! Widok 3D całej mapy: teren z heightmapy, podkład i wygenerowane obiekty.
//!
//! Obiektów może być ponad milion, więc rysowanie ma trzy poziomy: blisko kamery
//! prawdziwe modele ODOL, dalej billboardy, a z odległością coraz rzadsze i większe
//! billboardy. Limity trzymają liczbę rysowanych obiektów w ryzach.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, Sense, Vec2};
use eframe::{egui_glow, glow};
use forest_core::heightmap::AscHeightmap;
use forest_core::mask::MaskImage;
use forest_core::model3d::{self, ModelMesh, Vertex};
use forest_core::preset::ForestProject;
use forest_core::scatter::PlacedObject;
use forest_core::species::{self, normalize_model_name};

use crate::i18n::{tf, tr, Lang};
use crate::preview3d::{as_bytes, build_program, view_projection, view_rotation};

const WORK_DRIVE: &str = "P:\\";
const FOV_Y_DEG: f32 = 50.0;
const MAX_TERRAIN_CELLS: usize = 1024;
const MAX_TERRAIN_TEXTURE: u32 = 2048;
const CELL_SIZE_M: f32 = 256.0;
/// Zapas wysokości komórki przy odrzucaniu poza kadrem (drzewa nad terenem).
const CELL_HEIGHT_MARGIN_M: f32 = 45.0;

const IMPOSTOR_SIZE: u32 = 128;
const MODEL_TEXTURE_LIMIT: u32 = 256;
/// Drugi LOD graficzny: wyraźnie lżejszy, a z bliska nadal wygląda dobrze.
const MODEL_LOD: usize = 1;

const NEAR_MODEL_RADIUS_M: f32 = 220.0;
const MAX_MODEL_INSTANCES: usize = 2500;
const MAX_BILLBOARDS: usize = 400_000;
/// Gdy limit nie jest wykorzystany, dalekie obiekty mogą być tyle razy gęstsze.
const MAX_DENSITY_BOOST: f32 = 4.0;
/// Do tej odległości od kamery rysowane są wszystkie billboardy.
const FULL_DENSITY_DISTANCE_M: f32 = 4000.0;
/// Przerzedzone billboardy rosną, żeby las z daleka nie robił się prześwitujący.
const MAX_BILLBOARD_GROWTH: f32 = 4.0;

const FALLBACK_TREE_SIZE_M: f32 = 14.0;
const PLAIN_TERRAIN_COLOR: [f32; 3] = [0.30, 0.34, 0.26];
const BACKGROUND: Color32 = Color32::from_rgb(120, 150, 180);

type Billboard = [f32; 5];
type ModelInstance = [f32; 5];

/// Siatka terenu: węzły co `cell` metrów, indeksowane od południowego zachodu.
pub struct Terrain {
    cells: usize,
    cell: f32,
    heights: Vec<f32>,
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
}

impl Terrain {
    fn build(heightmap: Option<&AscHeightmap>, size: f32) -> Self {
        let cells = heightmap.map_or(1, |h| h.ncols.max(h.nrows).clamp(1, MAX_TERRAIN_CELLS));
        let cell = size / cells as f32;
        let stride = cells + 1;
        let fallback = heightmap.map_or(0.0, |h| h.min_max().0);
        let mut heights = Vec::with_capacity(stride * stride);
        for row in 0..stride {
            for col in 0..stride {
                let (x, y) = (col as f64 * f64::from(cell), row as f64 * f64::from(cell));
                let h = heightmap.and_then(|h| h.sample(x, y)).map_or(fallback, |v| v as f32);
                heights.push(h);
            }
        }

        let at = |c: usize, r: usize| heights[r * stride + c];
        let mut vertices = Vec::with_capacity(stride * stride);
        for r in 0..stride {
            for c in 0..stride {
                let dx = at((c + 1).min(cells), r) - at(c.saturating_sub(1), r);
                let dz = at(c, (r + 1).min(cells)) - at(c, r.saturating_sub(1));
                let span = 2.0 * cell;
                let n = [-dx / span, 1.0, -dz / span];
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                vertices.push(Vertex {
                    pos: [c as f32 * cell, at(c, r), r as f32 * cell],
                    normal: [n[0] / len, n[1] / len, n[2] / len],
                    // wiersz 0 obrazu to północ mapy
                    uv: [c as f32 / cells as f32, 1.0 - r as f32 / cells as f32],
                });
            }
        }

        let mut indices = Vec::with_capacity(cells * cells * 6);
        for r in 0..cells {
            for c in 0..cells {
                let a = (r * stride + c) as u32;
                let b = a + 1;
                let d = a + stride as u32;
                let e = d + 1;
                indices.extend([a, b, e, a, e, d]);
            }
        }
        Self { cells, cell, heights, vertices, indices }
    }

    /// Wysokość siatki terenu: obiekty stoją dokładnie na tym, co widać.
    fn height_at(&self, x: f32, z: f32) -> f32 {
        let fx = (x / self.cell).clamp(0.0, self.cells as f32);
        let fz = (z / self.cell).clamp(0.0, self.cells as f32);
        let (c, r) = ((fx as usize).min(self.cells - 1), (fz as usize).min(self.cells - 1));
        let (tx, tz) = (fx - c as f32, fz - r as f32);
        let stride = self.cells + 1;
        let h = |c: usize, r: usize| self.heights[r * stride + c];
        let south = h(c, r) + (h(c + 1, r) - h(c, r)) * tx;
        let north = h(c, r + 1) + (h(c + 1, r + 1) - h(c, r + 1)) * tx;
        south + (north - south) * tz
    }
}

/// Wygląd gatunku w widoku mapy.
struct SpeciesVisual {
    /// Poziomy mipmap billboardu, od pełnego rozmiaru do 1×1.
    impostor_mips: Vec<Vec<u8>>,
    /// Bok kwadratowego billboardu w metrach (dla skali 1).
    world_size: f32,
    /// Środek billboardu i spód modelu względem punktu zaczepienia modelu.
    center_y: f32,
    min_y: f32,
    mesh: Option<Arc<ModelMesh>>,
}

impl SpeciesVisual {
    fn from_mesh(mesh: ModelMesh) -> Self {
        let (impostor, fit) = model3d::render_impostor(&mesh, IMPOSTOR_SIZE);
        Self {
            impostor_mips: coverage_preserving_mips(impostor, IMPOSTOR_SIZE as usize),
            world_size: fit.world_size,
            center_y: fit.center[1],
            min_y: mesh.min[1],
            mesh: Some(Arc::new(mesh)),
        }
    }

    /// Stożek w kolorze gatunku, gdy modelu nie da się wczytać (np. brak dysku P:).
    fn fallback(color: [u8; 3]) -> Self {
        let n = IMPOSTOR_SIZE as usize;
        let mut impostor = vec![0u8; n * n * 4];
        for y in 0..n {
            let half_width = (y as f32 + 1.0) / n as f32 * 0.42;
            for x in 0..n {
                let u = (x as f32 + 0.5) / n as f32 - 0.5;
                if u.abs() <= half_width {
                    impostor[(y * n + x) * 4..(y * n + x) * 4 + 4]
                        .copy_from_slice(&[color[0], color[1], color[2], 255]);
                }
            }
        }
        Self {
            impostor_mips: coverage_preserving_mips(impostor, IMPOSTOR_SIZE as usize),
            world_size: FALLBACK_TREE_SIZE_M,
            center_y: FALLBACK_TREE_SIZE_M * 0.5,
            min_y: 0.0,
            mesh: None,
        }
    }
}

/// Próg alfa z shadera billboardów (0.3) w skali 0–255.
const IMPOSTOR_ALPHA_CUTOFF: u8 = 77;

fn alpha_coverage(rgba: &[u8]) -> f32 {
    let opaque = rgba.chunks_exact(4).filter(|p| p[3] >= IMPOSTOR_ALPHA_CUTOFF).count();
    opaque as f32 / (rgba.len() / 4).max(1) as f32
}

/// Skaluje alfę tak, żeby nad progiem została podana część pikseli.
fn restore_coverage(rgba: &mut [u8], coverage: f32) {
    let mut alphas: Vec<u8> = rgba.chunks_exact(4).map(|p| p[3]).collect();
    alphas.sort_unstable_by(|a, b| b.cmp(a));
    let keep = ((alphas.len() as f32 * coverage).round() as usize).clamp(1, alphas.len());
    let reference = alphas[keep - 1].max(1);
    let gain = f32::from(IMPOSTOR_ALPHA_CUTOFF) / f32::from(reference);
    for p in rgba.chunks_exact_mut(4) {
        p[3] = (f32::from(p[3]) * gain).min(255.0) as u8;
    }
}

/// Przezroczyste piksele przejmują średni kolor modelu, inaczej filtrowanie
/// przyciemnia krawędzie.
fn fill_transparent_rgb(rgba: &mut [u8]) {
    let (mut sum, mut n) = ([0u64; 3], 0u64);
    for p in rgba.chunks_exact(4).filter(|p| p[3] > 0) {
        for c in 0..3 {
            sum[c] += u64::from(p[c]);
        }
        n += 1;
    }
    let mean = sum.map(|v| (v / n.max(1)) as u8);
    for p in rgba.chunks_exact_mut(4).filter(|p| p[3] == 0) {
        p[..3].copy_from_slice(&mean);
    }
}

/// Mipmapy billboardu. Zwykłe uśrednianie alfy gubi liście: z daleka cały model
/// spadałby poniżej progu i znikał, więc każdy poziom odzyskuje pokrycie oryginału.
fn coverage_preserving_mips(mut base: Vec<u8>, size: usize) -> Vec<Vec<u8>> {
    let coverage = alpha_coverage(&base);
    fill_transparent_rgb(&mut base);
    let mut mips = vec![base];
    let mut side = size;
    while side > 1 {
        let previous = mips.last().expect("poziom bazowy dodany wyżej");
        let next_side = side / 2;
        let mut level = vec![0u8; next_side * next_side * 4];
        for y in 0..next_side {
            for x in 0..next_side {
                let (mut rgb, mut alpha) = ([0u32; 3], 0u32);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = &previous[((y * 2 + dy) * side + x * 2 + dx) * 4..];
                    let a = u32::from(p[3]);
                    for c in 0..3 {
                        rgb[c] += u32::from(p[c]) * a;
                    }
                    alpha += a;
                }
                let out = &mut level[(y * next_side + x) * 4..(y * next_side + x) * 4 + 4];
                for c in 0..3 {
                    out[c] = (rgb[c] / alpha.max(1)) as u8;
                }
                out[3] = (alpha / 4) as u8;
            }
        }
        fill_transparent_rgb(&mut level);
        restore_coverage(&mut level, coverage);
        mips.push(level);
        side = next_side;
    }
    mips
}

#[derive(Clone, Copy)]
struct Placed {
    pos: [f32; 3],
    yaw: f32,
    scale: f32,
    species: u16,
}

struct Cell {
    start: usize,
    len: usize,
    min: [f32; 3],
    max: [f32; 3],
}

struct TerrainImage {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

pub struct Scene {
    id: u64,
    size: f32,
    terrain: Terrain,
    image: Option<TerrainImage>,
    species: Vec<Arc<SpeciesVisual>>,
    placed: Vec<Placed>,
    cells: Vec<Cell>,
}

/// Obiekt skopiowany do wątku budowania (bez nazwy modelu).
struct LightObject {
    x: f32,
    z: f32,
    yaw: f32,
    scale: f32,
    species: u16,
}

struct ModelRequest {
    key: String,
    color: [u8; 3],
}

type VisualCache = Arc<Mutex<HashMap<String, Arc<SpeciesVisual>>>>;

struct BuildInput {
    id: u64,
    size: f32,
    heightmap: Option<Arc<AscHeightmap>>,
    image: Option<Arc<MaskImage>>,
    objects: Vec<LightObject>,
    models: Vec<ModelRequest>,
    cache: VisualCache,
}

fn downscale(image: &MaskImage) -> TerrainImage {
    let step = (image.width.max(image.height) / MAX_TERRAIN_TEXTURE).max(1);
    let (width, height) = (image.width / step, image.height / step);
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height {
        for x in 0..width {
            rgb.extend_from_slice(&image.pixel(x * step, y * step).0);
        }
    }
    TerrainImage { width, height, rgb }
}

fn load_visuals(models: &[ModelRequest], cache: &VisualCache) -> Vec<Arc<SpeciesVisual>> {
    let files: HashMap<String, PathBuf> = species::game_plant_files()
        .unwrap_or_default()
        .into_iter()
        .map(|f| (normalize_model_name(&f.model), f.path))
        .collect();
    models
        .iter()
        .map(|m| {
            if let Some(v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&m.key) {
                return v.clone();
            }
            let mesh = files.get(&m.key).and_then(|path| {
                model3d::load_model_lod(path, Path::new(WORK_DRIVE), MODEL_TEXTURE_LIMIT, MODEL_LOD).ok()
            });
            let loaded = mesh.is_some();
            let visual =
                Arc::new(mesh.map_or_else(|| SpeciesVisual::fallback(m.color), SpeciesVisual::from_mesh));
            // Brak pliku może minąć po zamontowaniu P:, więc zapamiętujemy tylko sukces.
            if loaded {
                cache.lock().unwrap_or_else(|e| e.into_inner()).insert(m.key.clone(), visual.clone());
            }
            visual
        })
        .collect()
}

/// Rozsiewa obiekty w komórce, żeby początek listy był równomierną próbką:
/// przerzedzanie po odległości bierze pierwsze N elementów.
fn scatter_hash(x: f32, z: f32) -> u32 {
    ((x * 73.0) as u32).wrapping_mul(2_654_435_761) ^ ((z * 37.0) as u32).wrapping_mul(2_246_822_519)
}

fn build_cells(terrain: &Terrain, size: f32, objects: &[LightObject]) -> (Vec<Placed>, Vec<Cell>) {
    let per_side = ((size / CELL_SIZE_M).ceil() as usize).max(1);
    let cell_of = |v: f32| ((v / CELL_SIZE_M) as usize).min(per_side - 1);
    let mut keyed: Vec<(u32, u32, Placed)> = objects
        .iter()
        .filter(|o| (0.0..=size).contains(&o.x) && (0.0..=size).contains(&o.z))
        .map(|o| {
            let cell = cell_of(o.z) * per_side + cell_of(o.x);
            let placed = Placed {
                pos: [o.x, terrain.height_at(o.x, o.z), o.z],
                yaw: o.yaw.to_radians(),
                scale: o.scale,
                species: o.species,
            };
            (cell as u32, scatter_hash(o.x, o.z), placed)
        })
        .collect();
    keyed.sort_unstable_by_key(|(cell, hash, _)| (*cell, *hash));

    let mut placed = Vec::with_capacity(keyed.len());
    let mut cells: Vec<Cell> = Vec::new();
    let mut current = None;
    for (cell, _, p) in keyed {
        if current != Some(cell) {
            current = Some(cell);
            let (row, col) = (cell as usize / per_side, cell as usize % per_side);
            let (x0, z0) = (col as f32 * CELL_SIZE_M, row as f32 * CELL_SIZE_M);
            cells.push(Cell {
                start: placed.len(),
                len: 0,
                min: [x0, f32::MAX, z0],
                max: [x0 + CELL_SIZE_M, f32::MIN, z0 + CELL_SIZE_M],
            });
        }
        let c = cells.last_mut().expect("komórka dodana wyżej");
        c.len += 1;
        c.min[1] = c.min[1].min(p.pos[1]);
        c.max[1] = c.max[1].max(p.pos[1] + CELL_HEIGHT_MARGIN_M);
        placed.push(p);
    }
    (placed, cells)
}

fn build_scene(input: BuildInput) -> Scene {
    let terrain = Terrain::build(input.heightmap.as_deref(), input.size);
    let image = input.image.as_deref().map(downscale);
    let species = load_visuals(&input.models, &input.cache);
    let (placed, cells) = build_cells(&terrain, input.size, &input.objects);
    Scene { id: input.id, size: input.size, terrain, image, species, placed, cells }
}

#[derive(Clone, Copy, PartialEq)]
struct MapCamera {
    target: [f32; 3],
    yaw: f32,
    pitch: f32,
    distance: f32,
}

impl MapCamera {
    fn overview(scene: &Scene) -> Self {
        let center = scene.size * 0.5;
        Self {
            target: [center, scene.terrain.height_at(center, center), center],
            yaw: 0.0,
            pitch: 0.8,
            distance: scene.size * 0.9,
        }
    }

    fn eye(&self) -> [f32; 3] {
        let forward = view_rotation(self.yaw, self.pitch)[2];
        std::array::from_fn(|i| self.target[i] - forward[i] * self.distance)
    }

    fn matrix(&self, aspect: f32, size: f32) -> [f32; 16] {
        let near = (self.distance * 0.01).clamp(0.5, 100.0);
        let far = self.distance * 3.0 + size * 2.5;
        view_projection(
            view_rotation(self.yaw, self.pitch),
            self.target,
            self.distance,
            FOV_Y_DEG,
            aspect,
            near,
            far,
        )
    }

    fn orbit(&mut self, delta: Vec2) {
        self.yaw -= delta.x * 0.006;
        self.pitch = (self.pitch + delta.y * 0.006).clamp(0.03, 1.5);
    }

    /// Przesuwa cel po terenie; w odległości kamery ruch odpowiada ruchowi kursora.
    fn pan(&mut self, delta: Vec2, viewport_height: f32, terrain: &Terrain, size: f32) {
        let units = 2.0 * self.distance * (FOV_Y_DEG.to_radians() * 0.5).tan()
            / viewport_height.max(1.0);
        let r = view_rotation(self.yaw, self.pitch);
        let flat = |v: [f32; 3]| {
            let len = (v[0] * v[0] + v[2] * v[2]).sqrt().max(1e-4);
            [v[0] / len, v[2] / len]
        };
        let (right, forward) = (flat(r[0]), flat(r[2]));
        self.target[0] = (self.target[0] - right[0] * delta.x * units + forward[0] * delta.y * units)
            .clamp(0.0, size);
        self.target[2] = (self.target[2] - right[1] * delta.x * units + forward[1] * delta.y * units)
            .clamp(0.0, size);
        self.target[1] = terrain.height_at(self.target[0], self.target[2]);
    }

    fn zoom(&mut self, scroll: f32, size: f32) {
        self.distance = (self.distance * (-scroll * 0.0018).exp()).clamp(8.0, size * 1.6);
    }
}

/// Czy prostopadłościan może być w kadrze (test wszystkich narożników wobec płaszczyzn).
fn box_visible(m: &[f32; 16], min: [f32; 3], max: [f32; 3]) -> bool {
    let mut outside = [true; 5];
    for i in 0..8 {
        let p = [
            if i & 1 == 0 { min[0] } else { max[0] },
            if i & 2 == 0 { min[1] } else { max[1] },
            if i & 4 == 0 { min[2] } else { max[2] },
        ];
        let v = |r: usize| m[r] * p[0] + m[4 + r] * p[1] + m[8 + r] * p[2] + m[12 + r];
        let (x, y, w) = (v(0), v(1), v(3));
        let planes = [x < -w, x > w, y < -w, y > w, w <= 0.0];
        for (o, p) in outside.iter_mut().zip(planes) {
            *o &= p;
        }
    }
    !outside.iter().any(|o| *o)
}

fn density_at(distance: f32) -> f32 {
    (FULL_DENSITY_DISTANCE_M / distance.max(1.0)).powi(2).min(1.0)
}

#[derive(Default)]
struct Selection {
    billboards: Vec<Billboard>,
    /// Instancje modeli według gatunku (indeks jak w `Scene::species`).
    models: Vec<Vec<ModelInstance>>,
}

impl Selection {
    fn model_count(&self) -> usize {
        self.models.iter().map(Vec::len).sum()
    }
}

/// Wybiera, co narysować z danego ujęcia.
fn select(
    scene: &Scene,
    eye: [f32; 3],
    matrix: &[f32; 16],
    max_billboards: usize,
    max_models: usize,
) -> Selection {
    let dist = |p: [f32; 3]| {
        let d: [f32; 3] = std::array::from_fn(|i| p[i] - eye[i]);
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    };
    let visible: Vec<(&Cell, f32)> = scene
        .cells
        .iter()
        .filter(|c| box_visible(matrix, c.min, c.max))
        .map(|c| {
            let center: [f32; 3] = std::array::from_fn(|i| (c.min[i] + c.max[i]) * 0.5);
            (c, dist(center))
        })
        .collect();

    let wanted: f32 = visible.iter().map(|(c, d)| c.len as f32 * density_at(*d)).sum();
    let budget = (max_billboards as f32 / wanted.max(1.0)).min(MAX_DENSITY_BOOST);

    let cell_radius = CELL_SIZE_M * std::f32::consts::FRAC_1_SQRT_2 + CELL_HEIGHT_MARGIN_M;
    let mut out = Selection {
        billboards: Vec::with_capacity((wanted * budget) as usize + 16),
        models: vec![Vec::new(); scene.species.len()],
    };
    let mut models_left = max_models;
    for (cell, distance) in visible {
        let items = &scene.placed[cell.start..cell.start + cell.len];
        let near = distance - cell_radius < NEAR_MODEL_RADIUS_M;
        let fraction = (density_at(distance) * budget).min(1.0);
        let take = ((items.len() as f32 * fraction).ceil() as usize).min(items.len());
        let growth = (1.0 / fraction.max(1e-4)).sqrt().min(MAX_BILLBOARD_GROWTH);

        for (index, p) in items.iter().enumerate() {
            let visual = &scene.species[p.species as usize];
            if near && models_left > 0 && visual.mesh.is_some() && dist(p.pos) < NEAR_MODEL_RADIUS_M {
                models_left -= 1;
                out.models[p.species as usize].push([
                    p.pos[0],
                    p.pos[1] - visual.min_y * p.scale,
                    p.pos[2],
                    p.yaw,
                    p.scale,
                ]);
                continue;
            }
            if index >= take {
                // Bliskie komórki przeglądamy do końca, bo wszystkie obiekty mogą być modelami.
                if near {
                    continue;
                }
                break;
            }
            let scale = p.scale * growth;
            out.billboards.push([
                p.pos[0],
                p.pos[1] + (visual.center_y - visual.min_y) * scale,
                p.pos[2],
                visual.world_size * scale,
                f32::from(p.species),
            ]);
        }
    }
    out
}

const TERRAIN_VS: &str = r#"
in vec3 a_pos;
in vec3 a_normal;
in vec2 a_uv;
uniform mat4 u_mvp;
out vec3 v_normal;
out vec2 v_uv;
void main() {
    v_normal = a_normal;
    v_uv = a_uv;
    gl_Position = u_mvp * vec4(a_pos, 1.0);
}
"#;

const TERRAIN_FS: &str = r#"
in vec3 v_normal;
in vec2 v_uv;
uniform sampler2D u_texture;
uniform vec3 u_color;
uniform int u_textured;
out vec4 f_color;
const vec3 LIGHT = vec3(0.4326, 0.7690, -0.3845);
void main() {
    vec3 albedo = u_textured == 1 ? texture(u_texture, v_uv).rgb : u_color;
    float shade = 0.5 + 0.65 * max(dot(normalize(v_normal), LIGHT), 0.0);
    f_color = vec4(min(albedo * shade, vec3(1.0)), 1.0);
}
"#;

const BILLBOARD_VS: &str = r#"
in vec2 a_corner;
in vec3 i_center;
in float i_size;
in float i_layer;
uniform mat4 u_mvp;
uniform vec3 u_right;
out vec3 v_uv;
void main() {
    vec3 p = i_center
        + u_right * a_corner.x * i_size * 0.5
        + vec3(0.0, 1.0, 0.0) * a_corner.y * i_size * 0.5;
    v_uv = vec3(a_corner.x * 0.5 + 0.5, 0.5 - a_corner.y * 0.5, i_layer);
    gl_Position = u_mvp * vec4(p, 1.0);
}
"#;

const BILLBOARD_FS: &str = r#"
in vec3 v_uv;
uniform sampler2DArray u_atlas;
out vec4 f_color;
void main() {
    vec4 t = texture(u_atlas, v_uv);
    if (t.a < 0.3) discard;
    f_color = vec4(t.rgb, 1.0);
}
"#;

const MODEL_VS: &str = r#"
in vec3 a_pos;
in vec3 a_normal;
in vec2 a_uv;
in vec3 i_pos;
in vec2 i_yaw_scale;
uniform mat4 u_mvp;
out vec3 v_normal;
out vec2 v_uv;
vec3 spin(vec3 v, float c, float s) {
    return vec3(v.x * c + v.z * s, v.y, -v.x * s + v.z * c);
}
void main() {
    float c = cos(i_yaw_scale.x);
    float s = sin(i_yaw_scale.x);
    v_normal = spin(a_normal, c, s);
    v_uv = a_uv;
    gl_Position = u_mvp * vec4(spin(a_pos, c, s) * i_yaw_scale.y + i_pos, 1.0);
}
"#;

const MODEL_FS: &str = r#"
in vec3 v_normal;
in vec2 v_uv;
uniform sampler2D u_texture;
uniform vec3 u_color;
uniform int u_textured;
out vec4 f_color;
const vec3 LIGHT = vec3(0.4326, 0.7690, -0.3845);
void main() {
    vec3 albedo = u_color;
    if (u_textured == 1) {
        vec4 t = texture(u_texture, v_uv);
        if (t.a < 0.43) discard;
        albedo = t.rgb;
    }
    float shade = 0.55 + 0.6 * abs(dot(normalize(v_normal), LIGHT));
    f_color = vec4(min(albedo * shade, vec3(1.0)), 1.0);
}
"#;

struct Frame {
    scene: Arc<Scene>,
    mvp: [f32; 16],
    right: [f32; 3],
    selection: Arc<Selection>,
    selection_id: u64,
    show_objects: bool,
}

struct GpuModel {
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    textures: Vec<glow::Texture>,
    batches: Vec<model3d::Batch>,
}

struct GpuScene {
    id: u64,
    terrain_vao: glow::VertexArray,
    terrain_vbo: glow::Buffer,
    terrain_ebo: glow::Buffer,
    terrain_indices: i32,
    terrain_texture: Option<glow::Texture>,
    atlas: glow::Texture,
    models: Vec<Option<GpuModel>>,
}

struct Programs {
    terrain: glow::Program,
    billboard: glow::Program,
    model: glow::Program,
}

struct Streams {
    corners: glow::Buffer,
    billboard_vao: glow::VertexArray,
    billboards: glow::Buffer,
    models: glow::Buffer,
    /// Początek danych gatunku w buforze `models` i liczba jego instancji.
    model_ranges: Vec<(i32, i32)>,
    billboard_count: i32,
    uploaded: u64,
}

#[derive(Default)]
struct Gpu {
    programs: Option<Programs>,
    streams: Option<Streams>,
    scene: Option<GpuScene>,
    error: Option<String>,
}

const VERTEX_STRIDE: i32 = std::mem::size_of::<Vertex>() as i32;
const INSTANCE_STRIDE: i32 = 20;

unsafe fn vertex_attributes(gl: &glow::Context, program: glow::Program) {
    use glow::HasContext as _;
    for (name, size, offset) in [("a_pos", 3, 0), ("a_normal", 3, 12), ("a_uv", 2, 24)] {
        if let Some(loc) = gl.get_attrib_location(program, name) {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_f32(loc, size, glow::FLOAT, false, VERTEX_STRIDE, offset);
        }
    }
}

/// Atrybuty instancji; `base` to przesunięcie początku danych w buforze.
unsafe fn instance_attributes(
    gl: &glow::Context,
    program: glow::Program,
    layout: &[(&str, i32, i32)],
    base: i32,
) {
    use glow::HasContext as _;
    for (name, size, offset) in layout {
        if let Some(loc) = gl.get_attrib_location(program, name) {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_f32(loc, *size, glow::FLOAT, false, INSTANCE_STRIDE, base + offset);
            gl.vertex_attrib_divisor(loc, 1);
        }
    }
}

const BILLBOARD_LAYOUT: [(&str, i32, i32); 3] =
    [("i_center", 3, 0), ("i_size", 1, 12), ("i_layer", 1, 16)];
const MODEL_LAYOUT: [(&str, i32, i32); 2] = [("i_pos", 3, 0), ("i_yaw_scale", 2, 12)];

unsafe fn upload_texture_2d(
    gl: &glow::Context,
    width: u32,
    height: u32,
    format: u32,
    internal: u32,
    data: &[u8],
) -> Result<glow::Texture, String> {
    use glow::HasContext as _;
    let texture = gl.create_texture()?;
    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        internal as i32,
        width as i32,
        height as i32,
        0,
        format,
        glow::UNSIGNED_BYTE,
        Some(data),
    );
    gl.generate_mipmap(glow::TEXTURE_2D);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::REPEAT as i32);
    Ok(texture)
}

impl Gpu {
    unsafe fn ensure_programs(&mut self, gl: &glow::Context) -> Result<(), String> {
        if self.programs.is_none() {
            self.programs = Some(Programs {
                terrain: build_program(gl, TERRAIN_VS, TERRAIN_FS)?,
                billboard: build_program(gl, BILLBOARD_VS, BILLBOARD_FS)?,
                model: build_program(gl, MODEL_VS, MODEL_FS)?,
            });
        }
        Ok(())
    }

    unsafe fn ensure_streams(&mut self, gl: &glow::Context) -> Result<(), String> {
        use glow::HasContext as _;
        if self.streams.is_some() {
            return Ok(());
        }
        let program = self.programs.as_ref().ok_or("Brak programów GL")?.billboard;
        let corners = gl.create_buffer()?;
        let billboards = gl.create_buffer()?;
        let models = gl.create_buffer()?;
        let billboard_vao = gl.create_vertex_array()?;
        gl.bind_vertex_array(Some(billboard_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(corners));
        let quad: [f32; 12] = [-1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 1.0, 1.0, -1.0, 1.0];
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&quad), glow::STATIC_DRAW);
        if let Some(loc) = gl.get_attrib_location(program, "a_corner") {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_f32(loc, 2, glow::FLOAT, false, 8, 0);
        }
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(billboards));
        instance_attributes(gl, program, &BILLBOARD_LAYOUT, 0);
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        self.streams = Some(Streams {
            corners,
            billboard_vao,
            billboards,
            models,
            model_ranges: Vec::new(),
            billboard_count: 0,
            uploaded: u64::MAX,
        });
        Ok(())
    }

    unsafe fn upload_scene(&mut self, gl: &glow::Context, scene: &Scene) -> Result<(), String> {
        use glow::HasContext as _;
        self.free_scene(gl);
        let programs = self.programs.as_ref().ok_or("Brak programów GL")?;
        let (terrain_program, model_program) = (programs.terrain, programs.model);

        let terrain_vao = gl.create_vertex_array()?;
        let terrain_vbo = gl.create_buffer()?;
        let terrain_ebo = gl.create_buffer()?;
        gl.bind_vertex_array(Some(terrain_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(terrain_vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&scene.terrain.vertices), glow::STATIC_DRAW);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(terrain_ebo));
        gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, as_bytes(&scene.terrain.indices), glow::STATIC_DRAW);
        vertex_attributes(gl, terrain_program);

        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        let terrain_texture = match &scene.image {
            Some(i) => Some(upload_texture_2d(gl, i.width, i.height, glow::RGB, glow::RGB8, &i.rgb)?),
            None => None,
        };

        let atlas = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(atlas));
        let layers = scene.species.len().max(1) as i32;
        let mut side = IMPOSTOR_SIZE as i32;
        let mut level = 0;
        while side >= 1 {
            gl.tex_image_3d(
                glow::TEXTURE_2D_ARRAY,
                level,
                glow::RGBA8 as i32,
                side,
                side,
                layers,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                None,
            );
            for (layer, visual) in scene.species.iter().enumerate() {
                gl.tex_sub_image_3d(
                    glow::TEXTURE_2D_ARRAY,
                    level,
                    0,
                    0,
                    layer as i32,
                    side,
                    side,
                    1,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(&visual.impostor_mips[level as usize]),
                );
            }
            side /= 2;
            level += 1;
        }
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);

        let mut models = Vec::with_capacity(scene.species.len());
        for visual in &scene.species {
            let Some(mesh) = &visual.mesh else {
                models.push(None);
                continue;
            };
            let vao = gl.create_vertex_array()?;
            let vbo = gl.create_buffer()?;
            let ebo = gl.create_buffer()?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&mesh.vertices), glow::STATIC_DRAW);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
            gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, as_bytes(&mesh.indices), glow::STATIC_DRAW);
            vertex_attributes(gl, model_program);
            let mut textures = Vec::with_capacity(mesh.textures.len());
            for t in &mesh.textures {
                textures.push(upload_texture_2d(gl, t.width, t.height, glow::RGBA, glow::RGBA8, &t.rgba)?);
            }
            models.push(Some(GpuModel { vao, vbo, ebo, textures, batches: mesh.batches.clone() }));
        }
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_texture(glow::TEXTURE_2D_ARRAY, None);

        self.scene = Some(GpuScene {
            id: scene.id,
            terrain_vao,
            terrain_vbo,
            terrain_ebo,
            terrain_indices: scene.terrain.indices.len() as i32,
            terrain_texture,
            atlas,
            models,
        });
        Ok(())
    }

    unsafe fn free_scene(&mut self, gl: &glow::Context) {
        use glow::HasContext as _;
        let Some(s) = self.scene.take() else {
            return;
        };
        gl.delete_vertex_array(s.terrain_vao);
        gl.delete_buffer(s.terrain_vbo);
        gl.delete_buffer(s.terrain_ebo);
        if let Some(t) = s.terrain_texture {
            gl.delete_texture(t);
        }
        gl.delete_texture(s.atlas);
        for m in s.models.into_iter().flatten() {
            gl.delete_vertex_array(m.vao);
            gl.delete_buffer(m.vbo);
            gl.delete_buffer(m.ebo);
            for t in m.textures {
                gl.delete_texture(t);
            }
        }
    }

    unsafe fn upload_selection(&mut self, gl: &glow::Context, frame: &Frame) -> Result<(), String> {
        use glow::HasContext as _;
        let streams = self.streams.as_mut().ok_or("Brak buforów GL")?;
        if streams.uploaded == frame.selection_id {
            return Ok(());
        }
        streams.uploaded = frame.selection_id;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(streams.billboards));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&frame.selection.billboards), glow::STREAM_DRAW);
        streams.billboard_count = frame.selection.billboards.len() as i32;

        let mut flat: Vec<ModelInstance> = Vec::with_capacity(frame.selection.model_count());
        streams.model_ranges.clear();
        for list in &frame.selection.models {
            streams.model_ranges.push(((flat.len() * INSTANCE_STRIDE as usize) as i32, list.len() as i32));
            flat.extend_from_slice(list);
        }
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(streams.models));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&flat), glow::STREAM_DRAW);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        Ok(())
    }

    unsafe fn draw(&mut self, gl: &glow::Context, frame: &Frame) -> Result<(), String> {
        use glow::HasContext as _;
        self.ensure_programs(gl)?;
        self.ensure_streams(gl)?;
        if self.scene.as_ref().map(|s| s.id) != Some(frame.scene.id) {
            self.upload_scene(gl, &frame.scene)?;
        }
        self.upload_selection(gl, frame)?;
        let (Some(programs), Some(streams), Some(scene)) =
            (&self.programs, &self.streams, &self.scene)
        else {
            return Ok(());
        };

        gl.enable(glow::DEPTH_TEST);
        gl.depth_func(glow::LESS);
        gl.depth_mask(true);
        gl.clear(glow::DEPTH_BUFFER_BIT);
        gl.disable(glow::BLEND);
        gl.disable(glow::CULL_FACE);
        gl.active_texture(glow::TEXTURE0);

        let uniform = |p: glow::Program, name: &str| gl.get_uniform_location(p, name);

        // teren
        let p = programs.terrain;
        gl.use_program(Some(p));
        gl.uniform_matrix_4_f32_slice(uniform(p, "u_mvp").as_ref(), false, &frame.mvp);
        gl.uniform_1_i32(uniform(p, "u_texture").as_ref(), 0);
        gl.uniform_3_f32_slice(uniform(p, "u_color").as_ref(), &PLAIN_TERRAIN_COLOR);
        gl.uniform_1_i32(uniform(p, "u_textured").as_ref(), i32::from(scene.terrain_texture.is_some()));
        gl.bind_texture(glow::TEXTURE_2D, scene.terrain_texture);
        gl.bind_vertex_array(Some(scene.terrain_vao));
        gl.draw_elements(glow::TRIANGLES, scene.terrain_indices, glow::UNSIGNED_INT, 0);

        if frame.show_objects {
            // billboardy
            let p = programs.billboard;
            gl.use_program(Some(p));
            gl.uniform_matrix_4_f32_slice(uniform(p, "u_mvp").as_ref(), false, &frame.mvp);
            gl.uniform_3_f32_slice(uniform(p, "u_right").as_ref(), &frame.right);
            gl.uniform_1_i32(uniform(p, "u_atlas").as_ref(), 0);
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(scene.atlas));
            gl.bind_vertex_array(Some(streams.billboard_vao));
            gl.draw_arrays_instanced(glow::TRIANGLES, 0, 6, streams.billboard_count);
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, None);

            // modele blisko kamery
            let p = programs.model;
            gl.use_program(Some(p));
            gl.uniform_matrix_4_f32_slice(uniform(p, "u_mvp").as_ref(), false, &frame.mvp);
            gl.uniform_1_i32(uniform(p, "u_texture").as_ref(), 0);
            gl.uniform_3_f32_slice(uniform(p, "u_color").as_ref(), &PLAIN_TERRAIN_COLOR);
            let textured = uniform(p, "u_textured");
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(streams.models));
            for (model, &(offset, count)) in scene.models.iter().zip(&streams.model_ranges) {
                let Some(model) = model.as_ref().filter(|_| count > 0) else {
                    continue;
                };
                gl.bind_vertex_array(Some(model.vao));
                instance_attributes(gl, p, &MODEL_LAYOUT, offset);
                for batch in &model.batches {
                    match batch.texture.and_then(|t| model.textures.get(t)) {
                        Some(texture) => {
                            gl.uniform_1_i32(textured.as_ref(), 1);
                            gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                        }
                        None => gl.uniform_1_i32(textured.as_ref(), 0),
                    }
                    gl.draw_elements_instanced(
                        glow::TRIANGLES,
                        batch.index_count as i32,
                        glow::UNSIGNED_INT,
                        batch.first_index as i32 * 4,
                        count,
                    );
                }
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }

        gl.bind_vertex_array(None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
        gl.disable(glow::DEPTH_TEST);
        Ok(())
    }
}

/// Dane programu potrzebne do widoku.
pub struct Inputs<'a> {
    pub project: &'a ForestProject,
    pub objects: &'a [PlacedObject],
    pub heightmap: Option<&'a Arc<AscHeightmap>>,
    pub image: Option<&'a Arc<MaskImage>>,
    pub show_objects: bool,
}

/// Odcisk danych wejściowych: zmiana oznacza potrzebę przebudowy sceny.
fn scene_key(input: &Inputs) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    input.objects.len().hash(&mut h);
    input.project.map_size_m.to_bits().hash(&mut h);
    input.heightmap.map(Arc::as_ptr).hash(&mut h);
    input.image.map(Arc::as_ptr).hash(&mut h);
    let step = (input.objects.len() / 64).max(1);
    for o in input.objects.iter().step_by(step) {
        o.x.to_bits().hash(&mut h);
        o.y.to_bits().hash(&mut h);
        o.model.hash(&mut h);
    }
    h.finish()
}

/// Zamienia obiekty na lekką postać i listę użytych modeli.
fn light_objects(project: &ForestProject, objects: &[PlacedObject]) -> (Vec<LightObject>, Vec<ModelRequest>) {
    let mut slots: HashMap<&str, u16> = HashMap::new();
    let mut models = Vec::new();
    let mut light = Vec::with_capacity(objects.len());
    for o in objects {
        let species = *slots.entry(o.model.as_str()).or_insert_with(|| {
            let key = normalize_model_name(&o.model);
            let color = project
                .species
                .iter()
                .enumerate()
                .find(|(_, s)| normalize_model_name(&s.model) == key)
                .map_or([200, 200, 200], |(i, s)| s.effective_color(i));
            models.push(ModelRequest { key, color });
            (models.len() - 1) as u16
        });
        light.push(LightObject {
            x: o.x as f32,
            z: o.y as f32,
            yaw: o.yaw as f32,
            scale: o.scale as f32,
            species,
        });
    }
    (light, models)
}

#[derive(Default)]
pub struct Map3d {
    gpu: Arc<Mutex<Gpu>>,
    scene: Option<Arc<Scene>>,
    camera: Option<MapCamera>,
    key: Option<u64>,
    building: Option<Receiver<Result<Scene, String>>>,
    build_error: Option<String>,
    cache: VisualCache,
    selection: Arc<Selection>,
    selection_id: u64,
    selection_view: Option<(MapCamera, u32)>,
}

impl Map3d {
    fn poll(&mut self) {
        let Some(rx) = &self.building else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(scene)) => {
                let keep_camera = self
                    .scene
                    .as_ref()
                    .is_some_and(|s| (s.size - scene.size).abs() < f32::EPSILON);
                if !keep_camera {
                    self.camera = Some(MapCamera::overview(&scene));
                }
                self.scene = Some(Arc::new(scene));
                self.selection_view = None;
                self.building = None;
                self.build_error = None;
            }
            Ok(Err(e)) => {
                self.build_error = Some(e);
                self.building = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.building = None,
        }
    }

    fn start_build(&mut self, ctx: &egui::Context, input: &Inputs, key: u64) {
        let (objects, models) = light_objects(input.project, input.objects);
        let build = BuildInput {
            id: key,
            size: input.project.map_size_m as f32,
            heightmap: input.heightmap.cloned(),
            image: input.image.cloned(),
            objects,
            models,
            cache: self.cache.clone(),
        };
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_scene(build)))
                .map_err(|_| "Nie udało się zbudować sceny 3D".to_string());
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.building = Some(rx);
    }

    /// Rysuje widok: lewy przycisk obraca, prawy/środkowy przesuwa, kółko przybliża,
    /// dwuklik wraca do widoku całej mapy.
    pub fn show(&mut self, ui: &mut egui::Ui, lang: Lang, input: Inputs) {
        self.poll();
        let key = scene_key(&input);
        if self.key != Some(key) {
            self.key = Some(key);
            self.start_build(ui.ctx(), &input, key);
        }

        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        ui.painter().rect_filled(rect, 0.0, BACKGROUND);

        if let (Some(scene), Some(camera)) = (self.scene.clone(), self.camera.as_mut()) {
            if response.dragged_by(egui::PointerButton::Primary) {
                camera.orbit(response.drag_delta());
            } else if response.dragged_by(egui::PointerButton::Secondary)
                || response.dragged_by(egui::PointerButton::Middle)
            {
                camera.pan(response.drag_delta(), rect.height(), &scene.terrain, scene.size);
            }
            if response.hovered() {
                let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll != 0.0 {
                    camera.zoom(scroll, scene.size);
                }
            }
            if response.double_clicked() {
                *camera = MapCamera::overview(&scene);
            }

            let view = *camera;
            let aspect = rect.width() / rect.height().max(1.0);
            let mvp = view.matrix(aspect, scene.size);
            let view_key = (view, aspect.to_bits());
            if self.selection_view != Some(view_key) {
                self.selection_view = Some(view_key);
                self.selection = Arc::new(select(
                    &scene,
                    view.eye(),
                    &mvp,
                    MAX_BILLBOARDS,
                    MAX_MODEL_INSTANCES,
                ));
                self.selection_id += 1;
            }

            let r = view_rotation(view.yaw, view.pitch)[0];
            let len = (r[0] * r[0] + r[2] * r[2]).sqrt().max(1e-4);
            let frame = Frame {
                scene: scene.clone(),
                mvp,
                right: [r[0] / len, 0.0, r[2] / len],
                selection: self.selection.clone(),
                selection_id: self.selection_id,
                show_objects: input.show_objects,
            };
            let gpu = self.gpu.clone();
            let callback = egui_glow::CallbackFn::new(move |_info, painter| {
                let mut gpu = gpu.lock().unwrap_or_else(|e| e.into_inner());
                // SAFETY: egui wywołuje to w wątku UI z aktualnym kontekstem GL.
                unsafe {
                    if let Err(e) = gpu.draw(painter.gl(), &frame) {
                        gpu.error = Some(e);
                    }
                }
            });
            ui.painter().add(egui::PaintCallback { rect, callback: Arc::new(callback) });
        }

        self.ui_overlay(ui, lang, rect, &input);
    }

    fn ui_overlay(&self, ui: &egui::Ui, lang: Lang, rect: egui::Rect, input: &Inputs) {
        let mut lines = Vec::new();
        if self.building.is_some() {
            lines.push(tr(lang, "Budowanie sceny 3D..."));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        if input.objects.is_empty() {
            lines.push(tr(lang, "Brak obiektów: użyj Generuj, aby zobaczyć las."));
        }
        if self.scene.is_some() && input.show_objects && !input.objects.is_empty() {
            lines.push(tf(
                lang,
                "Rysowane: {0} billboardów, {1} modeli z {2} obiektów",
                &[
                    &self.selection.billboards.len().to_string(),
                    &self.selection.model_count().to_string(),
                    &input.objects.len().to_string(),
                ],
            ));
        }
        lines.push(tr(lang, "LPM: obrót, PPM/środkowy: przesuwanie, kółko: przybliżenie, dwuklik: cała mapa"));
        let error = self
            .build_error
            .clone()
            .or_else(|| self.gpu.lock().unwrap_or_else(|e| e.into_inner()).error.clone());
        let painter = ui.painter_at(rect);
        let mut y = rect.top() + 8.0;
        let mut draw = |text: String, color: Color32| {
            let galley = painter.layout_no_wrap(text, egui::FontId::proportional(12.5), color);
            let pos = egui::pos2(rect.left() + 10.0, y);
            painter.rect_filled(
                egui::Rect::from_min_size(pos, galley.size()).expand(3.0),
                3.0,
                Color32::from_black_alpha(130),
            );
            y += galley.size().y + 8.0;
            painter.galley(pos, galley, Color32::WHITE);
        };
        for line in lines {
            draw(line, Color32::from_gray(235));
        }
        if let Some(e) = error {
            draw(e, Color32::from_rgb(255, 140, 130));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HILL: &str = "ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 500\nNODATA_value -9999\n\
        0 0 0\n0 300 0\n0 0 0\n";

    fn visual(with_mesh: bool) -> Arc<SpeciesVisual> {
        Arc::new(SpeciesVisual {
            impostor_mips: Vec::new(),
            world_size: 20.0,
            center_y: 1.0,
            min_y: -10.0,
            mesh: with_mesh.then(|| Arc::new(ModelMesh::default())),
        })
    }

    fn object(x: f32, z: f32) -> LightObject {
        LightObject { x, z, yaw: 90.0, scale: 1.0, species: 0 }
    }

    fn flat_scene(objects: &[LightObject], with_mesh: bool) -> Scene {
        let terrain = Terrain::build(None, 2048.0);
        let (placed, cells) = build_cells(&terrain, 2048.0, objects);
        Scene {
            id: 1,
            size: 2048.0,
            terrain,
            image: None,
            species: vec![visual(with_mesh)],
            placed,
            cells,
        }
    }

    fn camera_at(target: [f32; 3], distance: f32) -> MapCamera {
        MapCamera { target, yaw: 0.0, pitch: 0.8, distance }
    }

    #[test]
    fn terrain_follows_the_heightmap_and_orients_the_image() {
        let hm = AscHeightmap::parse(HILL).unwrap();
        let t = Terrain::build(Some(&hm), 1500.0);
        assert!(t.height_at(750.0, 750.0) > 50.0, "szczyt (siatka węzłów uśrednia środek komórki)");
        assert!(t.height_at(0.0, 0.0).abs() < 1.0, "narożnik");
        assert_eq!(t.indices.len(), t.cells * t.cells * 6);
        assert_eq!(t.vertices[0].uv, [0.0, 1.0], "południe = dół obrazu");
    }

    #[test]
    fn flat_terrain_without_heightmap_is_two_triangles() {
        let t = Terrain::build(None, 1000.0);
        assert_eq!(t.indices.len(), 6);
        assert_eq!(t.height_at(500.0, 500.0), 0.0);
    }

    #[test]
    fn objects_are_sorted_into_cells_and_stay_on_the_map() {
        let objects = [object(10.0, 10.0), object(300.0, 10.0), object(12.0, 12.0), object(9999.0, 5.0)];
        let scene = flat_scene(&objects, false);
        assert_eq!(scene.placed.len(), 3, "obiekt poza mapą pominięty");
        assert_eq!(scene.cells.len(), 2);
        assert_eq!(scene.cells.iter().map(|c| c.len).sum::<usize>(), 3);
    }

    #[test]
    fn near_objects_become_models_and_far_ones_billboards() {
        let objects = [object(1000.0, 1000.0), object(1900.0, 1900.0)];
        let scene = flat_scene(&objects, true);
        let cam = camera_at([1000.0, 0.0, 1000.0], 60.0);
        let m = cam.matrix(1.0, scene.size);
        let wide = camera_at([1000.0, 0.0, 1000.0], 60.0);
        let s = select(&scene, wide.eye(), &m, 1000, 10);
        assert_eq!(s.model_count(), 1, "obiekt w centrum kadru jako model");
        let placed = s.models[0][0];
        assert_eq!(placed[1], 10.0, "spód modelu na terenie");
        assert!((placed[3] - std::f32::consts::FRAC_PI_2).abs() < 1e-4, "yaw w radianach");
    }

    #[test]
    fn models_fall_back_to_billboards_without_a_mesh_or_over_the_limit() {
        let objects = [object(1000.0, 1000.0), object(1001.0, 1001.0)];
        let scene = flat_scene(&objects, false);
        let cam = camera_at([1000.0, 0.0, 1000.0], 60.0);
        let s = select(&scene, cam.eye(), &cam.matrix(1.0, scene.size), 1000, 10);
        assert_eq!((s.model_count(), s.billboards.len()), (0, 2));

        let scene = flat_scene(&objects, true);
        let s = select(&scene, cam.eye(), &cam.matrix(1.0, scene.size), 1000, 1);
        assert_eq!((s.model_count(), s.billboards.len()), (1, 1));
    }

    #[test]
    fn billboard_budget_is_respected_and_thinning_is_compensated() {
        let objects: Vec<LightObject> = (0..200)
            .flat_map(|i| (0..200).map(move |j| object(i as f32 * 10.0 + 1.0, j as f32 * 10.0 + 1.0)))
            .collect();
        let scene = flat_scene(&objects, false);
        let cam = camera_at([1024.0, 0.0, 1024.0], 3000.0);
        let m = cam.matrix(1.0, scene.size);
        let budget = 5000;
        let s = select(&scene, cam.eye(), &m, budget, 0);
        assert!(!s.billboards.is_empty());
        assert!(s.billboards.len() <= budget + scene.cells.len(), "{}", s.billboards.len());
        assert!(s.billboards.iter().any(|b| b[3] > 20.0), "przerzedzone są większe");
    }

    #[test]
    fn cells_behind_the_camera_are_skipped() {
        let cam = camera_at([1000.0, 0.0, 1000.0], 100.0);
        let m = cam.matrix(1.0, 2048.0);
        assert!(box_visible(&m, [990.0, 0.0, 990.0], [1010.0, 5.0, 1010.0]));
        let forward = view_rotation(cam.yaw, cam.pitch)[2];
        let behind: [f32; 3] = std::array::from_fn(|i| cam.eye()[i] - forward[i] * 500.0);
        let min = [behind[0] - 5.0, behind[1] - 5.0, behind[2] - 5.0];
        let max = [behind[0] + 5.0, behind[1] + 5.0, behind[2] + 5.0];
        assert!(!box_visible(&m, min, max));
    }

    #[test]
    fn camera_keeps_the_target_on_the_map() {
        let terrain = Terrain::build(None, 1000.0);
        let mut cam = camera_at([990.0, 0.0, 990.0], 100.0);
        for _ in 0..50 {
            cam.pan(Vec2::new(-500.0, 500.0), 100.0, &terrain, 1000.0);
        }
        assert!((0.0..=1000.0).contains(&cam.target[0]));
        assert!((0.0..=1000.0).contains(&cam.target[2]));
        cam.pitch = 0.8;
        cam.orbit(Vec2::new(0.0, 100000.0));
        assert!(cam.pitch <= 1.5);
    }

    #[test]
    fn fallback_visual_is_a_solid_shape_in_the_species_color() {
        let v = SpeciesVisual::fallback([10, 20, 30]);
        let n = IMPOSTOR_SIZE as usize;
        assert_eq!(v.impostor_mips[0].len(), n * n * 4);
        let centre_bottom = ((n - 1) * n + n / 2) * 4;
        assert_eq!(&v.impostor_mips[0][centre_bottom..centre_bottom + 4], &[10, 20, 30, 255]);
        assert!(v.mesh.is_none());
    }

    #[test]
    fn impostor_mips_keep_sparse_foliage_visible() {
        // rzadkie „liście”: co czwarty piksel w co drugim wierszu
        let n = 64usize;
        let mut base = vec![0u8; n * n * 4];
        for y in (0..n).step_by(2) {
            for x in (0..n).step_by(4) {
                base[(y * n + x) * 4..(y * n + x) * 4 + 4].copy_from_slice(&[200, 100, 50, 255]);
            }
        }
        let coverage = alpha_coverage(&base);
        let mips = coverage_preserving_mips(base, n);
        assert_eq!(mips.len(), 7, "64 -> 1");
        assert_eq!(mips.last().unwrap().len(), 4);
        for level in &mips[..5] {
            let c = alpha_coverage(level);
            assert!(c >= coverage * 0.8, "pokrycie {c} przy {coverage}");
        }
        assert!(mips[3].chunks_exact(4).all(|p| p[0] > 150), "bez ciemnych obwódek");
    }

    #[test]
    fn repeated_models_share_one_slot() {
        let project = ForestProject::default();
        let make = |model: &str| PlacedObject {
            model: model.into(),
            x: 1.0,
            y: 2.0,
            yaw: 0.0,
            pitch: 0.0,
            roll: 0.0,
            scale: 1.0,
            elevation: 0.0,
            zone_index: 0,
            species_index: 0,
        };
        let (light, models) = light_objects(&project, &[make("t_A_1f"), make("b_x"), make("t_A_1f")]);
        assert_eq!(models.len(), 2);
        assert_eq!(light[0].species, light[2].species);
        assert_ne!(light[0].species, light[1].species);
    }
}
