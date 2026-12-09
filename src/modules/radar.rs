//! ADS-B/AIS radar: tactical map view with target selection and tracking.

use std::f64::consts::PI;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::core::input::Action;
use crate::core::logging;
use crate::core::process_manager::ProcessManager;
use crate::core::system_stats::SystemStats;
use crate::core::ui::{CharGridAction, CharGridInput};
use crate::gfx::Canvas;
use crate::theme::*;

use super::{Outcome, ToolScreen};

const CENTER_LAT: f64 = -25.2637;
const CENTER_LON: f64 = -57.5759;
const FETCH_INTERVAL: Duration = Duration::from_secs(8);
const FETCH_TIMEOUT_SECS: &str = "8";
const MAX_TARGETS: usize = 80;
const TRAIL_LEN: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Aircraft,
    Ships,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Aircraft => "AVIONES",
            Mode::Ships => "BARCOS",
        }
    }

    fn short(self) -> &'static str {
        match self {
            Mode::Aircraft => "AIR",
            Mode::Ships => "SEA",
        }
    }

    fn toggle(self) -> Self {
        match self {
            Mode::Aircraft => Mode::Ships,
            Mode::Ships => Mode::Aircraft,
        }
    }
}

#[derive(Clone, Debug)]
struct Target {
    id: String,
    kind: Mode,
    callsign: String,
    lat: f64,
    lon: f64,
    alt_ft: Option<i32>,
    speed_kt: Option<i32>,
    track_deg: Option<f32>,
    trail: Vec<(f64, f64)>,
}

struct ZoomLevel {
    px_per_deg: f64,
    label: &'static str,
}

const ZOOMS: &[ZoomLevel] = &[
    ZoomLevel {
        px_per_deg: 0.85,
        label: "MUNDO",
    },
    ZoomLevel {
        px_per_deg: 3.0,
        label: "3000KM",
    },
    ZoomLevel {
        px_per_deg: 10.0,
        label: "900KM",
    },
    ZoomLevel {
        px_per_deg: 40.0,
        label: "230KM",
    },
    ZoomLevel {
        px_per_deg: 150.0,
        label: "60KM",
    },
    ZoomLevel {
        px_per_deg: 500.0,
        label: "18KM",
    },
];

const VIEW_HALF_DEG: f64 = 92.0;

#[derive(Deserialize)]
struct MapFile {
    #[allow(dead_code)]
    name: Option<String>,
    polylines: Vec<Vec<[f64; 2]>>,
}

struct MapLine {
    points: Vec<[f64; 2]>,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
}

impl MapLine {
    fn new(points: Vec<[f64; 2]>) -> Self {
        let mut min_lat = f64::MAX;
        let mut max_lat = f64::MIN;
        let mut min_lon = f64::MAX;
        let mut max_lon = f64::MIN;
        for point in &points {
            min_lat = min_lat.min(point[0]);
            max_lat = max_lat.max(point[0]);
            min_lon = min_lon.min(point[1]);
            max_lon = max_lon.max(point[1]);
        }
        Self {
            points,
            min_lat,
            max_lat,
            min_lon,
            max_lon,
        }
    }
}

enum WorkerMsg {
    Targets { mode: Mode, targets: Vec<Target> },
    Error { mode: Mode, error: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuItem {
    Mode,
    NextTarget,
    Search,
    CenterHome,
    ClearTrack,
    Close,
}

impl MenuItem {
    const ALL: [MenuItem; 6] = [
        MenuItem::Mode,
        MenuItem::NextTarget,
        MenuItem::Search,
        MenuItem::CenterHome,
        MenuItem::ClearTrack,
        MenuItem::Close,
    ];

    fn label(self) -> &'static str {
        match self {
            MenuItem::Mode => "MODO AIR/SEA",
            MenuItem::NextTarget => "SIGUIENTE TARGET",
            MenuItem::Search => "BUSCAR MATRICULA",
            MenuItem::CenterHome => "CENTRAR ASUNCION",
            MenuItem::ClearTrack => "LIMPIAR SEGUIMIENTO",
            MenuItem::Close => "CERRAR",
        }
    }
}

pub struct RadarScreen {
    root: PathBuf,
    center_lat: f64,
    center_lon: f64,
    zoom_idx: usize,
    mode: Mode,
    targets: Vec<Target>,
    locked_target: Option<String>,
    search_query: String,
    search_input: Option<CharGridInput>,
    menu_open: bool,
    menu_idx: usize,
    status: String,
    last_fetch: Option<Instant>,
    rx: Option<Receiver<WorkerMsg>>,
    fetching: bool,
    map_lines: Vec<MapLine>,
    dept_lines: Vec<MapLine>,
    draw_buf: String,
}

impl RadarScreen {
    pub fn new(root: &Path) -> Self {
        let mut s = Self {
            root: root.to_path_buf(),
            center_lat: 0.0,
            center_lon: 0.0,
            zoom_idx: 0,
            mode: Mode::Aircraft,
            targets: Vec::new(),
            locked_target: None,
            search_query: String::new(),
            search_input: None,
            menu_open: false,
            menu_idx: 0,
            status: "Iniciando radar...".to_string(),
            last_fetch: None,
            rx: None,
            fetching: false,
            map_lines: Vec::new(),
            dept_lines: Vec::new(),
            draw_buf: String::with_capacity(64),
        };
        s.load_map();
        s.spawn_fetch();
        s
    }

