//! Nmap module: bounded TCP scan with selectable flags that can be concatenated.

use crate::core::input::Action;
use crate::core::process_manager::{ProcessManager, MAX_COMMAND_TIMEOUT_SECONDS};
use crate::core::system_stats::SystemStats;
use crate::core::ui::{
    draw_frame, draw_help, draw_row, draw_scroll_indicator, help_capacity, EditResult, HelpSection,
    Ipv4Editor, ScrollState,
};
use crate::core::validation::parse_ipv4;
use crate::gfx::{wrap_text, Canvas};
use crate::theme::*;

use super::{Outcome, ToolScreen};

const PORT_COUNTS: &[u32] = &[20, 50, 100];

#[derive(Clone, Copy)]
struct NmapOpt {
    flag: &'static str,
    desc: &'static str,
}

const NMAP_OPTIONS: &[NmapOpt] = &[
    NmapOpt {
        flag: "-sV",
        desc: "Version de servicios",
    },
    NmapOpt {
        flag: "-sC",
        desc: "Scripts NSE default",
    },
    NmapOpt {
        flag: "--script vuln",
        desc: "Scripts NSE vuln",
    },
    NmapOpt {
        flag: "--script safe",
        desc: "Scripts NSE safe",
    },
    NmapOpt {
        flag: "-O",
        desc: "Detectar SO (root)",
    },
    NmapOpt {
        flag: "--reason",
        desc: "Motivo del puerto",
    },
    NmapOpt {
        flag: "-v",
        desc: "Salida verbose",
    },
    NmapOpt {
        flag: "-T4",
        desc: "Timing agresivo T4",
    },
];

