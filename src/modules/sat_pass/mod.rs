//! Módulo `sat_pass`: Monitor y Radar Celeste de Satélites.
//!
//! Muestra un skyplot (radar celestial) con el arco de trayectoria del
//! satélite seleccionado, telemetría del pase (AOS/LOS, elevación máxima,
//! frecuencia de bajada) y sincronización opcional de TLEs desde CelesTrak.

use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::core::input::Action;
use crate::core::logging;
use crate::core::process_manager::ProcessManager;
use crate::core::system_stats::SystemStats;
use crate::core::ui::{draw_help, help_capacity, HelpSection, ScrollState};
use crate::gfx::Canvas;
use crate::theme::*;

use super::{Outcome, ToolScreen};

use self::orbit::{Observer, Satellite, SatellitePass, OBSERVER_LAT, OBSERVER_LON};
use self::tle::Tle;

mod orbit;
mod tle;

const TLE_CACHE_PATH: &str = "state/tle/satellites.tle";

static HELP: &[HelpSection] = &[
    HelpSection {
        heading: "SAT PASS",
        paragraphs: &[
            "Mapa mundial: muestra la órbita/posición actual del satélite seleccionado.",
            "Los TLEs se cargan desde state/tle/satellites.tle o fallback embebido.",
            "START descarga TLEs frescos desde CelesTrak en segundo plano.",
        ],
    },
    HelpSection {
        heading: "CONTROLES",
        paragraphs: &[
            "Up/Down: cambiar satélite. Left/Right: simular tiempo (-5/+5 min).",
            "A: saltar al inicio del próximo pase visible. START: sincronizar TLEs.",
            "B: volver al menú.",
        ],
    },
];

#[derive(Deserialize)]
struct MapFile {
    polylines: Vec<Vec<[f64; 2]>>,
}

struct MapLine {
    points: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Menu,
    Skyplot,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimMode {
    Real,
    Offset(i64), // segundos de desplazamiento desde el tiempo real
}

struct TleSyncMsg {
    result: Result<Vec<Tle>, String>,
}

pub struct SatPassScreen {
    phase: Phase,
    satellites: Vec<Satellite>,
    selected: usize,
    observer: Observer,
    sim_mode: SimMode,
    help_scroll: ScrollState,
    last_pass: Option<SatellitePass>,
    last_pass_computed_at: Instant,
    rx: Option<mpsc::Receiver<TleSyncMsg>>,
    syncing: bool,
    sync_error: Option<String>,
    map_lines: Vec<MapLine>,
}

impl SatPassScreen {
    pub fn new(root: &Path) -> Self {
        let observer = Observer::default();
        let satellites = Self::load_satellites();
        let mut screen = Self {
            phase: Phase::Menu,
            satellites,
            selected: 0,
            observer,
            sim_mode: SimMode::Real,
            help_scroll: ScrollState::new(help_capacity()),
            last_pass: None,
            // Permite que el primer cálculo se ejecute de inmediato.
            last_pass_computed_at: Instant::now() - Duration::from_secs(10),
            rx: None,
            syncing: false,
            sync_error: None,
            map_lines: Vec::new(),
        };
        screen.load_map(root);
        screen
    }

    fn load_map(&mut self, root: &Path) {
        for file in ["world.json", "rio_paraguay.json"] {
            let path = root.join("assets").join("map").join(file);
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
                    .map(|points| MapLine { points }),
            );
        }
    }

    fn load_satellites() -> Vec<Satellite> {
        // 1. Intenta caché local.
        if let Ok(tles) = Tle::load_cache(Path::new(TLE_CACHE_PATH)) {
            return Self::build_satellites(tles);
        }
        // 2. Fallback embebido.
        let tles = Tle::embedded();
        Self::build_satellites(tles)
    }

    fn build_satellites(tles: Vec<Tle>) -> Vec<Satellite> {
        let mut sats = Vec::new();
        for tle in tles {
            match Satellite::new(tle.clone()) {
                Ok(sat) => sats.push(sat),
                Err(e) => {
                    logging::event(
                        "WARN",
                        "sat_pass",
                        &format!("No se pudo crear propagador para {}: {}", tle.name, e),
                    );
                }
            }
        }
        sats
    }

    fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn seconds_since_epoch(&self) -> f64 {
        let base = Self::now_unix() as f64;
        match self.sim_mode {
            SimMode::Real => base,
            SimMode::Offset(offset) => base + offset as f64,
        }
    }

