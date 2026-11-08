//! Interaktywny podgląd modelu 3D rysowany przez OpenGL w oknie egui.

use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, Sense, Vec2};
use eframe::{egui_glow, glow};
use forest_core::model3d::{Batch, ModelMesh, Vertex};

const FOV_Y_DEG: f32 = 40.0;
const DEFAULT_YAW: f32 = 0.6;
const DEFAULT_PITCH: f32 = 0.14;
const MAX_PITCH: f32 = 1.5;
const BACKGROUND: Color32 = Color32::from_rgb(38, 40, 44);
const GRID_COLOR: [f32; 3] = [0.34, 0.36, 0.40];
const FALLBACK_COLOR: [f32; 3] = [0.42, 0.50, 0.34];

/// Wiersze macierzy obrotu świat → kamera (układ lewoskrętny, Y w górę).
pub(crate) fn view_rotation(yaw: f32, pitch: f32) -> [[f32; 3]; 3] {
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    [[cy, 0.0, sy], [-sy * sp, cp, cy * sp], [-sy * cp, -sp, cy * cp]]
}

/// Macierz widoku i rzutowania perspektywicznego (kolumnami) dla kamery orbitalnej.
pub(crate) fn view_projection(
    r: [[f32; 3]; 3],
    target: [f32; 3],
    distance: f32,
    fov_y_deg: f32,
    aspect: f32,
    near: f32,
    far: f32,
) -> [f32; 16] {
    let translate: [f32; 3] =
        std::array::from_fn(|i| -(r[i][0] * target[0] + r[i][1] * target[1] + r[i][2] * target[2]));
    let f = 1.0 / (fov_y_deg.to_radians() * 0.5).tan();
    let (a, b) = ((far + near) / (far - near), -2.0 * far * near / (far - near));
    let (tx, ty, tz) = (translate[0], translate[1], translate[2] + distance);
    // kolumnami: x' = f/aspect * xv, y' = f * yv, z' = a*zv + b, w' = zv
    let fx = f / aspect;
    [
        fx * r[0][0], f * r[1][0], a * r[2][0], r[2][0],
        fx * r[0][1], f * r[1][1], a * r[2][1], r[2][1],
        fx * r[0][2], f * r[1][2], a * r[2][2], r[2][2],
        fx * tx, f * ty, a * tz + b, tz,
    ]
}

/// Kompiluje i linkuje program GLSL (nagłówek wersji dobierany do kontekstu).
pub(crate) unsafe fn build_program(
    gl: &glow::Context,
    vertex: &str,
    fragment: &str,
) -> Result<glow::Program, String> {
    use glow::HasContext as _;
    let version = egui_glow::ShaderVersion::get(gl);
    if !version.is_new_shader_interface() {
        return Err("Podgląd 3D wymaga OpenGL 3.0 lub nowszego".into());
    }
    let header = format!(
        "{}\n#ifdef GL_ES\nprecision highp float;\nprecision highp sampler2DArray;\n#endif\n",
        version.version_declaration()
    );
    let program = gl.create_program()?;
    let mut shaders = Vec::new();
    for (kind, source) in [(glow::VERTEX_SHADER, vertex), (glow::FRAGMENT_SHADER, fragment)] {
        let shader = gl.create_shader(kind)?;
        gl.shader_source(shader, &format!("{header}{source}"));
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            return Err(gl.get_shader_info_log(shader));
        }
        gl.attach_shader(program, shader);
        shaders.push(shader);
    }
    gl.link_program(program);
    if !gl.get_program_link_status(program) {
        return Err(gl.get_program_info_log(program));
    }
    for s in shaders {
        gl.detach_shader(program, s);
        gl.delete_shader(s);
    }
    Ok(program)
}

/// Orbitalna kamera wokół środka modelu. Układ modelu jest lewoskrętny (Y w górę).
#[derive(Clone, Copy, Debug)]
struct Camera {
    target: [f32; 3],
    distance: f32,
    radius: f32,
    yaw: f32,
    pitch: f32,
}