static HELP: &[HelpSection] = &[
    HelpSection {
        heading: "CONFIGURAR",
        paragraphs: &[
            "IP DESTINO: editor IPv4 con D-pad.",
            "PUERTOS TCP: elige 20, 50 o 100 puertos comunes.",
        ],
    },
    HelpSection {
        heading: "OPCIONES",
        paragraphs: &[
            "En OPCIONES NMAP: A marca/desmarca, Up/Down navega.",
            "Las opciones se concatenan al comando; usa solo equipos autorizados.",
        ],
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Settings,
    EditTarget,
    Options,
    Confirm,
    Running,
    Result,
    Help,
}

pub struct NmapScreen {
    phase: Phase,
    selected: usize,
    target: Ipv4Editor,
    port_count: u32,
    option_toggles: Vec<bool>,
    option_cursor: usize,
    option_scroll: ScrollState,
    help_scroll: ScrollState,
    result_scroll: ScrollState,
}

impl NmapScreen {
    pub fn new() -> Self {
        Self {
            phase: Phase::Settings,
            selected: 0,
            target: Ipv4Editor::new("192.168.1.1"),
            port_count: 20,
            option_toggles: vec![false; NMAP_OPTIONS.len()],
            option_cursor: 0,
            option_scroll: ScrollState::new(options_capacity()),
            help_scroll: ScrollState::new(help_capacity()),
            result_scroll: ScrollState::new(result_capacity()),
        }
    }

    fn rows() -> &'static [&'static str] {
        &[
            "IP DESTINO",
            "PUERTOS TCP",
            "OPCIONES NMAP",
            "INICIAR NMAP",
            "AYUDA",
            "VOLVER",
        ]
    }

    fn selected_options_summary(&self) -> String {
        let flags: Vec<&str> = NMAP_OPTIONS
            .iter()
            .zip(self.option_toggles.iter())
            .filter_map(|(opt, on)| if *on { Some(opt.flag) } else { None })
            .collect();
        if flags.is_empty() {
            "ninguna".to_string()
        } else {
            flags.join(" ")
        }
    }

    fn start_command(&mut self, processes: &mut ProcessManager) {
        let address = self.target.address();
        let flags: Vec<&str> = NMAP_OPTIONS
            .iter()
            .zip(self.option_toggles.iter())
            .filter_map(|(opt, on)| if *on { Some(opt.flag) } else { None })
            .collect();
        let command = match build_nmap_command(&address, self.port_count, &flags) {
            Ok(cmd) => cmd,
            Err(error) => {
                processes.message = error;
                self.phase = Phase::Result;
                return;
            }
        };
        let label = format!("Nmap {}", address);
        if processes.start_command(&label, &command, MAX_COMMAND_TIMEOUT_SECONDS) {
            self.result_scroll = ScrollState::new(result_capacity());
            self.phase = Phase::Running;
        } else {
            self.phase = Phase::Result;
        }
    }

    fn handle_settings(&mut self, action: Action, processes: &mut ProcessManager) -> Outcome {
        let rows = Self::rows();
        match action {
            Action::Up => {
                self.selected = (self.selected + rows.len() - 1) % rows.len();
            }
            Action::Down => {
                self.selected = (self.selected + 1) % rows.len();
            }
            Action::Left | Action::Right => {
                if self.selected == 1 {
                    let step = if action == Action::Right { 1i32 } else { -1i32 };
                    let idx = PORT_COUNTS
                        .iter()
                        .position(|v| *v == self.port_count)
                        .unwrap_or(0) as i32;
                    let count = PORT_COUNTS.len() as i32;
                    let next = ((idx + step) % count + count) % count;
                    self.port_count = PORT_COUNTS[next as usize];
                }
            }
            Action::Open | Action::Start => match self.selected {
                0 => {
                    self.target.begin();
                    self.phase = Phase::EditTarget;
                }
                2 => {
                    self.option_scroll = ScrollState::new(options_capacity());
                    self.option_scroll
                        .update(NMAP_OPTIONS.len(), Some(self.option_cursor));
                    self.phase = Phase::Options;
                }
                3 => {
                    if action == Action::Start {
                        self.start_command(processes);
                    } else {
                        self.phase = Phase::Confirm;
                    }
                }
                4 => {
                    self.help_scroll.reset(help_capacity());
                    self.phase = Phase::Help;
                }
                5 => return Outcome::Close,
                _ => {}
            },
            Action::Back => return Outcome::Close,
            _ => {}
        }
        Outcome::Stay
    }

    fn handle_options(&mut self, action: Action) {
        match action {
            Action::Up => {
                self.option_scroll.move_by(-1);
                self.option_cursor = self.option_scroll.selected;
            }
            Action::Down => {
                self.option_scroll.move_by(1);
                self.option_cursor = self.option_scroll.selected;
            }
            Action::Open | Action::Start => {
                if let Some(slot) = self.option_toggles.get_mut(self.option_cursor) {
                    *slot = !*slot;
                }
            }
            Action::Back => {
                self.phase = Phase::Settings;
            }
            _ => {}
        }
    }

    fn draw_settings(&self, canvas: &mut Canvas) {
        canvas.fill_rect(
            0,
            CONTENT_TOP,
            SCREEN_WIDTH as i32,
            CONTENT_HEIGHT,
            BG_COLOR,
        );
        let rows = Self::rows();
        let mut y = 32i32;
        for (index, label) in rows.iter().enumerate() {
            let value = match index {
                0 => self.target.address(),
                1 => self.port_count.to_string(),
                2 => self.selected_options_summary(),
                _ => String::new(),
            };
            if index == 2 {
                let selected = index == self.selected;
                if selected {
                    canvas.fill_rect(12, y, 296, 17, SELECTED_BG);
                    canvas.stroke_rect(12, y, 296, 17, ACCENT_COLOR);
                    canvas.fill_rect(12, y, 3, 17, ACCENT_COLOR);
                }
                let text_y = y + 4;
                canvas.draw_text_clipped(label, 19, text_y, 108, TEXT_COLOR, 1);
                canvas.draw_text_clipped(
                    &value.to_ascii_uppercase(),
                    130,
                    text_y,
                    160,
                    ACCENT_COLOR,
                    1,
                );
                if selected {
                    canvas.draw_text(">", 296, text_y, ACCENT_COLOR, 1);
                }
            } else {
                draw_row(
                    canvas,
                    12,
                    y,
                    296,
                    17,
                    label,
                    &value,
                    index == self.selected,
                    None,
                );
            }
            y += 19;
        }

        let help_y = y + 2;
        let available_h = CONTENT_BOTTOM - 2 - help_y;
        if available_h >= 28 {
            let help_h = available_h.clamp(28, 56);
            draw_frame(
                canvas,
                10,
                help_y,
                300,
                help_h,
                GRID_COLOR,
                Some(PANEL_COLOR),
            );
            canvas.draw_text("OPCIONES ACTIVAS", 16, help_y + 4, ACCENT_COLOR, 1);
            let summary = self.selected_options_summary();
            let max_lines = ((help_h - 16) / 11).max(1) as usize;
            for (i, line) in wrap_text(&summary, 34).iter().take(max_lines).enumerate() {
                canvas.draw_text(line, 16, help_y + 15 + i as i32 * 11, TEXT_COLOR, 1);
            }
        }
    }

    fn draw_options(&mut self, canvas: &mut Canvas) {
        canvas.fill_rect(
            0,
            CONTENT_TOP,
            SCREEN_WIDTH as i32,
            CONTENT_HEIGHT,
            BG_COLOR,
        );
        canvas.draw_text("OPCIONES NMAP (A=toggle)", 12, 34, ACCENT_COLOR, 1);

        let list_top = 48i32;
        let row_h = 18i32;
        let cap = options_capacity();
        self.option_scroll.update(NMAP_OPTIONS.len(), Some(cap));

        for (row, idx) in (self.option_scroll.first()..self.option_scroll.last()).enumerate() {
            let opt = &NMAP_OPTIONS[idx];
            let y = list_top + row as i32 * row_h;
            let selected = idx == self.option_cursor;
            let on = self.option_toggles.get(idx).copied().unwrap_or(false);
            if selected {
                canvas.fill_rect(8, y - 1, 304, row_h, SELECTED_BG);
                canvas.stroke_rect(8, y - 1, 304, row_h, ACCENT_COLOR);
            }
            let marker = if on { "[X]" } else { "[ ]" };
            let flag_color = if selected {
                ACCENT_COLOR
            } else if on {
                TEXT_COLOR
            } else {
                MUTED_COLOR
            };
            let desc_color = if selected || on {
                TEXT_COLOR
            } else {
                MUTED_COLOR
            };
            canvas.draw_text_clipped(
                &format!("{marker} {}", opt.flag),
                12,
                y + 2,
                126,
                flag_color,
                1,
            );
            canvas.draw_text_clipped(opt.desc, 142, y + 2, 166, desc_color, 1);
        }

        draw_scroll_indicator(
            canvas,
            8,
            list_top - 1,
            304,
            cap as i32 * row_h,
            self.option_scroll.has_above(),
            self.option_scroll.has_below(),
            ACCENT_COLOR,
        );

        canvas.draw_text_clipped(
            "B: volver   A/START: marcar",
            12,
            CONTENT_BOTTOM - 12,
            296,
            MUTED_COLOR,
            1,
        );
    }
}

