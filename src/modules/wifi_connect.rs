//! Wi-Fi connect: scan networks and connect using nmcli.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::core::input::Action;
use crate::core::logging;
use crate::core::process_manager::ProcessManager;
use crate::core::system_stats::SystemStats;
use crate::core::ui::{draw_help, draw_scroll_indicator, help_capacity, HelpSection, ScrollState};
use crate::gfx::Canvas;
use crate::theme::*;

use super::{Outcome, ToolScreen};

#[derive(Debug, Clone)]
struct WifiNet {
    ssid: String,
    signal: i32,
    security: String,
    in_use: bool,
}

#[derive(Debug)]
enum WorkerMsg {
    Scan(Result<Vec<WifiNet>, String>),
    ConnectResult(Result<String, String>),
}

static HELP: &[HelpSection] = &[
    HelpSection {
        heading: "WIFI CONNECT",
        paragraphs: &[
            "Escanea redes Wi-Fi y conecta usando nmcli.",
            "A/START en red abierta conecta; en red segura pide password.",
        ],
    },
    HelpSection {
        heading: "PASSWORD",
        paragraphs: &[
            "Up/Down cambia caracter, Left/Right mueve cursor.",
            "A agrega caracter, START confirma, B cancela.",
        ],
    },
];

const PW_CHARSET: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#$%^&*()-_=+[]{}.,:?/ ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    List,
    Password,
    Working,
    Result,
    Help,
}

pub struct WifiConnectScreen {
    phase: Phase,
    nets: Vec<WifiNet>,
    scroll: ScrollState,
    status: String,
    rx: Option<Receiver<WorkerMsg>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    selected_net: Option<WifiNet>,
    password: String,
    pw_cursor: usize,
    pw_char_idx: usize,
    help_scroll: ScrollState,
    started_at: Option<Instant>,
}

impl WifiConnectScreen {
    pub fn new() -> Self {
        let mut s = Self {
            phase: Phase::List,
            nets: Vec::new(),
            scroll: ScrollState::new(list_capacity()),
            status: "A/START: escanear redes Wi-Fi".to_string(),
            rx: None,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            selected_net: None,
            password: String::new(),
            pw_cursor: 0,
            pw_char_idx: 0,
            help_scroll: ScrollState::new(help_capacity()),
            started_at: None,
        };
        s.start_scan();
        s
    }

    fn start_scan(&mut self) {
        self.stop_worker();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.stop = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&self.stop);
        self.status = "Escaneando redes...".to_string();
        self.phase = Phase::Working;
        self.started_at = Some(Instant::now());
        self.worker = thread::Builder::new()
            .name("wifi-connect-scan".into())
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let msg = scan_networks(&stop);
                    let _ = tx.send(msg);
                }));
            })
            .ok();
    }

    fn start_connect(&mut self, ssid: String, password: Option<String>) {
        self.stop_worker();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.stop = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&self.stop);
        self.status = format!("Conectando a {}...", ssid);
        self.phase = Phase::Working;
        self.started_at = Some(Instant::now());
        self.worker = thread::Builder::new()
            .name("wifi-connect".into())
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let msg = connect_network(&stop, &ssid, password.as_deref());
                    let _ = tx.send(WorkerMsg::ConnectResult(msg));
                }));
            })
            .ok();
    }

    fn stop_worker(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.rx = None;
        self.worker.take();
    }

    fn selected_net(&self) -> Option<&WifiNet> {
        self.nets.get(self.scroll.selected)
    }
}

fn list_capacity() -> usize {
    ((CONTENT_BOTTOM - 62) / 14).max(1) as usize
}

impl Default for WifiConnectScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolScreen for WifiConnectScreen {
    fn title(&self) -> &str {
        "WIFI CONNECT"
    }

