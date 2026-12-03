//! ADS-B radar: tactical minimalist view around Asuncion, Paraguay.

use std::f64::consts::PI;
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
enum TargetType {
    Aircraft,
    #[allow(dead_code)]
    Vessel,
}

#[derive(Clone, Debug)]
struct Target {
    id: String,
    #[allow(dead_code)]
    kind: TargetType,
    callsign: String,
    lat: f64,
    lon: f64,
    alt_ft: Option<i32>,
    speed_kt: Option<i32>,
    track_deg: Option<f32>,
    #[allow(dead_code)]
    last_seen: Instant,
    trail: Vec<(f64, f64)>,
}

struct ZoomLevel {
    /// Pixels per degree of latitude/longitude (plate carree projection).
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

/// Half of the map viewport height in degrees (centre y=120, top=28).
const VIEW_HALF_DEG: f64 = 92.0;

#[derive(Deserialize)]
struct MapFile {
    #[allow(dead_code)]
    name: Option<String>,
    polylines: Vec<Vec<[f64; 2]>>,
}

/// One polyline plus its bounding box, so far-away geometry is skipped.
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
    Targets(Vec<Target>),
    Error(String),
}

pub struct RadarScreen {
    root: PathBuf,
    center_lat: f64,
    center_lon: f64,
    zoom_idx: usize,
    targets: Vec<Target>,
    locked_target: Option<String>,
    status: String,
    last_fetch: Option<Instant>,
    rx: Option<Receiver<WorkerMsg>>,
    fetching: bool,
    map_lines: Vec<MapLine>,
    // Reused scratch to avoid alloc in draw
    draw_buf: String,
}

impl RadarScreen {
    pub fn new(root: &Path) -> Self {
        let mut s = Self {
            root: root.to_path_buf(),
            // The world overview starts centred on 0,0 so every continent is
            // visible; zooming in jumps to the Asuncion radar area.
            center_lat: 0.0,
            center_lon: 0.0,
            zoom_idx: 0,
            targets: Vec::new(),
            locked_target: None,
            status: "Iniciando radar...".to_string(),
            last_fetch: None,
            rx: None,
            fetching: false,
            map_lines: Vec::new(),
            draw_buf: String::with_capacity(48),
        };
        s.load_map();
        s.spawn_fetch();
        s
    }