fn options_capacity() -> usize {
    ((CONTENT_BOTTOM - 12 - 48) / 18).max(1) as usize
}

fn result_capacity() -> usize {
    ((CONTENT_BOTTOM - 11 - 54) / 14).max(1) as usize
}

impl Default for NmapScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolScreen for NmapScreen {
    fn title(&self) -> &str {
        "NMAP TCP"
    }

    fn handle(&mut self, action: Action, processes: &mut ProcessManager) -> Outcome {
        match self.phase {
            Phase::Settings => self.handle_settings(action, processes),
            Phase::EditTarget => {
                if let Some(EditResult::Saved | EditResult::Cancelled) =
                    self.target.handle(action.as_open())
                {
                    self.phase = Phase::Settings;
                }
                Outcome::Stay
            }
            Phase::Options => {
                self.handle_options(action);
                Outcome::Stay
            }
            Phase::Confirm => {
                match action {
                    Action::Back => self.phase = Phase::Settings,
                    Action::Open | Action::Start => self.start_command(processes),
                    _ => {}
                }
                Outcome::Stay
            }
            Phase::Running => {
                if action == Action::Back {
                    processes.stop();
                    self.phase = Phase::Result;
                }
                Outcome::Stay
            }
            Phase::Result => match action {
                Action::Up => {
                    self.result_scroll.move_by(-1);
                    Outcome::Stay
                }
                Action::Down => {
                    self.result_scroll.move_by(1);
                    Outcome::Stay
                }
                Action::Open | Action::Start => {
                    self.phase = Phase::Settings;
                    Outcome::Stay
                }
                Action::Back => Outcome::Close,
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
                Action::Open | Action::Start => {
                    self.phase = Phase::Settings;
                    Outcome::Stay
                }
                Action::Back => Outcome::Close,
                _ => Outcome::Stay,
            },
        }
    }

