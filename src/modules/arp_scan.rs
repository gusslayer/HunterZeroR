//! ARP scan: discover devices on the local network.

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
struct ArpEntry {
    ip: String,
    mac: String,
    vendor: String,
}

#[derive(Debug)]
enum WorkerMsg {
    Done(Vec<ArpEntry>),
    Error(String),
}

static HELP: &[HelpSection] = &[
    HelpSection {
        heading: "ARP SCAN",
        paragraphs: &[
            "Escanea la red LAN local y muestra IP, MAC y fabricante.",
            "Requiere arp-scan instalado y permisos de red/root.",
        ],
    },
    HelpSection {
        heading: "CONTROLES",
        paragraphs: &[
            "START o A: iniciar/actualizar escaneo.",
            "Up/Down: navegar tabla. B: volver al menu.",
        ],
    },
];

pub struct ArpScanScreen {
    phase: Phase,
    entries: Vec<ArpEntry>,
    scroll: ScrollState,
    status: String,
    rx: Option<Receiver<WorkerMsg>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    started_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Menu,
    Help,
    Running,
    Result,
}

impl ArpScanScreen {
    pub fn new() -> Self {
        Self {
            phase: Phase::Menu,
            entries: Vec::new(),
            scroll: ScrollState::new(table_capacity()),
            status: "Listo para escanear la red LAN.".to_string(),
            rx: None,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            started_at: None,
        }
    }

    fn start_scan(&mut self) {
        self.stop_scan();
        // Never mix results from a previous network/scan with the new one.
        self.entries.clear();
        self.scroll = ScrollState::new(table_capacity());
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.stop = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&self.stop);
        self.status = "Escaneando red LAN...".to_string();
        self.phase = Phase::Running;
        self.started_at = Some(Instant::now());
        self.worker = thread::Builder::new()
            .name("arp-scan".to_string())
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let msg = run_arp_scan(&stop);
                    let _ = tx.send(msg);
                }));
            })
            .ok();
    }

    fn stop_scan(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.rx = None;
        self.worker.take();
    }

    fn visible_rows() -> usize {
        table_capacity()
    }
}

fn table_capacity() -> usize {
    ((CONTENT_BOTTOM - 56) / 12).max(1) as usize
}

impl Default for ArpScanScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolScreen for ArpScanScreen {
    fn title(&self) -> &str {
        "ARP SCAN"
    }

    fn handle(&mut self, action: Action, _processes: &mut ProcessManager) -> Outcome {
        match self.phase {
            Phase::Menu | Phase::Result => match action {
                Action::Up => {
                    self.scroll.move_by(-1);
                    Outcome::Stay
                }
                Action::Down => {
                    self.scroll.move_by(1);
                    Outcome::Stay
                }
                Action::Open | Action::Start => {
                    self.start_scan();
                    Outcome::Stay
                }
                Action::Right => {
                    self.scroll = ScrollState::new(help_capacity());
                    self.phase = Phase::Help;
                    Outcome::Stay
                }
                Action::Back => Outcome::Close,
                _ => Outcome::Stay,
            },
            Phase::Help => match action {
                Action::Up => {
                    self.scroll.move_by(-1);
                    Outcome::Stay
                }
                Action::Down => {
                    self.scroll.move_by(1);
                    Outcome::Stay
                }
                Action::Open | Action::Start | Action::Back => {
                    self.phase = if self.entries.is_empty() {
                        Phase::Menu
                    } else {
                        Phase::Result
                    };
                    self.scroll = ScrollState::new(table_capacity());
                    self.scroll.update(self.entries.len(), None);
                    Outcome::Stay
                }
                _ => Outcome::Stay,
            },
            Phase::Running => {
                if action == Action::Back {
                    self.stop_scan();
                    self.status = "Escaneo cancelado.".to_string();
                    self.phase = if self.entries.is_empty() {
                        Phase::Menu
                    } else {
                        Phase::Result
                    };
                }
                Outcome::Stay
            }
        }
    }