impl Camera {
    fn fit(mesh: &ModelMesh) -> Self {
        let radius = mesh.radius().max(0.1);
        Self {
            target: mesh.center(),
            distance: radius / (FOV_Y_DEG.to_radians() * 0.5).sin() * 1.02,
            radius,
            yaw: DEFAULT_YAW,
            pitch: DEFAULT_PITCH,
        }
    }

    fn rotation(&self) -> [[f32; 3]; 3] {
        view_rotation(self.yaw, self.pitch)
    }

    fn view_projection(&self, aspect: f32) -> [f32; 16] {
        let near = (self.distance - self.radius * 2.0).max(self.radius * 0.02);
        let far = self.distance + self.radius * 4.0;
        view_projection(self.rotation(), self.target, self.distance, FOV_Y_DEG, aspect, near, far)
    }

    fn orbit(&mut self, delta: Vec2) {
        self.yaw -= delta.x * 0.01;
        self.pitch = (self.pitch + delta.y * 0.01).clamp(-MAX_PITCH, MAX_PITCH);
    }

    fn pan(&mut self, delta: Vec2, viewport_height: f32) {
        let units_per_px = 2.0 * self.distance * (FOV_Y_DEG.to_radians() * 0.5).tan()
            / viewport_height.max(1.0);
        let r = self.rotation();
        for i in 0..3 {
            self.target[i] += (-r[0][i] * delta.x + r[1][i] * delta.y) * units_per_px;
        }
    }

    fn zoom(&mut self, scroll: f32) {
        let factor = (-scroll * 0.0015).exp();
        self.distance = (self.distance * factor).clamp(self.radius * 0.15, self.radius * 12.0);
    }
}

/// Dane jednej klatki przekazywane do wątku renderującego egui.
struct Frame {
    mesh: Option<(u64, Arc<ModelMesh>)>,
    mvp: [f32; 16],
}

#[derive(Default)]
struct Gpu {
    program: Option<glow::Program>,
    uploaded: Option<Uploaded>,
    error: Option<String>,
}

struct Uploaded {
    id: u64,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    grid_vao: glow::VertexArray,
    grid_vbo: glow::Buffer,
    grid_vertices: i32,
    textures: Vec<glow::Texture>,
    batches: Vec<Batch>,
}

const VERTEX_SHADER: &str = r#"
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

const FRAGMENT_SHADER: &str = r#"
in vec3 v_normal;
in vec2 v_uv;
uniform sampler2D u_texture;
uniform vec3 u_color;
uniform int u_mode; // 0 = tekstura, 1 = kolor z oświetleniem, 2 = kolor płaski
out vec4 f_color;
const vec3 LIGHT = vec3(0.4326, 0.7690, -0.3845);
void main() {
    if (u_mode == 2) {
        f_color = vec4(u_color, 1.0);
        return;
    }
    vec3 albedo = u_color;
    if (u_mode == 0) {
        vec4 t = texture(u_texture, v_uv);
        if (t.a < 0.43) discard;
        albedo = t.rgb;
    }
    float shade = 0.55 + 0.6 * abs(dot(normalize(v_normal), LIGHT));
    f_color = vec4(min(albedo * shade, vec3(1.0)), 1.0);
}
"#;

pub(crate) fn as_bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: `T` to dane POD (`Vertex` ma repr(C), reszta to liczby), a wycinek bajtów
    // obejmuje dokładnie tę samą pamięć i jest tylko do odczytu.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

/// Linie siatki podłoża na wysokości podstawy modelu, z oczkiem 1/2/5/10 m.
fn grid_vertices(mesh: &ModelMesh) -> Vec<Vertex> {
    let c = mesh.center();
    let half = mesh.radius().max(1.0) * 1.3;
    let step = [1.0f32, 2.0, 5.0, 10.0, 20.0]
        .into_iter()
        .find(|s| half / s <= 12.0)
        .unwrap_or(50.0);
    let y = mesh.min[1];
    let n = (half / step).ceil() as i32;
    let extent = n as f32 * step;
    let (ox, oz) = ((c[0] / step).round() * step, (c[2] / step).round() * step);
    let vertex = |x: f32, z: f32| Vertex { pos: [x, y, z], normal: [0.0, 1.0, 0.0], uv: [0.0, 0.0] };
    let mut out = Vec::with_capacity((2 * n as usize + 1) * 4);
    for i in -n..=n {
        let d = i as f32 * step;
        out.push(vertex(ox + d, oz - extent));
        out.push(vertex(ox + d, oz + extent));
        out.push(vertex(ox - extent, oz + d));
        out.push(vertex(ox + extent, oz + d));
    }
    out
}