    fn selected_satellite(&mut self) -> Option<&mut Satellite> {
        self.satellites.get_mut(self.selected)
    }

    fn compute_pass(&mut self) {
        if self.satellites.is_empty() {
            return;
        }
        self.last_pass_computed_at = Instant::now();

        let start_unix = Self::now_unix();
        let observer = self.observer;
        if let Some(sat) = self.selected_satellite() {
            match sat.next_pass(&observer, start_unix) {
                Ok(pass) => self.last_pass = pass,
                Err(e) => {
                    logging::event("WARN", "sat_pass", &format!("Cálculo de pase: {e}"));
                    self.last_pass = None;
                }
            }
        }
    }

    fn start_tle_sync(&mut self) {
        if self.syncing {
            return;
        }
        self.syncing = true;
        self.sync_error = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let observer = self.observer;
        thread::Builder::new()
            .name("sat-tle-sync".to_string())
            .spawn(move || {
                let result =
                    Tle::sync_from_celestrak().map(|tles| filter_satellites(tles, &observer));
                let _ = tx.send(TleSyncMsg { result });
            })
            .ok();
    }

    fn apply_sync_result(&mut self, msg: TleSyncMsg) {
        self.syncing = false;
        match msg.result {
            Ok(tles) => {
                let count = tles.len();
                if let Err(e) = Tle::save_cache(Path::new(TLE_CACHE_PATH), &tles) {
                    logging::event(
                        "WARN",
                        "sat_pass",
                        &format!("No se pudo guardar caché TLE: {e}"),
                    );
                }
                self.satellites = Self::build_satellites(tles);
                if self.satellites.is_empty() {
                    self.satellites = Self::load_satellites();
                }
                self.selected = self.selected.min(self.satellites.len().saturating_sub(1));
                self.last_pass = None;
                self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                logging::event(
                    "INFO",
                    "sat_pass",
                    &format!("TLEs sincronizados: {count} satélites"),
                );
            }
            Err(e) => {
                logging::event("WARN", "sat_pass", &format!("Sync TLE: {e}"));
                self.sync_error = Some(e);
            }
        }
    }
}

impl ToolScreen for SatPassScreen {
    fn title(&self) -> &str {
        "SAT PASS"
    }

    fn handle(&mut self, action: Action, _processes: &mut ProcessManager) -> Outcome {
        if self.syncing {
            match action {
                Action::Back => {
                    self.syncing = false;
                    self.rx = None;
                    return Outcome::Stay;
                }
                _ => return Outcome::Stay,
            }
        }

        match self.phase {
            Phase::Menu => match action {
                Action::Up => {
                    if !self.satellites.is_empty() {
                        self.selected =
                            (self.selected + self.satellites.len() - 1) % self.satellites.len();
                    }
                    Outcome::Stay
                }
                Action::Down => {
                    if !self.satellites.is_empty() {
                        self.selected = (self.selected + 1) % self.satellites.len();
                    }
                    Outcome::Stay
                }
                Action::Open => {
                    self.phase = Phase::Skyplot;
                    self.last_pass = None;
                    self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                    self.compute_pass();
                    Outcome::Stay
                }
                Action::Start => {
                    self.start_tle_sync();
                    Outcome::Stay
                }
                Action::Back => Outcome::Close,
                _ => Outcome::Stay,
            },
            Phase::Skyplot => match action {
                Action::Up => {
                    if !self.satellites.is_empty() {
                        self.selected =
                            (self.selected + self.satellites.len() - 1) % self.satellites.len();
                        self.last_pass = None;
                        self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                    }
                    Outcome::Stay
                }
                Action::Down => {
                    if !self.satellites.is_empty() {
                        self.selected = (self.selected + 1) % self.satellites.len();
                        self.last_pass = None;
                        self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                    }
                    Outcome::Stay
                }
                Action::Left => {
                    match self.sim_mode {
                        SimMode::Real => self.sim_mode = SimMode::Offset(-300),
                        SimMode::Offset(offset) => self.sim_mode = SimMode::Offset(offset - 300),
                    }
                    self.last_pass = None;
                    self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                    Outcome::Stay
                }
                Action::Right => {
                    match self.sim_mode {
                        SimMode::Real => self.sim_mode = SimMode::Offset(300),
                        SimMode::Offset(offset) => self.sim_mode = SimMode::Offset(offset + 300),
                    }
                    self.last_pass = None;
                    self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                    Outcome::Stay
                }
                Action::Open => {
                    if let Some(pass) = &self.last_pass {
                        let offset = pass.aos_unix - Self::now_unix();
                        self.sim_mode = SimMode::Offset(offset);
                    } else {
                        self.sim_mode = SimMode::Real;
                    }
                    self.last_pass = None;
                    self.last_pass_computed_at = Instant::now() - Duration::from_secs(10);
                    Outcome::Stay
                }
                Action::Start => {
                    self.start_tle_sync();
                    Outcome::Stay
                }
                Action::Back => {
                    self.phase = Phase::Menu;
                    self.sim_mode = SimMode::Real;
                    Outcome::Stay
                }
                _ => Outcome::Stay,
            },
            Phase::Help => match action {
                Action::Up => {
                    self.help_scroll.move_by(-1);
                    Outcome::Stay
                }
                Action::Down => {
                    self.help_scroll.move_by(1);
                    Outcome::Stay
                }
                Action::Open | Action::Start | Action::Back => {
                    self.phase = Phase::Skyplot;
                    Outcome::Stay
                }
                _ => Outcome::Stay,
            },
        }
    }