    fn load_map(&mut self) {
        for file in ["world.json", "rio_paraguay.json"] {
            let path = self.root.join("assets").join("map").join(file);
            let Ok(data) = fs::read_to_string(path) else {
                continue;
            };
            let Ok(map) = serde_json::from_str::<MapFile>(&data) else {
                continue;
            };
            self.map_lines.extend(
                map.polylines
                    .into_iter()
                    .filter(|line| line.len() >= 2)
                    .map(MapLine::new),
            );
        }
        let dept_path = self
            .root
            .join("assets")
            .join("map")
            .join("paraguay_departamentos.json");
        if let Ok(data) = fs::read_to_string(dept_path) {
            if let Ok(map) = serde_json::from_str::<MapFile>(&data) {
                self.dept_lines.extend(
                    map.polylines
                        .into_iter()
                        .filter(|line| line.len() >= 2)
                        .map(MapLine::new),
                );
            }
        }
        if self.map_lines.is_empty() {
            self.map_lines.push(MapLine::new(vec![
                [-25.1800, -57.6200],
                [-25.2400, -57.6000],
                [-25.2700, -57.5850],
                [-25.3000, -57.6000],
                [-25.3600, -57.6200],
            ]));
        }
    }

    fn radius_km(&self) -> f64 {
        ZOOMS[self.zoom_idx].px_per_deg.recip() * VIEW_HALF_DEG * 110.574
    }

    fn spawn_fetch(&mut self) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        self.last_fetch = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let (lat, lon) = (self.center_lat, self.center_lon);
        let dist_nm = (((self.radius_km() * 1.2) / 1.852).ceil() as i32).clamp(10, 250);
        let mode = self.mode;
        thread::Builder::new()
            .name("radar-fetch".into())
            .spawn(move || {
                let msg = match mode {
                    Mode::Aircraft => fetch_adsb(lat, lon, dist_nm),
                    Mode::Ships => fetch_ships(lat, lon, dist_nm),
                };
                let _ = tx.send(msg);
            })
            .ok();
    }

    fn pan(&mut self, dx: f64, dy: f64) {
        let step_deg = (VIEW_HALF_DEG / ZOOMS[self.zoom_idx].px_per_deg) / 6.0;
        let dlat = dy * step_deg;
        let dlon = dx * step_deg;
        self.center_lat = (self.center_lat + dlat).clamp(-85.0, 85.0);
        self.center_lon = (self.center_lon + dlon).clamp(-180.0, 180.0);
    }

    fn project(&self, lat: f64, lon: f64) -> Option<(i32, i32)> {
        let scale = ZOOMS[self.zoom_idx].px_per_deg;
        if scale <= 0.0 {
            return None;
        }
        let x = 160.0 + (lon - self.center_lon) * scale;
        let y = 120.0 - (lat - self.center_lat) * scale;
        Some((x.round() as i32, y.round() as i32))
    }

    fn view_bounds(&self) -> (f64, f64, f64, f64) {
        let scale = ZOOMS[self.zoom_idx].px_per_deg;
        let half_lat = VIEW_HALF_DEG / scale + 2.0;
        let half_lon = 162.0 / scale + 2.0;
        (
            self.center_lat - half_lat,
            self.center_lat + half_lat,
            self.center_lon - half_lon,
            self.center_lon + half_lon,
        )
    }

    fn filtered_targets(&self) -> Vec<&Target> {
        let q = self.search_query.trim().to_ascii_uppercase();
        self.targets
            .iter()
            .filter(|t| t.kind == self.mode)
            .filter(|t| {
                if q.is_empty() {
                    return true;
                }
                t.callsign.to_ascii_uppercase().contains(&q)
                    || t.id.to_ascii_uppercase().contains(&q)
            })
            .collect()
    }

    fn nearest_to_center(&self) -> Option<String> {
        let mut best: Option<(i32, String)> = None;
        for t in self.filtered_targets() {
            if let Some((x, y)) = self.project(t.lat, t.lon) {
                let dx = x - 160;
                let dy = y - 120;
                let d2 = dx * dx + dy * dy;
                if best.as_ref().map(|(bd, _)| d2 < *bd).unwrap_or(true) {
                    best = Some((d2, t.id.clone()));
                }
            }
        }
        best.map(|(_, id)| id)
    }

    fn select_next_target(&mut self) {
        let ids: Vec<String> = self
            .filtered_targets()
            .iter()
            .map(|t| t.id.clone())
            .collect();
        if ids.is_empty() {
            self.locked_target = None;
            self.status = "Sin targets para seleccionar".to_string();
            return;
        }
        let next = match self.locked_target.as_deref() {
            Some(cur) => ids
                .iter()
                .position(|id| id == cur)
                .map(|i| (i + 1) % ids.len())
                .unwrap_or(0),
            None => 0,
        };
        self.locked_target = ids.get(next).cloned();
    }

    fn locked_target_ref(&self) -> Option<&Target> {
        let id = self.locked_target.as_deref()?;
        self.targets.iter().find(|t| t.id == id)
    }
}
impl ToolScreen for RadarScreen {
    fn title(&self) -> &str {
        "RADAR"
    }