impl Gpu {
    unsafe fn program(&mut self, gl: &glow::Context) -> Result<glow::Program, String> {
        if let Some(p) = self.program {
            return Ok(p);
        }
        let program = build_program(gl, VERTEX_SHADER, FRAGMENT_SHADER)?;
        self.program = Some(program);
        Ok(program)
    }

    unsafe fn vertex_layout(gl: &glow::Context, program: glow::Program) {
        use glow::HasContext as _;
        let stride = std::mem::size_of::<Vertex>() as i32;
        for (name, size, offset) in [("a_pos", 3, 0), ("a_normal", 3, 12), ("a_uv", 2, 24)] {
            if let Some(loc) = gl.get_attrib_location(program, name) {
                gl.enable_vertex_attrib_array(loc);
                gl.vertex_attrib_pointer_f32(loc, size, glow::FLOAT, false, stride, offset);
            }
        }
    }

    unsafe fn upload(
        &mut self,
        gl: &glow::Context,
        program: glow::Program,
        id: u64,
        mesh: &ModelMesh,
    ) -> Result<(), String> {
        use glow::HasContext as _;
        self.free(gl);

        let vao = gl.create_vertex_array()?;
        let vbo = gl.create_buffer()?;
        let ebo = gl.create_buffer()?;
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&mesh.vertices), glow::STATIC_DRAW);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        gl.buffer_data_u8_slice(
            glow::ELEMENT_ARRAY_BUFFER,
            as_bytes(&mesh.indices),
            glow::STATIC_DRAW,
        );
        Self::vertex_layout(gl, program);

        let grid = grid_vertices(mesh);
        let grid_vao = gl.create_vertex_array()?;
        let grid_vbo = gl.create_buffer()?;
        gl.bind_vertex_array(Some(grid_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(grid_vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(&grid), glow::STATIC_DRAW);
        Self::vertex_layout(gl, program);
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);

        let mut textures = Vec::with_capacity(mesh.textures.len());
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        for image in &mesh.textures {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                image.width as i32,
                image.height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                Some(&image.rgba),
            );
            gl.generate_mipmap(glow::TEXTURE_2D);
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR_MIPMAP_LINEAR as i32,
            );
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::REPEAT as i32);
            textures.push(texture);
        }
        gl.bind_texture(glow::TEXTURE_2D, None);

        self.uploaded = Some(Uploaded {
            id,
            vao,
            vbo,
            ebo,
            grid_vao,
            grid_vbo,
            grid_vertices: grid.len() as i32,
            textures,
            batches: mesh.batches.clone(),
        });
        Ok(())
    }

    unsafe fn free(&mut self, gl: &glow::Context) {
        use glow::HasContext as _;
        if let Some(u) = self.uploaded.take() {
            gl.delete_vertex_array(u.vao);
            gl.delete_vertex_array(u.grid_vao);
            gl.delete_buffer(u.vbo);
            gl.delete_buffer(u.ebo);
            gl.delete_buffer(u.grid_vbo);
            for t in u.textures {
                gl.delete_texture(t);
            }
        }
    }

    unsafe fn draw(&mut self, gl: &glow::Context, frame: &Frame) -> Result<(), String> {
        use glow::HasContext as _;
        let Some((id, mesh)) = &frame.mesh else {
            return Ok(());
        };
        let program = self.program(gl)?;
        if self.uploaded.as_ref().map(|u| u.id) != Some(*id) {
            self.upload(gl, program, *id, mesh)?;
        }
        let Some(u) = &self.uploaded else {
            return Ok(());
        };

        gl.enable(glow::DEPTH_TEST);
        gl.depth_func(glow::LESS);
        gl.depth_mask(true);
        gl.clear(glow::DEPTH_BUFFER_BIT);
        gl.disable(glow::BLEND);
        gl.disable(glow::CULL_FACE); // liście są dwustronne

        gl.use_program(Some(program));
        let uniform = |name: &str| gl.get_uniform_location(program, name);
        gl.uniform_matrix_4_f32_slice(uniform("u_mvp").as_ref(), false, &frame.mvp);
        gl.uniform_1_i32(uniform("u_texture").as_ref(), 0);
        gl.active_texture(glow::TEXTURE0);
        let mode = uniform("u_mode");
        let color = uniform("u_color");

        gl.uniform_1_i32(mode.as_ref(), 2);
        gl.uniform_3_f32_slice(color.as_ref(), &GRID_COLOR);
        gl.bind_vertex_array(Some(u.grid_vao));
        gl.draw_arrays(glow::LINES, 0, u.grid_vertices);

        gl.bind_vertex_array(Some(u.vao));
        gl.uniform_3_f32_slice(color.as_ref(), &FALLBACK_COLOR);
        for batch in &u.batches {
            match batch.texture.and_then(|t| u.textures.get(t)) {
                Some(texture) => {
                    gl.uniform_1_i32(mode.as_ref(), 0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                }
                None => gl.uniform_1_i32(mode.as_ref(), 1),
            }
            gl.draw_elements(
                glow::TRIANGLES,
                batch.index_count as i32,
                glow::UNSIGNED_INT,
                batch.first_index as i32 * 4,
            );
        }

        gl.bind_vertex_array(None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
        gl.disable(glow::DEPTH_TEST);
        Ok(())
    }
}

#[derive(Default)]
pub struct Viewport {
    gpu: Arc<Mutex<Gpu>>,
    mesh: Option<(u64, Arc<ModelMesh>)>,
    camera: Option<Camera>,
    next_id: u64,
}

impl Viewport {
    pub fn set_mesh(&mut self, mesh: Option<Arc<ModelMesh>>) {
        self.camera = mesh.as_deref().map(Camera::fit);
        self.next_id += 1;
        self.mesh = mesh.map(|m| (self.next_id, m));
    }

    pub fn mesh(&self) -> Option<&ModelMesh> {
        self.mesh.as_ref().map(|(_, m)| m.as_ref())
    }

    /// Ostatni błąd OpenGL (np. brak wymaganej wersji sterownika).
    pub fn error(&self) -> Option<String> {
        self.gpu.lock().unwrap_or_else(|e| e.into_inner()).error.clone()
    }

    /// Rysuje podgląd: lewy przycisk obraca, prawy/środkowy przesuwa, kółko przybliża,
    /// dwuklik wraca do domyślnego ujęcia.
    pub fn show(&mut self, ui: &mut egui::Ui, size: Vec2) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        ui.painter().rect_filled(rect, 3.0, BACKGROUND);

        let Some(camera) = &mut self.camera else {
            return response;
        };
        if response.dragged_by(egui::PointerButton::Primary) {
            camera.orbit(response.drag_delta());
        } else if response.dragged_by(egui::PointerButton::Secondary)
            || response.dragged_by(egui::PointerButton::Middle)
        {
            camera.pan(response.drag_delta(), rect.height());
        }
        if response.hovered() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 {
                camera.zoom(scroll);
            }
        }
        if response.double_clicked() {
            if let Some((_, mesh)) = &self.mesh {
                *camera = Camera::fit(mesh);
            }
        }

        let frame = Frame {
            mesh: self.mesh.clone(),
            mvp: camera.view_projection(rect.width() / rect.height().max(1.0)),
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
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> ModelMesh {
        ModelMesh { min: [-2.0, 0.0, -2.0], max: [2.0, 20.0, 2.0], ..Default::default() }
    }

    fn project(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
        let v = |r: usize, w: f32| m[r] * p[0] + m[4 + r] * p[1] + m[8 + r] * p[2] + m[12 + r] * w;
        let w = v(3, 1.0);
        [v(0, 1.0) / w, v(1, 1.0) / w, v(2, 1.0) / w]
    }

    #[test]
    fn model_is_centred_and_upright_on_screen() {
        let cam = Camera::fit(&tree());
        let m = cam.view_projection(1.0);
        let center = project(&m, cam.target);
        assert!(center[0].abs() < 1e-4 && center[1].abs() < 1e-4, "{center:?}");
        assert!(center[2].abs() < 1.0, "środek w zakresie głębi: {center:?}");
        let top = project(&m, [0.0, 20.0, 0.0]);
        let base = project(&m, [0.0, 0.0, 0.0]);
        assert!(top[1] > base[1] + 0.5, "wierzchołek nad podstawą");
        assert!(top[1] < 1.0 && base[1] > -1.0, "model mieści się w kadrze");
    }

    #[test]
    fn camera_looks_down_at_default_pitch() {
        let cam = Camera::fit(&tree());
        let m = cam.view_projection(1.0);
        // patrząc z góry, punkt na ziemi dalej od kamery jest wyżej na ekranie
        let forward = cam.rotation()[2];
        let near = [-forward[0] * 5.0, 0.0, -forward[2] * 5.0];
        let far = [forward[0] * 5.0, 0.0, forward[2] * 5.0];
        assert!(project(&m, far)[1] > project(&m, near)[1]);
    }

    #[test]
    fn zoom_is_limited() {
        let mut cam = Camera::fit(&tree());
        for _ in 0..200 {
            cam.zoom(500.0);
        }
        assert!(cam.distance >= cam.radius * 0.15 - 1e-3);
        for _ in 0..200 {
            cam.zoom(-500.0);
        }
        assert!(cam.distance <= cam.radius * 12.0 + 1e-3);
    }

    fn frame(ctx: &egui::Context, viewport: &mut Viewport, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(500.0, 500.0))),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                viewport.show(ui, Vec2::new(400.0, 400.0));
            });
        });
    }

    #[test]
    fn dragging_orbits_and_scrolling_zooms() {
        let ctx = egui::Context::default();
        let mut viewport = Viewport::default();
        viewport.set_mesh(Some(Arc::new(tree())));
        let before = viewport.camera.unwrap();

        let start = egui::pos2(100.0, 100.0);
        let end = egui::pos2(180.0, 140.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        for events in [
            vec![egui::Event::PointerMoved(start)],
            vec![button(start, true)],
            vec![egui::Event::PointerMoved(egui::pos2(140.0, 120.0))],
            vec![egui::Event::PointerMoved(end)],
            vec![button(end, false)],
        ] {
            frame(&ctx, &mut viewport, events);
        }
        let orbited = viewport.camera.unwrap();
        assert!(orbited.yaw < before.yaw, "przeciągnięcie w prawo obraca model");
        assert!(orbited.pitch > before.pitch, "przeciągnięcie w dół unosi kamerę");
        assert_eq!(orbited.distance, before.distance);

        for _ in 0..4 {
            frame(&ctx, &mut viewport, vec![egui::Event::Scroll(Vec2::new(0.0, 120.0))]);
        }
        assert!(viewport.camera.unwrap().distance < before.distance, "kółko przybliża");
    }

    #[test]
    fn empty_viewport_does_not_touch_the_camera() {
        let ctx = egui::Context::default();
        let mut viewport = Viewport::default();
        frame(&ctx, &mut viewport, vec![egui::Event::PointerMoved(egui::pos2(50.0, 50.0))]);
        assert!(viewport.camera.is_none());
        assert!(viewport.mesh().is_none());
    }

    #[test]
    fn grid_has_paired_line_endpoints_at_model_base() {
        let g = grid_vertices(&tree());
        assert_eq!(g.len() % 2, 0);
        assert!(g.iter().all(|v| v.pos[1] == 0.0));
    }
}