    fn sync(&mut self, _processes: &mut ProcessManager) {
        if self.phase != Phase::Running {
            return;
        }
        let Some(rx) = self.rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(WorkerMsg::Done(entries)) => {
                let count = entries.len();
                self.entries = entries;
                self.scroll = ScrollState::new(table_capacity());
                self.scroll.update(self.entries.len(), None);
                self.status = format!("{count} dispositivo(s) encontrado(s).");
                self.phase = Phase::Result;
                self.rx = None;
            }
            Ok(WorkerMsg::Error(msg)) => {
                logging::event("WARN", "arp_scan", &msg);
                self.status = msg;
                self.phase = if self.entries.is_empty() {
                    Phase::Menu
                } else {
                    Phase::Result
                };
                self.rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.status = "Escaneo interrumpido.".to_string();
                self.phase = if self.entries.is_empty() {
                    Phase::Menu
                } else {
                    Phase::Result
                };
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
            draw_help(canvas, HELP, &mut self.scroll);
            return;
        }

        canvas.draw_text_clipped(&self.status, 8, 34, 304, ACCENT_COLOR, 1);
        if self.phase == Phase::Running {
            let elapsed = self.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            canvas.draw_text_clipped(
                &format!("Escaneando... {elapsed}s"),
                8,
                46,
                304,
                MUTED_COLOR,
                1,
            );
            canvas.draw_text_clipped("B: cancelar", 8, 60, 304, MUTED_COLOR, 1);
            return;
        }

        // Table header
        let header_y = 48i32;
        canvas.fill_rect(8, header_y - 1, 304, 11, PANEL_COLOR);
        canvas.draw_text_clipped("IP", 10, header_y, 86, ACCENT_COLOR, 1);
        canvas.draw_text_clipped("MAC", 98, header_y, 96, ACCENT_COLOR, 1);
        canvas.draw_text_clipped("FABRICANTE", 196, header_y, 112, ACCENT_COLOR, 1);

        if self.entries.is_empty() {
            canvas.draw_text_clipped("A/START: escanear  B: volver", 8, 66, 304, MUTED_COLOR, 1);
            return;
        }

        self.scroll.update(self.entries.len(), None);
        let list_top = 60i32;
        let row_h = 12i32;
        for (row, idx) in (self.scroll.first()..self.scroll.last()).enumerate() {
            let e = &self.entries[idx];
            let y = list_top + row as i32 * row_h;
            let selected = idx == self.scroll.selected;
            let color = if selected { ACCENT_COLOR } else { TEXT_COLOR };
            if selected {
                canvas.fill_rect(8, y - 1, 304, row_h, SELECTED_BG);
            }
            canvas.draw_text_clipped(&e.ip, 10, y, 86, color, 1);
            canvas.draw_text_clipped(
                &e.mac,
                98,
                y,
                96,
                if selected { TEXT_COLOR } else { MUTED_COLOR },
                1,
            );
            canvas.draw_text_clipped(&e.vendor, 196, y, 112, color, 1);
        }
        draw_scroll_indicator(
            canvas,
            8,
            list_top,
            304,
            Self::visible_rows() as i32 * row_h,
            self.scroll.has_above(),
            self.scroll.has_below(),
            ACCENT_COLOR,
        );
        canvas.draw_text_clipped(
            "A/START: reescanear",
            8,
            CONTENT_BOTTOM - 10,
            304,
            MUTED_COLOR,
            1,
        );
    }

    fn close(&mut self, _processes: &mut ProcessManager) {
        self.stop_scan();
    }
}