    fn handle(&mut self, action: Action, _processes: &mut ProcessManager) -> Outcome {
        if let Some(input) = self.search_input.as_mut() {
            match input.handle(action) {
                CharGridAction::Submit => {
                    self.search_query = input.value.trim().to_ascii_uppercase();
                    self.search_input = None;
                    if !self.search_query.is_empty() {
                        self.locked_target = self.nearest_to_center();
                        self.status = format!("Filtro: {}", self.search_query);
                    } else {
                        self.status = "Filtro limpiado".to_string();
                    }
                }
                CharGridAction::Cancel => {
                    self.search_input = None;
                }
                CharGridAction::None => {}
            }
            return Outcome::Stay;
        }

        if self.menu_open {
            match action {
                Action::Back => {
                    self.menu_open = false;
                }
                Action::Up => {
                    if self.menu_idx == 0 {
                        self.menu_idx = MenuItem::ALL.len() - 1;
                    } else {
                        self.menu_idx -= 1;
                    }
                }
                Action::Down => {
                    self.menu_idx = (self.menu_idx + 1) % MenuItem::ALL.len();
                }
                Action::Open | Action::Start => {
                    let item = MenuItem::ALL[self.menu_idx];
                    match item {
                        MenuItem::Mode => {
                            self.mode = self.mode.toggle();
                            self.locked_target = None;
                            self.targets.clear();
                            self.status = format!("Modo: {}", self.mode.label());
                            self.menu_open = false;
                            self.spawn_fetch();
                        }
                        MenuItem::NextTarget => {
                            self.select_next_target();
                            self.menu_open = false;
                        }
                        MenuItem::Search => {
                            self.search_input = Some(CharGridInput::new(&self.search_query, 16));
                            self.menu_open = false;
                        }
                        MenuItem::CenterHome => {
                            self.center_lat = CENTER_LAT;
                            self.center_lon = CENTER_LON;
                            self.status = "Centrado en Asuncion".to_string();
                            self.menu_open = false;
                            self.spawn_fetch();
                        }
                        MenuItem::ClearTrack => {
                            self.locked_target = None;
                            self.search_query.clear();
                            self.status = "Seguimiento limpiado".to_string();
                            self.menu_open = false;
                        }
                        MenuItem::Close => {
                            self.menu_open = false;
                        }
                    }
                }
                _ => {}
            }
            return Outcome::Stay;
        }

        match action {
            Action::Back => {
                if self.locked_target.is_some() {
                    self.locked_target = None;
                    Outcome::Stay
                } else if !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.status = "Filtro limpiado".to_string();
                    Outcome::Stay
                } else {
                    Outcome::Close
                }
            }
            Action::Up => {
                self.pan(0.0, 1.0);
                Outcome::Stay
            }
            Action::Down => {
                self.pan(0.0, -1.0);
                Outcome::Stay
            }
            Action::Left => {
                self.pan(-1.0, 0.0);
                Outcome::Stay
            }
            Action::Right => {
                self.pan(1.0, 0.0);
                Outcome::Stay
            }
            Action::X => {
                // Zoom in
                if self.zoom_idx + 1 < ZOOMS.len() {
                    self.zoom_idx += 1;
                    if self.zoom_idx == 1 && (self.center_lat == 0.0 && self.center_lon == 0.0) {
                        self.center_lat = CENTER_LAT;
                        self.center_lon = CENTER_LON;
                    }
                }
                Outcome::Stay
            }
            Action::Y => {
                // Zoom out
                if self.zoom_idx > 0 {
                    self.zoom_idx -= 1;
                    if self.zoom_idx == 0 {
                        // keep current center so user can keep tracking context; do not force world origin
                    }
                }
                Outcome::Stay
            }
            Action::Select => {
                // Fix/select nearest target to center. If same target is already locked, keep lock.
                if let Some(id) = self.nearest_to_center() {
                    self.locked_target = Some(id);
                    self.status.clear();
                } else {
                    self.status = "Sin target para fijar".to_string();
                }
                Outcome::Stay
            }
            Action::Open => {
                // A confirms selection too (convenience) but does not zoom.
                if let Some(id) = self.nearest_to_center() {
                    self.locked_target = Some(id);
                    self.status.clear();
                }
                Outcome::Stay
            }
            Action::Start => {
                self.menu_open = true;
                self.menu_idx = 0;
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }

    fn sync(&mut self, _processes: &mut ProcessManager) {
        if let Some(rx) = self.rx.as_ref() {
            match rx.try_recv() {
                Ok(WorkerMsg::Targets {
                    mode,
                    targets: mut new_targets,
                }) => {
                    if mode == self.mode {
                        for nt in &mut new_targets {
                            if let Some(old) = self.targets.iter().find(|t| t.id == nt.id) {
                                nt.trail = old.trail.clone();
                                let last = nt.trail.last().copied();
                                if last != Some((nt.lat, nt.lon)) {
                                    nt.trail.push((nt.lat, nt.lon));
                                    if nt.trail.len() > TRAIL_LEN {
                                        let drop = nt.trail.len() - TRAIL_LEN;
                                        nt.trail.drain(0..drop);
                                    }
                                }
                            } else {
                                nt.trail.push((nt.lat, nt.lon));
                            }
                        }
                        self.targets = new_targets;
                        if self.status.starts_with("Iniciando")
                            || self.status.starts_with("adsb:")
                            || self.status.starts_with("ais:")
                            || self.status.starts_with("parse")
                            || self.status.starts_with("Modo:")
                        {
                            self.status.clear();
                        }
                        if self.targets.is_empty() && self.search_query.is_empty() {
                            self.status = match self.mode {
                                Mode::Aircraft => "Sin aviones en esta zona".to_string(),
                                Mode::Ships => "Sin barcos / fuente AIS no disponible".to_string(),
                            };
                        }
                    }
                    self.fetching = false;
                    self.rx = None;
                }
                Ok(WorkerMsg::Error { mode, error }) => {
                    if mode == self.mode {
                        logging::event("WARN", "radar", &error);
                        self.status = error;
                    }
                    self.fetching = false;
                    self.rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.fetching = false;
                    self.rx = None;
                }
            }
        }

        let lock_missing = self
            .locked_target
            .as_deref()
            .map(|id| !self.targets.iter().any(|t| t.id == id))
            .unwrap_or(false);
        if lock_missing {
            self.locked_target = None;
        }

        let due = self
            .last_fetch
            .map(|t| t.elapsed() >= FETCH_INTERVAL)
            .unwrap_or(true);
        if due && !self.fetching {
            self.spawn_fetch();
        }
    }

    fn draw(&mut self, canvas: &mut Canvas, _processes: &ProcessManager, _stats: &SystemStats) {
        canvas.fill_rect(
            0,
            CONTENT_TOP,
            SCREEN_WIDTH as i32,
            CONTENT_HEIGHT,
            BG_COLOR,
        );

        self.draw_map(canvas);
        self.draw_crosshair(canvas);
        self.draw_targets(canvas);
        self.draw_hud(canvas);
        self.draw_menu(canvas);
        self.draw_search(canvas);
    }

    fn close(&mut self, _processes: &mut ProcessManager) {
        self.rx = None;
        self.fetching = false;
        self.menu_open = false;
        self.search_input = None;
    }
}
impl RadarScreen {
    fn draw_map(&self, canvas: &mut Canvas) {
        let color = rgb(70, 130, 170);
        let (min_lat, max_lat, min_lon, max_lon) = self.view_bounds();
        for line in &self.map_lines {
            if line.max_lat < min_lat
                || line.min_lat > max_lat
                || line.max_lon < min_lon
                || line.min_lon > max_lon
            {
                continue;
            }
            if line.points.len() < 2 {
                continue;
            }
            let mut prev: Option<(f64, i32, i32)> = None;
            for pt in &line.points {
                let cur = self.project(pt[0], pt[1]);
                if let (Some((plon, x0, y0)), Some((x1, y1))) = (prev, cur) {
                    if (pt[1] - plon).abs() <= 180.0 && (x0, y0) != (x1, y1) {
                        draw_clipped_line(canvas, x0, y0, x1, y1, color);
                    }
                }
                if let Some((x, y)) = cur {
                    prev = Some((pt[1], x, y));
                }
            }
        }

        // Departmental divisions (Paraguay) - visible when zoomed in enough.
        if self.zoom_idx >= 2 {
            let dept_color = rgb(90, 95, 60);
            for line in &self.dept_lines {
                if line.max_lat < min_lat
                    || line.min_lat > max_lat
                    || line.max_lon < min_lon
                    || line.min_lon > max_lon
                {
                    continue;
                }
                let mut prev: Option<(f64, i32, i32)> = None;
                for pt in &line.points {
                    let cur = self.project(pt[0], pt[1]);
                    if let (Some((plon, x0, y0)), Some((x1, y1))) = (prev, cur) {
                        if (pt[1] - plon).abs() <= 180.0 && (x0, y0) != (x1, y1) {
                            draw_clipped_line(canvas, x0, y0, x1, y1, dept_color);
                        }
                    }
                    if let Some((x, y)) = cur {
                        prev = Some((pt[1], x, y));
                    }
                }
            }
        }
    }