    fn sync(&mut self, processes: &mut ProcessManager) {
        if self.phase == Phase::Running && !processes.is_running() {
            self.phase = Phase::Result;
            self.result_scroll = ScrollState::new(result_capacity());
            self.result_scroll
                .update(processes.output.lines().count(), None);
        }
    }

    fn draw(&mut self, canvas: &mut Canvas, processes: &ProcessManager, _stats: &SystemStats) {
        match self.phase {
            Phase::Settings => self.draw_settings(canvas),
            Phase::EditTarget => self.target.draw(canvas),
            Phase::Options => self.draw_options(canvas),
            Phase::Help => draw_help(canvas, HELP, &mut self.help_scroll),
            Phase::Confirm => {
                canvas.fill_rect(
                    0,
                    CONTENT_TOP,
                    SCREEN_WIDTH as i32,
                    CONTENT_HEIGHT,
                    BG_COLOR,
                );
                let lines = [
                    format!("Destino: {}", self.target.address()),
                    format!("Puertos TCP: {}", self.port_count),
                    format!("Opciones: {}", self.selected_options_summary()),
                    "Solo equipos propios o autorizados.".to_string(),
                    "A: ejecutar    B: cancelar".to_string(),
                ];
                let mut y = 36i32;
                let last = lines.len().saturating_sub(1);
                for (i, line) in lines.iter().enumerate() {
                    let color = if i == last { ACCENT_COLOR } else { TEXT_COLOR };
                    for wrapped in wrap_text(line, 34) {
                        if y < CONTENT_BOTTOM - 10 {
                            canvas.draw_text_clipped(&wrapped, 16, y, 288, color, 1);
                        }
                        y += 12;
                    }
                    y += 2;
                }
            }
            Phase::Running => {
                canvas.fill_rect(
                    0,
                    CONTENT_TOP,
                    SCREEN_WIDTH as i32,
                    CONTENT_HEIGHT,
                    BG_COLOR,
                );
                canvas.draw_text_clipped("NMAP EN CURSO", 16, 38, 288, TEXT_COLOR, 1);
                canvas.draw_text_clipped(
                    &format!("OBJETIVO: {}", self.target.address()),
                    16,
                    58,
                    288,
                    ACCENT_COLOR,
                    1,
                );
                canvas.draw_text_clipped(&processes.message, 16, 78, 288, MUTED_COLOR, 1);
            }
            Phase::Result => {
                canvas.fill_rect(
                    0,
                    CONTENT_TOP,
                    SCREEN_WIDTH as i32,
                    CONTENT_HEIGHT,
                    BG_COLOR,
                );
                canvas.draw_text_clipped(&processes.message, 16, 36, 288, ACCENT_COLOR, 1);
                let lines: Vec<&str> = processes.output.lines().collect();
                let cap = result_capacity();
                self.result_scroll.update(lines.len(), Some(cap));
                let top = 54i32;
                let row_h = 14i32;
                let first = self.result_scroll.first();
                for (i, line) in lines.iter().skip(first).take(cap).enumerate() {
                    canvas.draw_text_clipped(line, 12, top + i as i32 * row_h, 296, TEXT_COLOR, 1);
                }
                draw_scroll_indicator(
                    canvas,
                    8,
                    top - 1,
                    304,
                    cap as i32 * row_h,
                    self.result_scroll.has_above(),
                    self.result_scroll.has_below(),
                    ACCENT_COLOR,
                );
                canvas.draw_text_clipped(
                    "UP/DOWN: ver   A: configurar   B: salir",
                    12,
                    CONTENT_BOTTOM - 11,
                    296,
                    MUTED_COLOR,
                    1,
                );
            }
        }
    }