fn run_arp_scan(stop: &AtomicBool) -> WorkerMsg {
    if stop.load(Ordering::SeqCst) {
        return WorkerMsg::Error("Cancelado.".into());
    }

    // Only real `arp-scan` output is shown. No cached/test neighbours.
    match run_arp_scan_cmd(stop, false) {
        Ok(entries) => WorkerMsg::Done(entries),
        Err(err) if err.kind == ScanErrKind::Permission => {
            if stop.load(Ordering::SeqCst) {
                return WorkerMsg::Error("Cancelado.".into());
            }
            // The service runs as root; this covers manual runs without sudo.
            match run_arp_scan_cmd(stop, true) {
                Ok(entries) => WorkerMsg::Done(entries),
                Err(e2) => WorkerMsg::Error(format!(
                    "arp-scan sin permisos: {}. Ejecuta como root o con sudo.",
                    truncate(&e2.message, 80)
                )),
            }
        }
        Err(err) => WorkerMsg::Error(err.message),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanErrKind {
    NotFound,
    Permission,
    Other,
}

struct ScanErr {
    kind: ScanErrKind,
    message: String,
}

fn run_arp_scan_cmd(stop: &AtomicBool, use_sudo: bool) -> Result<Vec<ArpEntry>, ScanErr> {
    if stop.load(Ordering::SeqCst) {
        return Err(ScanErr {
            kind: ScanErrKind::Other,
            message: "Cancelado.".into(),
        });
    }
    let output = if use_sudo {
        Command::new("sudo")
            .args(["-n", "arp-scan", "--localnet", "-q"])
            .output()
    } else {
        Command::new("arp-scan").args(["--localnet", "-q"]).output()
    };
    let output = match output {
        Ok(o) => o,
        Err(e) => {
            return Err(ScanErr {
                kind: ScanErrKind::NotFound,
                message: format!("No se pudo ejecutar arp-scan: {e}"),
            });
        }
    };
    if stop.load(Ordering::SeqCst) {
        return Err(ScanErr {
            kind: ScanErrKind::Other,
            message: "Cancelado.".into(),
        });
    }
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let err_l = err.to_ascii_lowercase();
        let kind = if err_l.contains("permission")
            || err_l.contains("operation not permitted")
            || err_l.contains("must be root")
            || err_l.contains("superuser")
        {
            ScanErrKind::Permission
        } else {
            ScanErrKind::Other
        };
        let msg = if err.trim().is_empty() {
            format!(
                "arp-scan fallo (codigo {}).",
                output.status.code().unwrap_or(-1)
            )
        } else {
            format!("arp-scan: {}", truncate(err.trim(), 120))
        };
        return Err(ScanErr { kind, message: msg });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = parse_arp_scan(&stdout);
    entries.sort_by_key(|a| ip_sort_key(&a.ip));
    Ok(entries)
}

fn parse_arp_scan(output: &str) -> Vec<ArpEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("Interface:")
            || line.starts_with("Starting ")
            || line.starts_with("Ending ")
            || line.contains("packets received")
            || line.starts_with("WARNING")
        {
            continue;
        }
        // Typical: 192.168.1.1\t00:11:22:33:44:55\tVendor Inc.
        // Some builds pad with spaces instead of tabs, so split on whitespace.
        let mut parts = line.split_whitespace();
        let Some(ip) = parts.next() else { continue };
        let Some(mac) = parts.next() else { continue };
        if !looks_like_ipv4(ip) || !looks_like_mac(mac) {
            continue;
        }
        let vendor = parts.collect::<Vec<_>>().join(" ");
        entries.push(ArpEntry {
            ip: ip.to_string(),
            mac: mac.replace('-', ":").to_uppercase(),
            vendor: if vendor.is_empty() {
                "Desconocido".to_string()
            } else {
                truncate(&vendor, 24).to_string()
            },
        });
    }
    entries
}

fn looks_like_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
}

fn looks_like_mac(s: &str) -> bool {
    let normalized = s.replace('-', ":");
    let parts: Vec<&str> = normalized.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn ip_sort_key(ip: &str) -> [u8; 4] {
    let mut out = [0u8; 4];
    for (i, part) in ip.split('.').take(4).enumerate() {
        out[i] = part.parse().unwrap_or(0);
    }
    out
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        &s[..FloorCharBoundary::floor_char_boundary(s, max)]
    }
}

trait FloorCharBoundary {
    fn floor_char_boundary(&self, index: usize) -> usize;
}
impl FloorCharBoundary for str {
    fn floor_char_boundary(&self, index: usize) -> usize {
        if index >= self.len() {
            return self.len();
        }
        let mut i = index;
        while i > 0 && !self.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arp_scan_output() {
        let out = "Interface: wlan0, type: EN10MB, MAC: aa:bb:cc:dd:ee:ff, IPv4: 192.168.1.10\n\
Starting arp-scan 1.10.0\n\
192.168.1.1\t11:22:33:44:55:66\tRouter Vendor\n\
192.168.1.20\taa:bb:cc:dd:ee:01\tPhone Inc\n\
192.168.1.30    aa-bb-cc-dd-ee-02    Space Vendor\n\
3 packets received by filter, 0 packets dropped\n";
        let entries = parse_arp_scan(out);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].ip, "192.168.1.1");
        assert_eq!(entries[0].mac, "11:22:33:44:55:66");
        assert_eq!(entries[2].mac, "AA:BB:CC:DD:EE:02");
        assert_eq!(entries[2].vendor, "Space Vendor");
    }
}