    fn draw_crosshair(&self, canvas: &mut Canvas) {
        let c = rgb(110, 110, 110);
        canvas.line(160 - 8, 120, 160 - 2, 120, c);
        canvas.line(160 + 2, 120, 160 + 8, 120, c);
        canvas.line(160, 120 - 8, 160, 120 - 2, c);
        canvas.line(160, 120 + 2, 160, 120 + 8, c);
        canvas.set_pixel(160, 120, ACCENT_COLOR);
        if self.zoom_idx == 0 {
            if let Some((x, y)) = self.project(CENTER_LAT, CENTER_LON) {
                if (CONTENT_TOP..CONTENT_BOTTOM).contains(&y) {
                    canvas.fill_rect(x - 1, y - 1, 3, 3, ACCENT_COLOR);
                }
            }
        }
    }

    fn draw_targets(&mut self, canvas: &mut Canvas) {
        let locked = self.locked_target.clone();
        let query = self.search_query.trim().to_ascii_uppercase();
        for t in &self.targets {
            if t.kind != self.mode {
                continue;
            }
            if !query.is_empty()
                && !t.callsign.to_ascii_uppercase().contains(&query)
                && !t.id.to_ascii_uppercase().contains(&query)
            {
                continue;
            }
            let is_locked = locked.as_deref() == Some(t.id.as_str());
            if locked.is_some() && !is_locked {
                continue;
            }
            let Some((x, y)) = self.project(t.lat, t.lon) else {
                continue;
            };
            // For locked target, keep drawing marker clamped to view so it remains visible when zoomed out/panned.
            let (draw_x, draw_y, offscreen) = if is_locked {
                let cx = x.clamp(4, SCREEN_WIDTH as i32 - 4);
                let cy = y.clamp(CONTENT_TOP + 12, CONTENT_BOTTOM - 16);
                (cx, cy, cx != x || cy != y)
            } else {
                (x, y, false)
            };
            if !is_locked && !(CONTENT_TOP..CONTENT_BOTTOM).contains(&draw_y) {
                continue;
            }

            if is_locked && t.trail.len() > 1 {
                let mut prev = None;
                for p in &t.trail {
                    let cur = self.project(p.0, p.1);
                    if let (Some((x0, y0)), Some((x1, y1))) = (prev, cur) {
                        draw_clipped_line(canvas, x0, y0, x1, y1, rgb(80, 40, 20));
                    }
                    prev = cur;
                }
            }

            let color = if is_locked {
                ACCENT_COLOR
            } else if self.mode == Mode::Ships {
                rgb(90, 200, 255)
            } else {
                rgb(255, 180, 60)
            };
            draw_target_icon(canvas, draw_x, draw_y, t.track_deg.unwrap_or(0.0), color);
            if is_locked && offscreen {
                // Small direction hint when locked target is outside current viewport.
                canvas.stroke_rect(draw_x - 4, draw_y - 4, 8, 8, ACCENT_COLOR);
            }

            if !is_locked {
                self.draw_buf.clear();
                let cs = if t.callsign.is_empty() {
                    let end = t.id.len().min(5);
                    &t.id[..end]
                } else {
                    let end = t.callsign.len().min(7);
                    &t.callsign[..end]
                };
                let _ = write!(self.draw_buf, "{}", cs);
                if draw_y - 8 >= CONTENT_TOP {
                    canvas.draw_text_clipped(
                        &self.draw_buf,
                        draw_x + 5,
                        draw_y - 8,
                        70,
                        TEXT_COLOR,
                        1,
                    );
                }
                if let Some(alt) = t.alt_ft {
                    if (CONTENT_TOP..CONTENT_BOTTOM - 8).contains(&draw_y) {
                        self.draw_buf.clear();
                        let _ = write!(self.draw_buf, "{}ft", alt);
                        canvas.draw_text_clipped(
                            &self.draw_buf,
                            draw_x + 5,
                            draw_y,
                            55,
                            MUTED_COLOR,
                            1,
                        );
                    }
                } else if let Some(spd) = t.speed_kt {
                    if (CONTENT_TOP..CONTENT_BOTTOM - 8).contains(&draw_y) {
                        self.draw_buf.clear();
                        let _ = write!(self.draw_buf, "{}kt", spd);
                        canvas.draw_text_clipped(
                            &self.draw_buf,
                            draw_x + 5,
                            draw_y,
                            55,
                            MUTED_COLOR,
                            1,
                        );
                    }
                }
            }
        }
    }