    fn load_map(&mut self) {
        // World coastlines/borders are the base layer; the local river keeps
        // the close-range view useful because Asuncion is inland.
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
        if self.map_lines.is_empty() {
            // Minimal embedded fallback so the radar never renders empty.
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
        // The world overview is only context; keep receiving traffic around
        // the radar's home area instead of the middle of the Atlantic.
        let (lat, lon) = if self.zoom_idx == 0 {
            (CENTER_LAT, CENTER_LON)
        } else {
            (self.center_lat, self.center_lon)
        };
        // Public ADS-B feeds reject very large radius requests; the map itself
        // still shows the whole world, the feed covers the surrounding area.
        let dist_nm = (((self.radius_km() * 1.2) / 1.852).ceil() as i32).clamp(10, 250);
        thread::Builder::new()
            .name("radar-fetch".into())
            .spawn(move || {
                let msg = fetch_adsb(lat, lon, dist_nm);
                let _ = tx.send(msg);
            })
            .ok();
    }

    fn pan(&mut self, dx: f64, dy: f64) {
        // Move a fraction of the visible height per press, in degrees.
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
        // Callers clip; returning far-away points lets a segment that crosses
        // the viewport still be drawn instead of being discarded whole.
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

    fn nearest_to_center(&self) -> Option<String> {
        let mut best: Option<(i32, String)> = None;
        for t in &self.targets {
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
        match action {
            Action::Back => Outcome::Close,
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
            Action::Open => {
                self.zoom_idx = (self.zoom_idx + 1) % ZOOMS.len();
                if self.zoom_idx == 1 {
                    // Leaving the world overview: focus the local radar area.
                    self.center_lat = CENTER_LAT;
                    self.center_lon = CENTER_LON;
                } else if self.zoom_idx == 0 {
                    self.center_lat = 0.0;
                    self.center_lon = 0.0;
                }
                Outcome::Stay
            }
            Action::Start => {
                if self.locked_target.is_some() {
                    self.locked_target = None;
                } else {
                    self.locked_target = self.nearest_to_center();
                }
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }

    fn sync(&mut self, _processes: &mut ProcessManager) {
        // Receive worker results
        if let Some(rx) = self.rx.as_ref() {
            match rx.try_recv() {
                Ok(WorkerMsg::Targets(mut new_targets)) => {
                    // merge trails
                    for nt in &mut new_targets {
                        if let Some(old) = self.targets.iter().find(|t| t.id == nt.id) {
                            nt.trail = old.trail.clone();
                            let last = nt.trail.last().copied();
                            if last != Some((nt.lat, nt.lon)) {
                                nt.trail.push((nt.lat, nt.lon));
                                if nt.trail.len() > TRAIL_LEN {
                                    nt.trail.remove(0);
                                }
                            }
                        } else {
                            nt.trail.push((nt.lat, nt.lon));
                        }
                    }
                    self.targets = new_targets;
                    self.status.clear();
                    self.fetching = false;
                    self.rx = None;
                }
                Ok(WorkerMsg::Error(err)) => {
                    logging::event("WARN", "radar", &err);
                    self.status = err;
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
        // Drop a lock whose aircraft is no longer present.
        let lock_missing = self
            .locked_target
            .as_deref()
            .map(|id| !self.targets.iter().any(|t| t.id == id))
            .unwrap_or(false);
        if lock_missing {
            self.locked_target = None;
        }
        // Periodic fetch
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
        self.draw_rings(canvas);
        self.draw_crosshair(canvas);
        self.draw_targets(canvas);
        self.draw_hud(canvas);
    }

    fn close(&mut self, _processes: &mut ProcessManager) {
        self.rx = None;
        self.fetching = false;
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
                    // Skip antimeridian wrap streaks.
                    if (pt[1] - plon).abs() <= 180.0 && (x0, y0) != (x1, y1) {
                        draw_clipped_line(canvas, x0, y0, x1, y1, color);
                    }
                }
                if let Some((x, y)) = cur {
                    prev = Some((pt[1], x, y));
                }
            }
        }
    }

    fn draw_rings(&self, canvas: &mut Canvas) {
        let ring_color = rgb(55, 55, 55);
        let scale = ZOOMS[self.zoom_idx].px_per_deg;
        for frac in [0.33f64, 0.66, 1.0] {
            let r_px = (90.0 * frac) as i32;
            draw_circle(canvas, 160, 120, r_px, ring_color);
            let km = ((r_px as f64 / scale) * 110.574) as i32;
            self_draw_km_label(canvas, 160 + r_px + 2, 118, km);
        }
    }

    fn draw_crosshair(&self, canvas: &mut Canvas) {
        let c = rgb(110, 110, 110);
        canvas.line(160 - 8, 120, 160 - 2, 120, c);
        canvas.line(160 + 2, 120, 160 + 8, 120, c);
        canvas.line(160, 120 - 8, 160, 120 - 2, c);
        canvas.line(160, 120 + 2, 160, 120 + 8, c);
        canvas.set_pixel(160, 120, ACCENT_COLOR);
        // In the world overview mark the home radar area (Asuncion).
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
        for t in &self.targets {
            let is_locked = locked.as_deref() == Some(t.id.as_str());
            if locked.is_some() && !is_locked {
                continue;
            }
            let Some((x, y)) = self.project(t.lat, t.lon) else {
                continue;
            };
            if !(CONTENT_TOP..CONTENT_BOTTOM).contains(&y) {
                continue;
            }

            // trail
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
            } else {
                rgb(255, 180, 60)
            };
            draw_target_icon(canvas, x, y, t.track_deg.unwrap_or(0.0), color);

            if !is_locked {
                self.draw_buf.clear();
                use std::fmt::Write as _;
                let cs = if t.callsign.is_empty() {
                    &t.id[..t.id.len().min(4)]
                } else {
                    &t.callsign[..t.callsign.len().min(6)]
                };
                let _ = write!(self.draw_buf, "{}", cs);
                if y - 8 >= CONTENT_TOP {
                    canvas.draw_text_clipped(&self.draw_buf, x + 5, y - 8, 60, TEXT_COLOR, 1);
                }
                if let Some(alt) = t.alt_ft {
                    if (CONTENT_TOP..CONTENT_BOTTOM - 8).contains(&y) {
                        self.draw_buf.clear();
                        let _ = write!(self.draw_buf, "{}ft", alt);
                        canvas.draw_text_clipped(&self.draw_buf, x + 5, y, 50, MUTED_COLOR, 1);
                    }
                }
            }
        }
    }

    fn draw_hud(&mut self, canvas: &mut Canvas) {
        // top-left info
        self.draw_buf.clear();
        use std::fmt::Write as _;
        let shown = if self.locked_target.is_some() {
            1
        } else {
            self.targets.len().min(MAX_TARGETS)
        };
        let _ = write!(
            self.draw_buf,
            "ZOOM {} TGT {}",
            ZOOMS[self.zoom_idx].label, shown
        );
        canvas.fill_rect(0, CONTENT_TOP, 150, 10, BG_COLOR);
        canvas.draw_text_clipped(&self.draw_buf, 4, CONTENT_TOP + 1, 146, ACCENT_COLOR, 1);

        if !self.status.is_empty() && self.locked_target.is_none() {
            canvas.draw_text_clipped(&self.status, 4, CONTENT_BOTTOM - 10, 312, ACCENT_COLOR, 1);
        }

        // lock-on bottom bar
        if let Some(t) = self.locked_target_ref() {
            let cs = if t.callsign.is_empty() {
                t.id.clone()
            } else {
                t.callsign.clone()
            };
            let alt = t
                .alt_ft
                .map(|a| a.to_string())
                .unwrap_or_else(|| "N/D".into());
            let spd = t
                .speed_kt
                .map(|s| s.to_string())
                .unwrap_or_else(|| "N/D".into());
            let trk = t
                .track_deg
                .map(|d| (d as i32).to_string())
                .unwrap_or_else(|| "N/D".into());
            canvas.fill_rect(0, CONTENT_BOTTOM - 14, SCREEN_WIDTH as i32, 14, PANEL_COLOR);
            canvas.hline(
                0,
                SCREEN_WIDTH as i32 - 1,
                CONTENT_BOTTOM - 14,
                ACCENT_COLOR,
            );
            self.draw_buf.clear();
            let _ = write!(
                self.draw_buf,
                "LOCK {} ALT:{}ft SPD:{}kt TRK:{}deg",
                cs, alt, spd, trk
            );
            canvas.draw_text_clipped(&self.draw_buf, 4, CONTENT_BOTTOM - 11, 312, TEXT_COLOR, 1);
        }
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
    // Cohen-Sutherland clip: avoids walking thousands of pixels for a segment
    // that starts far outside the viewport (common on the world map).
    let mut codes = [
        out_code(x0, y0, max_x, min_y, max_y),
        out_code(x1, y1, max_x, min_y, max_y),
    ];
    let mut x0 = x0;
    let mut y0 = y0;
    let mut x1 = x1;
    let mut y1 = y1;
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

fn draw_circle(canvas: &mut Canvas, cx: i32, cy: i32, r: i32, color: Color) {
    let mut x = r;
    let mut y = 0;
    let mut err = 1 - x;
    while x >= y {
        plot_circle_points(canvas, cx, cy, x, y, color);
        y += 1;
        if err < 0 {
            err += 2 * y + 1;
        } else {
            x -= 1;
            err += 2 * (y - x) + 1;
        }
    }
}

fn plot_circle_points(canvas: &mut Canvas, cx: i32, cy: i32, x: i32, y: i32, color: Color) {
    for (px, py) in [
        (cx + x, cy + y),
        (cx + y, cy + x),
        (cx - y, cy + x),
        (cx - x, cy + y),
        (cx - x, cy - y),
        (cx - y, cy - x),
        (cx + y, cy - x),
        (cx + x, cy - y),
    ] {
        if (CONTENT_TOP..CONTENT_BOTTOM).contains(&py) {
            canvas.set_pixel(px, py, color);
        }
    }
}

fn self_draw_km_label(canvas: &mut Canvas, x: i32, y: i32, km: i32) {
    let mut buf = String::with_capacity(8);
    use std::fmt::Write as _;
    if km >= 1000 {
        let _ = write!(buf, "{}K", (km as f64 / 1000.0).round() as i32);
    } else {
        let _ = write!(buf, "{}km", km);
    }
    canvas.draw_text_clipped(&buf, x, y, 40, rgb(90, 90, 90), 1);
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
    // adsb.lol and adsb.fi expose the same fields under different root keys.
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
                    // One feed may have no coverage; try the next before giving up.
                    empty_result.get_or_insert(targets);
                }
                Ok(targets) => return WorkerMsg::Targets(targets),
                Err(e) => last_error = format!("parse: {e}"),
            },
            Err(e) => last_error = e,
        }
    }
    match empty_result {
        Some(targets) => WorkerMsg::Targets(targets),
        None => WorkerMsg::Error(last_error),
    }
}

fn fetch_url(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args([
            "-sS",
            "-m",
            FETCH_TIMEOUT_SECS,
            "-A",
            "HunterZero/0.2",
            "-H",
            "Accept: application/json",
            url,
        ])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "adsb: {}",
            err.trim().chars().take(60).collect::<String>()
        ));
    }
    let body = String::from_utf8_lossy(&out.stdout);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("adsb: respuesta vacia".to_string());
    }
    if !trimmed.starts_with('{') {
        return Err(format!(
            "adsb: {}",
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
            kind: TargetType::Aircraft,
            callsign: flight,
            lat,
            lon,
            alt_ft,
            speed_kt: gs,
            track_deg: track,
            last_seen: Instant::now(),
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
}