    fn close(&mut self, processes: &mut ProcessManager) {
        if self.phase == Phase::Running {
            processes.stop();
        }
    }
}

/// Build a bounded TCP-connect nmap command with allowlisted extra flags.
pub fn build_nmap_command(
    target: &str,
    port_count: u32,
    flags: &[&str],
) -> Result<Vec<String>, String> {
    let octets = parse_ipv4(target)?;
    let address = format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]);
    if !PORT_COUNTS.contains(&port_count) {
        return Err(format!("Los puertos deben ser uno de {:?}.", PORT_COUNTS));
    }

    let allowed: Vec<&str> = NMAP_OPTIONS.iter().map(|o| o.flag).collect();
    for f in flags {
        if !allowed.contains(f) {
            return Err(format!("Opcion Nmap no permitida: {f}"));
        }
    }

    let mut command = vec![
        "nmap".to_string(),
        "-n".to_string(),
        "-Pn".to_string(),
        "-sT".to_string(),
    ];

    if flags.contains(&"-T4") {
        command.push("-T4".to_string());
    } else {
        command.push("-T2".to_string());
    }

    command.push("--top-ports".to_string());
    command.push(port_count.to_string());
    command.push("--open".to_string());
    command.push("--host-timeout".to_string());
    command.push("90s".to_string());

    // Simple flags
    for flag in ["-sV", "-O", "--reason", "-v"] {
        if flags.contains(&flag) {
            command.push(flag.to_string());
        }
    }

    // Scripts: -sC and/or --script vuln,safe
    let mut scripts: Vec<&str> = Vec::new();
    if flags.contains(&"-sC") {
        scripts.push("default");
    }
    for flag in ["--script vuln", "--script safe"] {
        if flags.contains(&flag) {
            if let Some(name) = flag.strip_prefix("--script ") {
                if !scripts.contains(&name) {
                    scripts.push(name);
                }
            }
        }
    }
    if !scripts.is_empty() {
        command.push("--script".to_string());
        command.push(scripts.join(","));
    }

    command.push(address);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nmap_command_base_flags() {
        let command = build_nmap_command("10.0.0.5", 20, &[]).unwrap_or_default();
        assert_eq!(command.first(), Some(&"nmap".to_string()));
        assert!(command.contains(&"-sT".to_string()));
        assert!(command.contains(&"-T2".to_string()));
        assert!(command.contains(&"10.0.0.5".to_string()));
    }

    #[test]
    fn nmap_command_concatenates_options() {
        let command =
            build_nmap_command("10.0.0.5", 50, &["-sV", "-O", "--reason"]).unwrap_or_default();
        assert!(command.contains(&"-sV".to_string()));
        assert!(command.contains(&"-O".to_string()));
        assert!(command.contains(&"--reason".to_string()));
    }

    #[test]
    fn nmap_t4_replaces_t2() {
        let command = build_nmap_command("10.0.0.5", 20, &["-T4"]).unwrap_or_default();
        assert!(command.contains(&"-T4".to_string()));
        assert!(!command.contains(&"-T2".to_string()));
    }

    #[test]
    fn nmap_scripts_are_combined() {
        let command =
            build_nmap_command("10.0.0.5", 20, &["-sC", "--script vuln"]).unwrap_or_default();
        let script_idx = command.iter().position(|s| s == "--script").unwrap();
        let scripts = &command[script_idx + 1];
        assert!(scripts.contains("default"));
        assert!(scripts.contains("vuln"));
    }

    #[test]
    fn nmap_rejects_invalid_targets_or_flags() {
        assert!(build_nmap_command("not-an-ip", 20, &[]).is_err());
        assert!(build_nmap_command("10.0.0.5", 21, &[]).is_err());
        assert!(build_nmap_command("10.0.0.5", 20, &["--evil"]).is_err());
    }
}