    fn handle(&mut self, action: Action, _processes: &mut ProcessManager) -> Outcome {
        match self.phase {
            Phase::List => match action {
                Action::Up => {
                    self.scroll.move_by(-1);
                    Outcome::Stay
                }
                Action::Down => {
                    self.scroll.move_by(1);
                    Outcome::Stay
                }
                Action::Open | Action::Start => {
                    if let Some(net) = self.selected_net().cloned() {
                        if net.security.is_empty() || net.security == "--" {
                            self.selected_net = Some(net.clone());
                            self.start_connect(net.ssid, None);
                        } else {
                            self.selected_net = Some(net);
                            self.password.clear();
                            self.pw_cursor = 0;
                            self.pw_char_idx = 0;
                            self.phase = Phase::Password;
                        }
                    } else {
                        self.start_scan();
                    }
                    Outcome::Stay
                }
                Action::Left => {
                    self.start_scan();
                    Outcome::Stay
                }
                Action::Right => {
                    self.help_scroll.reset(help_capacity());
                    self.phase = Phase::Help;
                    Outcome::Stay
                }
                Action::Back => Outcome::Close,
                _ => Outcome::Stay,
            },
            Phase::Password => match action {
                Action::Up => {
                    self.pw_char_idx = (self.pw_char_idx + PW_CHARSET.len() - 1) % PW_CHARSET.len();
                    Outcome::Stay
                }
                Action::Down => {
                    self.pw_char_idx = (self.pw_char_idx + 1) % PW_CHARSET.len();
                    Outcome::Stay
                }
                Action::Left => {
                    self.pw_cursor = self.pw_cursor.saturating_sub(1);
                    Outcome::Stay
                }
                Action::Right => {
                    self.pw_cursor = (self.pw_cursor + 1).min(self.password.len());
                    Outcome::Stay
                }
                Action::Open => {
                    let ch = PW_CHARSET[self.pw_char_idx] as char;
                    if self.pw_cursor <= self.password.len() && self.password.len() < 64 {
                        self.password.insert(self.pw_cursor, ch);
                        self.pw_cursor += 1;
                    }
                    Outcome::Stay
                }
                Action::Start => {
                    if let Some(net) = self.selected_net.clone() {
                        let pw = self.password.clone();
                        self.start_connect(net.ssid, Some(pw));
                    } else {
                        self.phase = Phase::List;
                    }
                    Outcome::Stay
                }
                Action::Back => {
                    if !self.password.is_empty() && self.pw_cursor > 0 {
                        self.pw_cursor -= 1;
                        self.password.remove(self.pw_cursor);
                    } else {
                        self.phase = Phase::List;
                    }
                    Outcome::Stay
                }
                _ => Outcome::Stay,
            },
            Phase::Working => {
                if action == Action::Back {
                    self.stop_worker();
                    self.status = "Operacion cancelada.".into();
                    self.phase = Phase::Result;
                }
                Outcome::Stay
            }
            Phase::Result => match action {
                Action::Open | Action::Start => {
                    self.start_scan();
                    Outcome::Stay
                }
                Action::Back => {
                    self.phase = Phase::List;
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
                Action::Back | Action::Open | Action::Start => {
                    self.phase = Phase::List;
                    Outcome::Stay
                }
                _ => Outcome::Stay,
            },
        }
    }

    fn sync(&mut self, _processes: &mut ProcessManager) {
        if self.phase != Phase::Working {
            return;
        }
        let Some(rx) = self.rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(WorkerMsg::Scan(Ok(nets))) => {
                self.nets = nets;
                self.scroll = ScrollState::new(list_capacity());
                self.scroll.update(self.nets.len(), None);
                self.status = format!("{} red(es). A: conectar  Izq: resc.", self.nets.len());
                self.phase = Phase::List;
                self.rx = None;
            }
            Ok(WorkerMsg::Scan(Err(err))) => {
                logging::event("WARN", "wifi_connect", &err);
                self.status = err;
                self.phase = Phase::Result;
                self.rx = None;
            }
            Ok(WorkerMsg::ConnectResult(res)) => {
                match res {
                    Ok(msg) => {
                        self.status = msg;
                        logging::event("INFO", "wifi_connect", "Conectado");
                    }
                    Err(err) => {
                        self.status = err;
                        logging::event("WARN", "wifi_connect", &self.status);
                    }
                }
                self.phase = Phase::Result;
                self.rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.status = "Operacion interrumpida.".into();
                self.phase = Phase::Result;
                self.rx = None;
            }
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
        canvas.draw_text_clipped(&self.status, 8, 34, 304, ACCENT_COLOR, 1);

        match self.phase {
            Phase::List => {
                if self.nets.is_empty() {
                    canvas.draw_text_clipped(
                        "Sin redes. L/START: escanear, R: ayuda",
                        8,
                        52,
                        304,
                        MUTED_COLOR,
                        1,
                    );
                    return;
                }
                self.scroll.update(self.nets.len(), None);
                let top = 50i32;
                let row_h = 14i32;
                for (row, idx) in (self.scroll.first()..self.scroll.last()).enumerate() {
                    let n = &self.nets[idx];
                    let y = top + row as i32 * row_h;
                    let sel = idx == self.scroll.selected;
                    if sel {
                        canvas.fill_rect(8, y - 1, 304, row_h, SELECTED_BG);
                    }
                    let color = if sel { ACCENT_COLOR } else { TEXT_COLOR };
                    let lock = if n.security.is_empty() || n.security == "--" {
                        " "
                    } else {
                        "*"
                    };
                    let used = if n.in_use { ">" } else { " " };
                    canvas.draw_text_clipped(
                        &format!("{used}{lock} {}", n.ssid),
                        10,
                        y + 1,
                        190,
                        color,
                        1,
                    );
                    canvas.draw_text_clipped(
                        &format!("{}dBm", n.signal),
                        204,
                        y + 1,
                        44,
                        MUTED_COLOR,
                        1,
                    );
                    canvas.draw_text_clipped(&n.security, 252, y + 1, 58, MUTED_COLOR, 1);
                }
                draw_scroll_indicator(
                    canvas,
                    8,
                    top,
                    304,
                    list_capacity() as i32 * row_h,
                    self.scroll.has_above(),
                    self.scroll.has_below(),
                    ACCENT_COLOR,
                );
            }
            Phase::Password => {
                let ssid = self
                    .selected_net
                    .as_ref()
                    .map(|n| n.ssid.as_str())
                    .unwrap_or("");
                canvas.draw_text_clipped(&format!("Red: {ssid}"), 8, 50, 304, TEXT_COLOR, 1);
                canvas.draw_text_clipped("Password:", 8, 66, 304, MUTED_COLOR, 1);
                let mut shown = self.password.clone();
                if shown.len() < 64 {
                    shown.push('_');
                }
                canvas.draw_text_clipped(&shown, 8, 80, 304, ACCENT_COLOR, 1);
                let cur_ch = PW_CHARSET[self.pw_char_idx] as char;
                canvas.draw_text_clipped(
                    &format!("Char: [{cur_ch}]  (Up/Down cambia)"),
                    8,
                    100,
                    304,
                    TEXT_COLOR,
                    1,
                );
                canvas.draw_text_clipped(
                    "A: agregar  START: conectar  B: borrar/cancelar",
                    8,
                    118,
                    304,
                    MUTED_COLOR,
                    1,
                );
            }
            Phase::Working => {
                let elapsed = self.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                canvas.draw_text_clipped(
                    &format!("Trabajando... {elapsed}s"),
                    8,
                    52,
                    304,
                    MUTED_COLOR,
                    1,
                );
                canvas.draw_text_clipped("B: cancelar", 8, 68, 304, MUTED_COLOR, 1);
            }
            Phase::Result => {
                canvas.draw_text_clipped(
                    "A/START: reescanear  B: volver",
                    8,
                    52,
                    304,
                    MUTED_COLOR,
                    1,
                );
            }
            Phase::Help => {}
        }
    }

    fn close(&mut self, _processes: &mut ProcessManager) {
        self.stop_worker();
    }
}

fn scan_networks(stop: &AtomicBool) -> WorkerMsg {
    if stop.load(Ordering::SeqCst) {
        return WorkerMsg::Scan(Err("Cancelado.".into()));
    }
    let out = Command::new("nmcli")
        .args([
            "-t",
            "-f",
            "IN-USE,SSID,SIGNAL,SECURITY",
            "dev",
            "wifi",
            "list",
            "--rescan",
            "yes",
        ])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let mut nets = parse_nmcli_scan(&stdout);
            nets.sort_by(|a, b| b.signal.cmp(&a.signal).then(a.ssid.cmp(&b.ssid)));
            nets.dedup_by(|a, b| a.ssid.eq_ignore_ascii_case(&b.ssid));
            WorkerMsg::Scan(Ok(nets))
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let msg = if err.is_empty() {
                "nmcli fallo al escanear.".to_string()
            } else {
                format!("nmcli: {}", truncate_str(&err, 90))
            };
            WorkerMsg::Scan(Err(msg))
        }
        Err(e) => WorkerMsg::Scan(Err(format!("nmcli no disponible: {e}"))),
    }
}