    fn draw_hud(&mut self, canvas: &mut Canvas) {
        // top bar
        canvas.fill_rect(0, CONTENT_TOP, SCREEN_WIDTH as i32, 10, BG_COLOR);
        self.draw_buf.clear();
        let shown = if self.locked_target.is_some() {
            1
        } else {
            self.filtered_targets().len().min(MAX_TARGETS)
        };
        let mode = self.mode.short();
        let _ = write!(
            self.draw_buf,
            "MODO:{} Z:{} TGT:{}",
            mode, ZOOMS[self.zoom_idx].label, shown
        );
        canvas.draw_text_clipped(&self.draw_buf, 4, CONTENT_TOP + 1, 220, ACCENT_COLOR, 1);

        // mode selector always visible (right side)
        let mode_label = self.mode.label();
        let mx = SCREEN_WIDTH as i32 - (mode_label.len() as i32 * 6) - 4;
        canvas.fill_rect(
            mx - 2,
            CONTENT_TOP,
            SCREEN_WIDTH as i32 - mx + 2,
            10,
            PANEL_COLOR,
        );
        canvas.draw_text_clipped(mode_label, mx, CONTENT_TOP + 1, 80, TEXT_COLOR, 1);

        // status line
        if !self.status.is_empty()
            && self.locked_target.is_none()
            && !self.menu_open
            && self.search_input.is_none()
        {
            canvas.draw_text_clipped(&self.status, 4, CONTENT_BOTTOM - 10, 312, MUTED_COLOR, 1);
        }

        // search indicator
        if !self.search_query.is_empty() && self.search_input.is_none() {
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "BUSQ:{}", self.search_query);
            canvas.draw_text_clipped(
                &self.draw_buf,
                4,
                CONTENT_TOP + 12,
                150,
                rgb(120, 200, 120),
                1,
            );
        }

