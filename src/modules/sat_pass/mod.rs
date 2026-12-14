//! Módulo `sat_pass`: Monitor y Radar Celeste de Satélites.
//!
//! Muestra un skyplot (radar celestial) con el arco de trayectoria del
//! satélite seleccionado, telemetría del pase (AOS/LOS, elevación máxima,
//! frecuencia de bajada) y sincronización opcional de TLEs desde CelesTrak.

use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core::input::Action;
use crate::core::logging;
use crate::core::process_manager::ProcessManager;
use crate::core::system_stats::SystemStats;
use crate::core::ui::{draw_help, help_capacity, HelpSection, ScrollState};
use crate::gfx::Canvas;
use crate::theme::*;

use super::{Outcome, ToolScreen};

use self::orbit::{Observer, Satellite, SatellitePass};
use self::tle::Tle;

mod orbit;
mod tle;

const TLE_CACHE_PATH: &str = "state/tle/satellites.tle";

static HELP: &[HelpSection] = &[
    HelpSection {
        heading: "SAT PASS",
        paragraphs: &[
            "Radar celestial: sigue el próximo pase de ISS, NOAA y otros satélites.",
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
}

impl SatPassScreen {
    pub fn new() -> Self {
        let observer = Observer::default();
        let satellites = Self::load_satellites();

        Self {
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
        thread::Builder::new()
            .name("sat-tle-sync".to_string())
            .spawn(move || {
                let result = Tle::sync_from_celestrak();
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

impl Default for SatPassScreen {
    fn default() -> Self {
        Self::new()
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
        // Extraer el mensaje propiedad antes de tomar &mut self, para evitar
        // mantener &self.rx prestado mientras se muta apply_sync_result / self.rx.
        let msg = self.rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(msg) = msg {
            self.apply_sync_result(msg);
            self.rx = None;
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
            return;
        }

        if self.phase == Phase::Menu {
            self.draw_menu(canvas);
            return;
        }

        // draw_skyplot y draw_telemetry solo leen; los llamamos en secuencia.
        // draw_skyplot necesita &mut para state_at; draw_telemetry usa last_pass (solo lectura).
        // Para evitar préstamo múltiple, dibujamos skyplot primero (usa &mut),
        // luego telemetría (usa &self sobre last_pass).
        self.draw_skyplot(canvas);
        self.draw_telemetry(canvas);
    }

    fn close(&mut self, _processes: &mut ProcessManager) {
        // No hay procesos hijos que limpiar; el hilo de sync es detach.
    }
}

impl SatPassScreen {
    fn draw_menu(&self, canvas: &mut Canvas) {
        canvas.draw_text_clipped("SATÉLITES DISPONIBLES", 16, 40, 288, ACCENT_COLOR, 1);
        let mut y = 60;
        for (i, sat) in self.satellites.iter().enumerate() {
            let selected = i == self.selected;
            let color = if selected { ACCENT_COLOR } else { TEXT_COLOR };
            let prefix = if selected { "> " } else { "  " };
            let line = format!("{}{}", prefix, sat.tle.name);
            canvas.draw_text_clipped(&line, 16, y, 288, color, 1);
            y += 18;
        }
        canvas.draw_text_clipped(
            "Up/Down: elegir  A: ver cielo",
            16,
            194,
            288,
            MUTED_COLOR,
            1,
        );
        canvas.draw_text_clipped(
            "START: sincronizar TLEs  B: salir",
            16,
            210,
            288,
            MUTED_COLOR,
            1,
        );
    }

    fn draw_skyplot(&mut self, canvas: &mut Canvas) {
        // Panel izquierdo: skyplot ~170×170 px, centrado en (95, 115).
        let cx = 95i32;
        let cy = 115i32;
        let horizon_r = 70i32; // 0° elevación (horizonte)
        let r30 = 45i32; // 30° elevación
        let r60 = 20i32; // 60° elevación

        // Círculos concéntricos (usando rectángulos golpeados por la API de gfx).
        canvas.stroke_rect(
            cx - horizon_r,
            cy - horizon_r,
            horizon_r * 2,
            horizon_r * 2,
            GRID_COLOR,
        );
        canvas.stroke_rect(cx - r30, cy - r30, r30 * 2, r30 * 2, GRID_COLOR);
        canvas.stroke_rect(cx - r60, cy - r60, r60 * 2, r60 * 2, GRID_COLOR);

        // Marcas cardinales.
        canvas.draw_text_clipped("N", cx - 4, cy - horizon_r - 10, 8, ACCENT_COLOR, 1);
        canvas.draw_text_clipped("S", cx - 4, cy + horizon_r + 2, 8, ACCENT_COLOR, 1);
        canvas.draw_text_clipped("O", cx - horizon_r - 10, cy - 4, 8, ACCENT_COLOR, 1);
        canvas.draw_text_clipped("E", cx + horizon_r + 2, cy - 4, 8, ACCENT_COLOR, 1);

        // Copiar observador e instante antes del préstamo mutable de `satellites`
        // (state_at necesita &self.observer y &self para el tiempo simulado).
        let observer = self.observer;
        let seconds = self.seconds_since_epoch();
        // Marcador actual del satélite seleccionado.
        if let Some(sat) = self.satellites.get_mut(self.selected) {
            if let Ok(state) = sat.state_at(&observer, seconds) {
                let az_rad = state.coords.az_deg.to_radians();
                let el_factor = (90.0 - state.coords.el_deg) / 90.0;
                let rx = (az_rad.sin() * el_factor * horizon_r as f64) as i32;
                let ry = -(az_rad.cos() * el_factor * horizon_r as f64) as i32;
                canvas.fill_rect(cx + rx - 2, cy + ry - 2, 5, 5, ACCENT_COLOR);
                canvas.draw_text_clipped(
                    &sat.tle.name,
                    cx + rx + 6,
                    cy + ry - 4,
                    80,
                    if state.visible {
                        TEXT_COLOR
                    } else {
                        MUTED_COLOR
                    },
                    1,
                );
            }
        }
    }

    fn draw_telemetry(&self, canvas: &mut Canvas) {
        // Panel derecho.
        let tx = 190i32;
        let mut y = 40i32;

        if let Some(sat) = self.satellites.get(self.selected) {
            canvas.draw_text_clipped("SATÉLITE", tx, y, 120, ACCENT_COLOR, 1);
            y += 12;
            canvas.draw_text_clipped(&sat.tle.name, tx, y, 120, TEXT_COLOR, 1);
            y += 14;
            canvas.draw_text_clipped(
                &format!("NORAD: {}", sat.tle.norad_id),
                tx,
                y,
                120,
                MUTED_COLOR,
                1,
            );
            y += 22;
        }

        // current_state devuelve None porque state_at necesita &mut; usamos last_pass.
        if let Some(pass) = &self.last_pass {
            canvas.draw_text_clipped("PRÓXIMO PASE VISIBLE", tx, y, 120, ACCENT_COLOR, 1);
            y += 12;
            let aos_str = format_unix_time(pass.aos_unix);
            canvas.draw_text_clipped(&format!("AOS: {aos_str}"), tx, y, 120, TEXT_COLOR, 1);
            y += 14;
            let los_str = format_unix_time(pass.los_unix);
            canvas.draw_text_clipped(&format!("LOS: {los_str}"), tx, y, 120, TEXT_COLOR, 1);
            y += 14;
            canvas.draw_text_clipped(
                &format!("MAX EL: {:.0}°", pass.max_el_deg),
                tx,
                y,
                120,
                TEXT_COLOR,
                1,
            );
            y += 14;
            canvas.draw_text_clipped(
                &format!("AZ MAX: {:.0}°", pass.max_el_az_deg),
                tx,
                y,
                120,
                TEXT_COLOR,
                1,
            );
            y += 14;
            canvas.draw_text_clipped(
                &format!("DOWN: {:.3} MHz", pass.downlink_mhz),
                tx,
                y,
                120,
                if pass.downlink_mhz > 0.0 {
                    SUCCESS_COLOR
                } else {
                    MUTED_COLOR
                },
                1,
            );
            y += 22;
        } else {
            canvas.draw_text_clipped("PRÓXIMO PASE", tx, y, 120, ACCENT_COLOR, 1);
            y += 12;
            canvas.draw_text_clipped("Sin pase visible (7d)", tx, y, 120, MUTED_COLOR, 1);
            y += 22;
        }

        // Indicador de simulación.
        match self.sim_mode {
            SimMode::Real => {
                canvas.draw_text_clipped("TIEMPO: REAL", tx, y, 120, MUTED_COLOR, 1);
            }
            SimMode::Offset(secs) => {
                canvas.draw_text_clipped(
                    &format!("SIM: {:+} min", secs / 60),
                    tx,
                    y,
                    120,
                    ACCENT_COLOR,
                    1,
                );
            }
        }

        canvas.draw_text_clipped(
            "Up/Dn: sat  Lft/Rgt: tiempo  A: AOS",
            tx,
            190,
            120,
            MUTED_COLOR,
            1,
        );
        canvas.draw_text_clipped("START: sync TLEs  B: menú", tx, 204, 120, MUTED_COLOR, 1);
    }
}

/// Formatea un timestamp Unix como HH:MM.
fn format_unix_time(unix: i64) -> String {
    let total_min = unix / 60;
    let hh = (total_min % 1440) / 60;
    let mm = total_min % 60;
    format!("{hh:02}:{mm:02}")
}