    fn sync(&mut self, _processes: &mut ProcessManager) {
        if let Some(rx) = self.rx.as_ref() {
            match rx.try_recv() {
                Ok(msg) => {
                    self.apply_sync_result(msg);
                    self.rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.syncing = false;
                    self.sync_error =
                        Some("Sync interrumpido (sin respuesta del hilo)".to_string());
                    self.rx = None;
                    logging::event("WARN", "sat_pass", "Hilo de sync TLE terminó sin resultado");
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.phase == Phase::Skyplot
            && !self.syncing
            && self.last_pass.is_none()
            && !self.satellites.is_empty()
            && self.last_pass_computed_at.elapsed() >= Duration::from_secs(2)
        {
            self.compute_pass();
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

        if self.phase == Phase::Help {
            draw_help(canvas, HELP, &mut self.help_scroll);
            return;
        }

        if self.syncing {
            canvas.draw_text_clipped("Sincronizando TLEs...", 16, 60, 288, ACCENT_COLOR, 1);
            if let Some(ref err) = self.sync_error {
                canvas.draw_text_clipped(err, 16, 80, 288, ERROR_COLOR, 1);
            }
            canvas.draw_text_clipped("B: cancelar", 16, 194, 288, MUTED_COLOR, 1);
            return;
        }

        if self.satellites.is_empty() {
            canvas.draw_text_clipped(
                "Sin TLEs disponibles. START: sincronizar.",
                16,
                60,
                288,
                MUTED_COLOR,
                1,
            );
            if let Some(ref err) = self.sync_error {
                canvas.draw_text_clipped(err, 16, 80, 288, ERROR_COLOR, 1);
            }
            return;
        }

        if self.phase == Phase::Menu {
            self.draw_menu(canvas);
            return;
        }

        self.draw_world_map(canvas);
    }

    fn close(&mut self, _processes: &mut ProcessManager) {
        // No hay procesos hijos que limpiar; el hilo de sync es detach.
    }
}

impl SatPassScreen {
    fn draw_menu(&self, canvas: &mut Canvas) {
        canvas.draw_text_clipped("SATELITES", 8, CONTENT_TOP + 2, 304, ACCENT_COLOR, 1);
        let list_top = CONTENT_TOP + 16;
        let line_h = 14i32;
        let footer_y = CONTENT_BOTTOM - 26;
        let max_lines = ((footer_y - list_top) / line_h).max(1) as usize;
        let total = self.satellites.len();
        let start = if total <= max_lines {
            0
        } else {
            let half = max_lines / 2;
            let mut s = self.selected.saturating_sub(half);
            if s + max_lines > total {
                s = total.saturating_sub(max_lines);
            }
            s
        };

        let mut y = list_top;
        for (i, sat) in self
            .satellites
            .iter()
            .enumerate()
            .skip(start)
            .take(max_lines)
        {
            let selected = i == self.selected;
            let color = if selected { ACCENT_COLOR } else { TEXT_COLOR };
            let prefix = if selected { ">" } else { " " };
            let line = format!("{prefix} {}", sat.tle.name);
            canvas.draw_text_clipped(&line, 8, y, 304, color, 1);
            y += line_h;
        }

        if total > max_lines {
            let info = format!("{}/{}", self.selected + 1, total);
            canvas.draw_text_clipped(&info, 260, CONTENT_TOP + 2, 56, MUTED_COLOR, 1);
        }
        if let Some(ref err) = self.sync_error {
            canvas.draw_text_clipped(err, 8, footer_y - 12, 304, ERROR_COLOR, 1);
        }
        canvas.draw_text_clipped("Up/Dn elegir  A ver mapa", 8, footer_y, 304, MUTED_COLOR, 1);
        canvas.draw_text_clipped(
            "START sync TLE  B salir",
            8,
            footer_y + 12,
            304,
            MUTED_COLOR,
            1,
        );
    }

    fn draw_world_map(&mut self, canvas: &mut Canvas) {
        let map_x = 2i32;
        let map_y = CONTENT_TOP + 1;
        let map_w = 316i32;
        let map_h = (CONTENT_BOTTOM - CONTENT_TOP - 46).clamp(80, 140);

        // Fondo y marco del mapa.
        canvas.fill_rect(map_x, map_y, map_w, map_h, BG_COLOR);
        canvas.stroke_rect(map_x, map_y, map_w, map_h, GRID_COLOR);

        // Grilla.
        for lat in [-60, -30, 0, 30, 60] {
            let (_x, y) = project_latlon(lat as f64, 0.0, map_x, map_y, map_w, map_h);
            canvas.line(map_x, y, map_x + map_w - 1, y, GRID_COLOR);
        }
        for lon in [-120, -60, 0, 60, 120] {
            let (x, _y) = project_latlon(0.0, lon as f64, map_x, map_y, map_w, map_h);
            canvas.line(x, map_y, x, map_y + map_h - 1, GRID_COLOR);
        }

        // Costa/continentes (mapa mundial estilo radar).
        let map_color = Color::new(70, 130, 170);
        for line in &self.map_lines {
            if line.points.len() < 2 {
                continue;
            }
            let mut prev: Option<(f64, i32, i32)> = None;
            for pt in &line.points {
                let lat = pt[0];
                let lon = pt[1];
                let (x, y) = project_latlon(lat, lon, map_x, map_y, map_w, map_h);
                if let Some((plon, px, py)) = prev {
                    if (lon - plon).abs() <= 180.0 {
                        canvas.line(px, py, x, y, map_color);
                    }
                }
                prev = Some((lon, x, y));
            }
        }

        // Posición del observador.
        let (ox, oy) = project_latlon(OBSERVER_LAT, OBSERVER_LON, map_x, map_y, map_w, map_h);
        canvas.fill_rect(ox - 1, oy - 1, 3, 3, SUCCESS_COLOR);

        let observer = self.observer;
        let seconds = self.seconds_since_epoch();
        let selected_name = self
            .satellites
            .get(self.selected)
            .map(|s| s.tle.name.clone())
            .unwrap_or_else(|| "-".to_string());
        let mut current_latlon: Option<(f64, f64)> = None;
        let mut current_visible = false;

        // Track de órbita (-90 min a +90 min) y posición actual.
        if let Some(sat) = self.satellites.get_mut(self.selected) {
            let mut prev: Option<(i32, i32)> = None;
            let mut t = -90i32;
            while t <= 90 {
                let ts = seconds + (t as f64) * 60.0;
                if let Ok(state) = sat.state_at(&observer, ts) {
                    let (px, py) =
                        project_latlon(state.lat_deg, state.lon_deg, map_x, map_y, map_w, map_h);
                    if t == 0 {
                        current_latlon = Some((state.lat_deg, state.lon_deg));
                        current_visible = state.visible;
                    } else {
                        // Evitar línea larga al cruzar antimeridiano.
                        if let Some((ppx, ppy)) = prev {
                            if (ppx - px).abs() < map_w / 2 {
                                canvas.line(ppx, ppy, px, py, MUTED_COLOR);
                            }
                        }
                        canvas.set_pixel(px, py, MUTED_COLOR);
                    }
                    prev = Some((px, py));
                }
                t += 5;
            }

            if let Some((lat, lon)) = current_latlon {
                let (px, py) = project_latlon(lat, lon, map_x, map_y, map_w, map_h);
                let color = if current_visible {
                    ACCENT_COLOR
                } else {
                    TEXT_COLOR
                };
                canvas.fill_rect(px - 2, py - 2, 5, 5, color);
                canvas.draw_text_clipped(&selected_name, px + 4, py - 4, 100, color, 1);
                // Línea de rango visual aproximada (solo indicador local).
                canvas.line(ox, oy, px, py, GRID_COLOR);
            }
        }

        // Panel de info inferior.
        let info_y = map_y + map_h + 4;
        canvas.draw_text_clipped(
            &format!("SAT: {}", selected_name),
            4,
            info_y,
            180,
            ACCENT_COLOR,
            1,
        );

        if let Some((lat, lon)) = current_latlon {
            canvas.draw_text_clipped(
                &format!("LAT:{:>6.1} LON:{:>7.1}", lat, lon),
                4,
                info_y + 12,
                180,
                TEXT_COLOR,
                1,
            );
            canvas.draw_text_clipped(
                if current_visible {
                    "VISIBLE"
                } else {
                    "NO VISIBLE"
                },
                4,
                info_y + 24,
                100,
                if current_visible {
                    SUCCESS_COLOR
                } else {
                    MUTED_COLOR
                },
                1,
            );
        } else {
            canvas.draw_text_clipped("Sin posicion", 4, info_y + 12, 180, MUTED_COLOR, 1);
        }

        let pass_x = 168i32;
        if let Some(pass) = &self.last_pass {
            canvas.draw_text_clipped("PROX PASE", pass_x, info_y, 148, ACCENT_COLOR, 1);
            canvas.draw_text_clipped(
                &format!(
                    "AOS {} LOS {}",
                    format_unix_time(pass.aos_unix),
                    format_unix_time(pass.los_unix)
                ),
                pass_x,
                info_y + 12,
                148,
                TEXT_COLOR,
                1,
            );
            canvas.draw_text_clipped(
                &format!("MAX {:.0}°  {:.3}MHz", pass.max_el_deg, pass.downlink_mhz),
                pass_x,
                info_y + 24,
                148,
                MUTED_COLOR,
                1,
            );
        } else {
            canvas.draw_text_clipped("PROX PASE", pass_x, info_y, 148, ACCENT_COLOR, 1);
            canvas.draw_text_clipped(
                "Sin pase visible (7d)",
                pass_x,
                info_y + 12,
                148,
                MUTED_COLOR,
                1,
            );
        }

        match self.sim_mode {
            SimMode::Real => {
                canvas.draw_text_clipped("TIEMPO REAL", pass_x, info_y + 36, 148, MUTED_COLOR, 1);
            }
            SimMode::Offset(secs) => {
                canvas.draw_text_clipped(
                    &format!("SIM {:+} min", secs / 60),
                    pass_x,
                    info_y + 36,
                    148,
                    ACCENT_COLOR,
                    1,
                );
            }
        }

        let hint_y = (CONTENT_BOTTOM - 10).min(map_y + map_h + 38);
        canvas.draw_text_clipped(
            "Up/Dn sat Lf/Rg tiempo A AOS START sync B menu",
            4,
            hint_y,
            312,
            MUTED_COLOR,
            1,
        );
    }
}

/// Formatea un timestamp Unix como HH:MM.
fn format_unix_time(unix: i64) -> String {
    let total_min = unix / 60;
    let hh = (total_min % 1440) / 60;
    let mm = total_min % 60;
    format!("{hh:02}:{mm:02}")
}

fn project_latlon(lat: f64, lon: f64, x0: i32, y0: i32, w: i32, h: i32) -> (i32, i32) {
    let lon = lon.clamp(-180.0, 180.0);
    let lat = lat.clamp(-90.0, 90.0);
    let x = x0 + ((lon + 180.0) / 360.0 * (w - 1) as f64) as i32;
    let y = y0 + ((90.0 - lat) / 180.0 * (h - 1) as f64) as i32;
    (x, y)
}

fn filter_satellites(tles: Vec<Tle>, observer: &Observer) -> Vec<Tle> {
    let mut keep: Vec<Tle> = Vec::new();
    let mut starlink: Vec<(f64, Tle)> = Vec::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    for tle in tles {
        let name_up = tle.name.to_ascii_uppercase();
        if name_up.contains("STARLINK") {
            if let Ok(sat) = Satellite::new(tle.clone()) {
                if let Ok(state) = sat.state_at(observer, now) {
                    // Menor score = mejor (más alto sobre el horizonte ahora).
                    starlink.push((-state.coords.el_deg, tle));
                }
            }
        } else {
            keep.push(tle);
        }
    }
    starlink.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    const MAX_STARLINK: usize = 15;
    keep.extend(starlink.into_iter().take(MAX_STARLINK).map(|(_, tle)| tle));
    keep
}