        // lock-on detail panel (kept visible while zooming/panning)
        if let Some(t) = self.locked_target_ref().cloned() {
            let cs = if t.callsign.is_empty() {
                t.id.clone()
            } else {
                t.callsign.clone()
            };
            let tipo = match t.kind {
                Mode::Aircraft => "AVION",
                Mode::Ships => "BARCO",
            };
            let alt = t
                .alt_ft
                .map(|a| format!("{}ft", a))
                .unwrap_or_else(|| "N/D".into());
            let spd_kmh = t.speed_kt.map(|s| ((s as f64) * 1.852).round() as i32);
            let spd = spd_kmh
                .map(|s| format!("{}km/h", s))
                .unwrap_or_else(|| "N/D".into());
            let trk = t
                .track_deg
                .map(|d| format!("{}deg", (d as i32)))
                .unwrap_or_else(|| "N/D".into());

            // Bottom summary bar
            canvas.fill_rect(0, CONTENT_BOTTOM - 14, SCREEN_WIDTH as i32, 14, PANEL_COLOR);
            canvas.hline(
                0,
                SCREEN_WIDTH as i32 - 1,
                CONTENT_BOTTOM - 14,
                ACCENT_COLOR,
            );
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "LOCK {}  {}  {}", cs, tipo, spd);
            canvas.draw_text_clipped(&self.draw_buf, 4, CONTENT_BOTTOM - 11, 312, TEXT_COLOR, 1);

            // Detail box (top-left) with coordinates and full data
            let bx = 4;
            let by = CONTENT_TOP + 12;
            let bw = 176;
            let bh = 54;
            canvas.fill_rect(bx, by, bw, bh, rgb(18, 18, 18));
            canvas.stroke_rect(bx, by, bw, bh, ACCENT_COLOR);
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "ID: {}", t.id);
            canvas.draw_text_clipped(&self.draw_buf, bx + 4, by + 3, bw - 8, TEXT_COLOR, 1);
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "LAT:{:.5} LON:{:.5}", t.lat, t.lon);
            canvas.draw_text_clipped(&self.draw_buf, bx + 4, by + 13, bw - 8, MUTED_COLOR, 1);
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "VEL:{}  RUMBO:{}", spd, trk);
            canvas.draw_text_clipped(&self.draw_buf, bx + 4, by + 23, bw - 8, MUTED_COLOR, 1);
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "ALT:{}  TIPO:{}", alt, tipo);
            canvas.draw_text_clipped(&self.draw_buf, bx + 4, by + 33, bw - 8, MUTED_COLOR, 1);
            self.draw_buf.clear();
            let _ = write!(self.draw_buf, "X:+ ZOOM  Y:- ZOOM  SEL:FIJAR");
            canvas.draw_text_clipped(
                &self.draw_buf,
                bx + 4,
                by + 43,
                bw - 8,
                rgb(120, 170, 120),
                1,
            );
        }
    }

    fn draw_menu(&self, canvas: &mut Canvas) {
        if !self.menu_open {
            return;
        }
        let x = 36;
        let y = CONTENT_TOP + 20;
        let w = 248;
        let item_h = 14;
        let h = (MenuItem::ALL.len() as i32) * item_h + 18;
        canvas.fill_rect(x, y, w, h, PANEL_COLOR);
        canvas.stroke_rect(x, y, w, h, ACCENT_COLOR);
        canvas.draw_text_clipped("RADAR / OPCIONES", x + 8, y + 4, w - 16, ACCENT_COLOR, 1);
        for (i, item) in MenuItem::ALL.iter().enumerate() {
            let iy = y + 14 + (i as i32) * item_h;
            let selected = i == self.menu_idx;
            if selected {
                canvas.fill_rect(x + 4, iy - 1, w - 8, item_h - 1, rgb(50, 50, 50));
            }
            let mut label = String::new();
            let _ = write!(label, "{}", item.label());
            if matches!(item, MenuItem::Mode) {
                label.clear();
                let _ = write!(label, "MODO: {}", self.mode.label());
            }
            if selected {
                canvas.draw_text_clipped(">", x + 8, iy, 10, ACCENT_COLOR, 1);
            }
            canvas.draw_text_clipped(
                &label,
                x + 18,
                iy,
                w - 26,
                if selected { TEXT_COLOR } else { MUTED_COLOR },
                1,
            );
        }
    }

    fn draw_search(&self, canvas: &mut Canvas) {
        let Some(input) = self.search_input.as_ref() else {
            return;
        };
        input.draw(
            canvas,
            "BUSCAR MATRICULA / CALLSIGN",
            "A:sel START:buscar B:borrar",
        );
    }
}

fn clipped_set_pixel(canvas: &mut Canvas, x: i32, y: i32, color: Color) {
    if (CONTENT_TOP..CONTENT_BOTTOM).contains(&y) {
        canvas.set_pixel(x, y, color);
    }
}