fn parse_nmcli_scan(output: &str) -> Vec<WifiNet> {
    let mut nets = Vec::new();
    for line in output.lines() {
        // nmcli -t escapes ':' as '\:'; split carefully
        let parts = split_nmcli_t(line);
        if parts.len() < 4 {
            continue;
        }
        let in_use = parts[0].trim() == "*";
        let ssid = parts[1].trim().to_string();
        if ssid.is_empty() {
            continue;
        }
        let signal = parts[2].trim().parse::<i32>().unwrap_or(0);
        let security = parts[3].trim().to_string();
        // nmcli SIGNAL is 0-100; convert approximate to dBm for display consistency
        let dbm = if (0..=100).contains(&signal) {
            (signal as i32 / 2) - 100
        } else {
            signal
        };
        nets.push(WifiNet {
            ssid,
            signal: dbm,
            security,
            in_use,
        });
    }
    nets
}

fn split_nmcli_t(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                chars.next();
                cur.push(next);
                continue;
            }
        }
        if c == ':' {
            parts.push(cur.clone());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    parts
}

fn connect_network(
    stop: &AtomicBool,
    ssid: &str,
    password: Option<&str>,
) -> Result<String, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("Cancelado.".into());
    }
    let mut cmd = Command::new("nmcli");
    cmd.args(["dev", "wifi", "connect", ssid]);
    if let Some(pw) = password {
        cmd.args(["password", pw]);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("nmcli no disponible: {e}"))?;
    if out.status.success() {
        Ok(format!("Conectado a {ssid}"))
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let out_s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let msg = if !err.is_empty() { err } else { out_s };
        Err(format!("Error: {}", truncate_str(&msg, 80)))
    }
}

fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        let mut i = max;
        while i > 0 && !s.is_char_boundary(i) {
            i -= 1;
        }
        &s[..i]
    }
}