fn draw_clipped_line(canvas: &mut Canvas, x0: i32, y0: i32, x1: i32, y1: i32, color: Color) {
    let max_x = SCREEN_WIDTH as i32 - 1;
    let min_y = CONTENT_TOP;
    let max_y = CONTENT_BOTTOM - 1;
    let mut codes = [
        out_code(x0, y0, max_x, min_y, max_y),
        out_code(x1, y1, max_x, min_y, max_y),
    ];
    let (mut x0, mut y0, mut x1, mut y1) = (x0, y0, x1, y1);
    loop {
        if codes[0] == 0 && codes[1] == 0 {
            break;
        }
        if codes[0] & codes[1] != 0 {
            return;
        }
        let code = if codes[0] != 0 { codes[0] } else { codes[1] };
        let (x, y) = if code & 8 != 0 {
            (
                x0 as f64 + (x1 - x0) as f64 * (min_y - y0) as f64 / (y1 - y0) as f64,
                min_y as f64,
            )
        } else if code & 4 != 0 {
            (
                x0 as f64 + (x1 - x0) as f64 * (max_y - y0) as f64 / (y1 - y0) as f64,
                max_y as f64,
            )
        } else if code & 2 != 0 {
            (
                max_x as f64,
                y0 as f64 + (y1 - y0) as f64 * (max_x - x0) as f64 / (x1 - x0) as f64,
            )
        } else {
            (
                0.0,
                y0 as f64 + (y1 - y0) as f64 * (0 - x0) as f64 / (x1 - x0) as f64,
            )
        };
        let x = x.round() as i32;
        let y = y.round() as i32;
        if code == codes[0] {
            x0 = x;
            y0 = y;
            codes[0] = out_code(x0, y0, max_x, min_y, max_y);
        } else {
            x1 = x;
            y1 = y;
            codes[1] = out_code(x1, y1, max_x, min_y, max_y);
        }
    }
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        clipped_set_pixel(canvas, x0, y0, color);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

fn out_code(x: i32, y: i32, max_x: i32, min_y: i32, max_y: i32) -> u8 {
    let mut code = 0u8;
    if x < 0 {
        code |= 1;
    } else if x > max_x {
        code |= 2;
    }
    if y < min_y {
        code |= 8;
    } else if y > max_y {
        code |= 4;
    }
    code
}

fn draw_target_icon(canvas: &mut Canvas, x: i32, y: i32, track_deg: f32, color: Color) {
    let rad = (track_deg as f64) * PI / 180.0;
    let (s, c) = rad.sin_cos();
    let rot = |dx: f64, dy: f64| -> (i32, i32) {
        let rx = dx * c - dy * s;
        let ry = dx * s + dy * c;
        (x + rx.round() as i32, y - ry.round() as i32)
    };
    let tip = rot(0.0, 5.0);
    let left = rot(-3.0, -3.0);
    let right = rot(3.0, -3.0);
    draw_clipped_line(canvas, tip.0, tip.1, left.0, left.1, color);
    draw_clipped_line(canvas, left.0, left.1, right.0, right.1, color);
    draw_clipped_line(canvas, right.0, right.1, tip.0, tip.1, color);
}

fn fetch_adsb(lat: f64, lon: f64, dist_nm: i32) -> WorkerMsg {
    let urls = [
        format!("https://adsb.lol/v2/lat/{lat:.4}/lon/{lon:.4}/dist/{dist_nm}"),
        format!("https://opendata.adsb.fi/api/v2/lat/{lat:.4}/lon/{lon:.4}/dist/{dist_nm}"),
    ];
    let mut last_error = String::from("adsb: sin respuesta");
    let mut empty_result: Option<Vec<Target>> = None;
    for url in &urls {
        match fetch_url(url) {
            Ok(body) => match parse_adsb(&body) {
                Ok(targets) if targets.is_empty() => {
                    empty_result.get_or_insert(targets);
                }
                Ok(targets) => {
                    return WorkerMsg::Targets {
                        mode: Mode::Aircraft,
                        targets,
                    }
                }
                Err(e) => last_error = format!("parse: {e}"),
            },
            Err(e) => last_error = e,
        }
    }
    match empty_result {
        Some(targets) => WorkerMsg::Targets {
            mode: Mode::Aircraft,
            targets,
        },
        None => WorkerMsg::Error {
            mode: Mode::Aircraft,
            error: last_error,
        },
    }
}

fn fetch_ships(lat: f64, lon: f64, dist_nm: i32) -> WorkerMsg {
    // Open Waters AIS snapshot (GeoJSON). Anonymous access allows bbox <= 100 sq deg.
    let delta = ((dist_nm as f64) / 60.0).max(0.1);
    let lamin = (lat - delta).clamp(-85.0, 85.0);
    let lamax = (lat + delta).clamp(-85.0, 85.0);
    let lomin = (lon - delta).clamp(-180.0, 180.0);
    let lomax = (lon + delta).clamp(-180.0, 180.0);
    let url = format!(
        "https://ais.openwaters.io/v1/vessels?bbox={lamin:.4},{lomin:.4},{lamax:.4},{lomax:.4}&max_age=30m"
    );
    match fetch_url(&url) {
        Ok(body) => match parse_openwaters_vessels(&body) {
            Ok(targets) => WorkerMsg::Targets {
                mode: Mode::Ships,
                targets,
            },
            Err(e) => WorkerMsg::Error {
                mode: Mode::Ships,
                error: format!("ais: {e}"),
            },
        },
        Err(e) => WorkerMsg::Error {
            mode: Mode::Ships,
            error: format!("ais: {e}"),
        },
    }
}

fn fetch_url(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args([
            "-sS",
            "-m",
            FETCH_TIMEOUT_SECS,
            "-A",
            "HunterZero/0.2 (https://github.com/openwatersio; local-radar)",
            "-H",
            "Accept: application/json",
            url,
        ])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "http: {}",
            err.trim().chars().take(60).collect::<String>()
        ));
    }
    let body = String::from_utf8_lossy(&out.stdout);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("http: respuesta vacia".to_string());
    }
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return Err(format!(
            "http: {}",
            trimmed.chars().take(60).collect::<String>()
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_adsb(body: &str) -> Result<Vec<Target>, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let ac = v
        .get("ac")
        .or_else(|| v.get("aircraft"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let mut targets = Vec::new();
    for item in ac.iter().take(MAX_TARGETS) {
        let lat = item.get("lat").and_then(|x| x.as_f64());
        let lon = item.get("lon").and_then(|x| x.as_f64());
        let (lat, lon) = match (lat, lon) {
            (Some(a), Some(o)) => (a, o),
            _ => continue,
        };
        let hex = item
            .get("hex")
            .and_then(|x| x.as_str())
            .unwrap_or("?")
            .to_string();
        let flight = item
            .get("flight")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let alt_ft = parse_alt(item.get("alt_baro"));
        let gs = item
            .get("gs")
            .and_then(|x| x.as_f64())
            .map(|v| v.round() as i32);
        let track = item.get("track").and_then(|x| x.as_f64()).map(|v| v as f32);
        targets.push(Target {
            id: hex,
            kind: Mode::Aircraft,
            callsign: flight,
            lat,
            lon,
            alt_ft,
            speed_kt: gs,
            track_deg: track,
            trail: Vec::new(),
        });
    }
    Ok(targets)
}

fn parse_openwaters_vessels(body: &str) -> Result<Vec<Target>, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let features = v
        .get("features")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let mut targets = Vec::new();
    for item in features.iter().take(MAX_TARGETS) {
        let props = item.get("properties").cloned().unwrap_or(Value::Null);
        let (lon, lat) = match item
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(|c| c.as_array())
        {
            Some(coords) => {
                let lon = coords.first().and_then(|x| x.as_f64());
                let lat = coords.get(1).and_then(|x| x.as_f64());
                match (lat, lon) {
                    (Some(a), Some(o)) => (a, o),
                    _ => continue,
                }
            }
            None => continue,
        };
        let mmsi = props
            .get("mmsi")
            .map(|x| x.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        let name = props
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let id = if !mmsi.is_empty() {
            mmsi.clone()
        } else if !name.is_empty() {
            name.clone()
        } else {
            continue;
        };
        let callsign = if !name.is_empty() { name } else { mmsi };
        let sog = props
            .get("sog")
            .and_then(|x| x.as_f64())
            .map(|v| v.round() as i32);
        let cog = props
            .get("cog")
            .and_then(|x| x.as_f64())
            .or_else(|| props.get("heading").and_then(|x| x.as_f64()))
            .map(|v| v as f32);
        targets.push(Target {
            id,
            kind: Mode::Ships,
            callsign,
            lat,
            lon,
            alt_ft: None,
            speed_kt: sog,
            track_deg: cog,
            trail: Vec::new(),
        });
    }
    Ok(targets)
}

fn parse_alt(v: Option<&Value>) -> Option<i32> {
    let v = v?;
    if let Some(n) = v.as_i64() {
        return Some(n as i32);
    }
    if let Some(n) = v.as_f64() {
        return Some(n.round() as i32);
    }
    if let Some(s) = v.as_str() {
        if s.eq_ignore_ascii_case("ground") {
            return Some(0);
        }
        return s.parse::<i32>().ok();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_adsb_sample() {
        let body = r#"{"ac":[{"hex":"abc123","flight":"TEST01 ","lat":-25.2,"lon":-57.5,"alt_baro":35000,"gs":450.2,"track":180.0}]}"#;
        let t = parse_adsb(body).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].callsign, "TEST01");
        assert_eq!(t[0].alt_ft, Some(35000));
    }

    #[test]
    fn parse_adsb_fi_sample() {
        let body = r#"{"now":1,"aircraft":[{"hex":"abc124","flight":"TEST02 ","lat":-25.2,"lon":-57.5,"alt_baro":10000,"gs":200.0,"track":90.0}]}"#;
        let t = parse_adsb(body).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].callsign, "TEST02");
        assert_eq!(t[0].alt_ft, Some(10000));
    }

    #[test]
    fn search_input_normalizes() {
        let input = CharGridInput::new(" zP  ", 16);
        assert_eq!(input.value.trim().to_ascii_uppercase(), "ZP");
    }

    #[test]
    fn parse_openwaters_vessels_sample() {
        let body = r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[-57.6,-25.2]},"properties":{"mmsi":123456789,"name":"TEST SHIP","sog":10.2,"cog":90.0}}]}"#;
        let t = parse_openwaters_vessels(body).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].callsign, "TEST SHIP");
        assert_eq!(t[0].speed_kt, Some(10));
    }
}
