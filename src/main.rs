//! HunterZeroR - software-rendered kiosk UI for the GPi Case 2W.
//!
//! Rendering targets a 320x240 virtual canvas; a platform backend scales it to
//! the physical display (2x nearest neighbour on the 640x480 framebuffer).

mod core;
mod gfx;
mod modules;
mod platform;
mod theme;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::core::input::Action;
use crate::core::plugins::{ModuleCategory, MODULES};
use crate::core::process_manager::ProcessManager;
use crate::core::system_stats::{StatsReader, SystemStats};
use crate::core::ui::{draw_global_footer, draw_global_header, draw_row, ScrollState};
use crate::gfx::Canvas;
use crate::modules::{Outcome, ToolScreen};
use crate::platform::safe_shutdown::SafeShutdown;
use crate::theme::{
    ACCENT_COLOR, BG_COLOR, CONTENT_BOTTOM, CONTENT_HEIGHT, CONTENT_TOP, ERROR_COLOR, FPS,
    MUTED_COLOR, SCREEN_HEIGHT, SCREEN_WIDTH,
};

const MENU_ROW_HEIGHT: i32 = 19;
const MENU_TOP: i32 = CONTENT_TOP + 18;
const ALERT_DURATION: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuFilter {
    All,
    Network,
    System,
}

impl MenuFilter {
    fn label(self) -> &'static str {
        match self {
            MenuFilter::All => "TODAS",
            MenuFilter::Network => "REDES",
            MenuFilter::System => "SISTEMA",
        }
    }
    fn next(self) -> Self {
        match self {
            MenuFilter::All => MenuFilter::Network,
            MenuFilter::Network => MenuFilter::System,
            MenuFilter::System => MenuFilter::All,
        }
    }
    fn prev(self) -> Self {
        match self {
            MenuFilter::All => MenuFilter::System,
            MenuFilter::Network => MenuFilter::All,
            MenuFilter::System => MenuFilter::Network,
        }
    }
}

enum Screen {
    Menu,
    Module(Box<dyn ToolScreen>),
}

fn main() {
    let root = app_root();
    crate::core::logging::init(&root);
    crate::core::logging::event(
        "INFO",
        "app",
        &format!(
            "SESSION START hunterzero-rust v{}",
            env!("CARGO_PKG_VERSION")
        ),
    );

    if let Err(error) = run(&root) {
        crate::core::logging::event("ERROR", "app", &format!("fatal: {error}"));
        std::process::exit(1);
    }

    crate::core::logging::event("INFO", "app", "SESSION END");
}

fn run(root: &Path) -> Result<(), String> {
    let mut backend = platform::create()?;
    crate::core::logging::event(
        "INFO",
        "platform",
        &format!("backend {}", backend.description()),
    );

    let mut canvas = Canvas::new(SCREEN_WIDTH, SCREEN_HEIGHT);
    let mut processes = ProcessManager::new(root);
    let mut stats_reader = StatsReader::new();
    let mut stats: SystemStats = stats_reader.read();

    let mut screen = Screen::Menu;
    let mut menu_filter = MenuFilter::All;
    let mut menu = ScrollState::new(menu_capacity());
    let filtered = filtered_indices(menu_filter);
    menu.update(filtered.len(), None);
    let mut alert: Option<(String, Instant)> = None;
    let mut safe_shutdown = SafeShutdown::new();
    let mut shutting_down = false;

    let frame = Duration::from_nanos(1_000_000_000 / u64::from(FPS.max(1)));
    let mut next_frame = Instant::now();
    let mut next_stats = Instant::now();
    let mut running = true;
    let mut dirty = true;
    let mut last_presented: Vec<u32> = Vec::new();

    while running {
        processes.update();

        // Vigilancia del interruptor físico de apagado seguro (GPIO 26).
        if !shutting_down && safe_shutdown.poll_triggered() {
            shutting_down = true;
            crate::core::logging::event("WARN", "app", "Safe shutdown activado por GPIO 26");
            *alert = Some((
                "APAGADO SEGURO... PULSE B PARA CANCELAR".to_string(),
                Instant::now(),
            ));
        }

        if next_stats.elapsed() >= Duration::from_secs(1) {
            stats = stats_reader.read();
            next_stats = Instant::now();
            dirty = true;
        }

        for action in backend.poll() {
            dirty = true;

            // Manejo de apagado seguro por hardware (GPIO 26).
            if shutting_down {
                match action {
                    Action::Back => {
                        shutting_down = false;
                        *alert = None;
                    }
                    Action::Open | Action::Start => {
                        let _ = crate::core::logging::event(
                            "INFO",
                            "app",
                            "Ejecutando poweroff por GPIO 26",
                        );
                        let _ = processes.stop();
                        let _ = std::process::Command::new("systemctl")
                            .args(["poweroff"])
                            .spawn()
                            .or_else(|_| {
                                std::process::Command::new("shutdown")
                                    .args(["-h", "now"])
                                    .spawn()
                            });
                        running = false;
                    }
                    _ => {}
                }
                continue;
            }

            if action == Action::Quit {
                running = false;
                break;
            }

            if matches!(screen, Screen::Menu) {
                handle_menu(action, &mut menu, &mut menu_filter, &mut screen, root);
            } else {
                let mut close_module = false;
                let mut panic_error = None;
                if let Screen::Module(module) = &mut screen {
                    let result =
                        catch_unwind(AssertUnwindSafe(|| module.handle(action, &mut processes)));
                    match result {
                        Ok(Outcome::Stay) => {}
                        Ok(Outcome::Close) => close_module = true,
                        Err(_) => panic_error = Some("handle"),
                    }
                }
                if let Some(stage) = panic_error {
                    recover_module(&mut screen, &mut processes, &mut alert, stage);
                } else if close_module {
                    if let Screen::Module(module) = &mut screen {
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            module.close(&mut processes);
                        }));
                    }
                    screen = Screen::Menu;
                }
            }
        }

        if let Screen::Module(module) = &mut screen {
            let result = catch_unwind(AssertUnwindSafe(|| {
                module.sync(&mut processes);
            }));
            dirty = true;
            if result.is_err() {
                recover_module(&mut screen, &mut processes, &mut alert, "sync");
            }
        } else if alert.is_some() {
            dirty = true;
        }

        if dirty {
            render(
                &mut canvas,
                &mut screen,
                &menu,
                menu_filter,
                &mut processes,
                &stats,
                &mut alert,
            );
            let pixels = canvas.pixels();
            let should_present = last_presented.is_empty() || last_presented.as_slice() != pixels;
            if should_present {
                if let Err(error) = backend.present(&canvas) {
                    crate::core::logging::event("WARN", "platform", &format!("present: {error}"));
                }
                last_presented.resize(pixels.len(), 0);
                last_presented.copy_from_slice(pixels);
            }
            dirty = false;
        }

        next_frame += frame;
        let now = Instant::now();
        if next_frame > now {
            std::thread::sleep(next_frame - now);
        } else {
            next_frame = now;
        }
    }

    if let Screen::Module(module) = &mut screen {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            module.close(&mut processes);
        }));
    }
    Ok(())
}

fn recover_module(
    screen: &mut Screen,
    processes: &mut ProcessManager,
    alert: &mut Option<(String, Instant)>,
    stage: &str,
) {
    processes.stop();
    crate::core::logging::event("ERROR", "app", &format!("module panic during {stage}"));
    if let Screen::Module(module) = screen {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            module.close(processes);
        }));
    }
    *screen = Screen::Menu;
    *alert = Some((
        "ERROR DE MODULO. VOLVIENDO AL MENU.".to_string(),
        Instant::now(),
    ));
}

fn handle_menu(
    action: Action,
    menu: &mut ScrollState,
    menu_filter: &mut MenuFilter,
    screen: &mut Screen,
    root: &Path,
) {
    let mut filtered = filtered_indices(*menu_filter);
    match action {
        Action::Up => menu.move_by(-1),
        Action::Down => menu.move_by(1),
        Action::Left => {
            *menu_filter = menu_filter.prev();
            filtered = filtered_indices(*menu_filter);
            menu.update(filtered.len(), None);
        }
        Action::Right => {
            *menu_filter = menu_filter.next();
            filtered = filtered_indices(*menu_filter);
            menu.update(filtered.len(), None);
        }
        Action::Open | Action::Start => {
            if let Some(&real_idx) = filtered.get(menu.selected) {
                if let Some(info) = MODULES.get(real_idx) {
                    if let Some(module) = modules::create(info.id, root) {
                        *screen = Screen::Module(module);
                    }
                }
            }
        }
        _ => {}
    }
}

fn render(
    canvas: &mut Canvas,
    screen: &mut Screen,
    menu: &ScrollState,
    menu_filter: MenuFilter,
    processes: &mut ProcessManager,
    stats: &SystemStats,
    alert: &mut Option<(String, Instant)>,
) {
    canvas.clear(BG_COLOR);

    let mut draw_panic = false;
    match screen {
        Screen::Menu => draw_menu(canvas, menu, menu_filter),
        Screen::Module(module) => {
            let result = catch_unwind(AssertUnwindSafe(|| {
                module.draw(canvas, processes, stats);
            }));
            if result.is_err() {
                draw_panic = true;
            }
        }
    }

    if draw_panic {
        recover_module(screen, processes, alert, "draw");
        canvas.fill_rect(
            0,
            CONTENT_TOP,
            SCREEN_WIDTH as i32,
            CONTENT_HEIGHT,
            BG_COLOR,
        );
        draw_menu(canvas, menu, menu_filter);
    }

    draw_alert(canvas, alert);
    // Global HUD always drawn last to prevent corruption/overwrite.
    draw_global_header(canvas, stats);
    draw_global_footer(canvas);
}

fn draw_alert(canvas: &mut Canvas, alert: &mut Option<(String, Instant)>) {
    let Some((message, at)) = alert.as_ref() else {
        return;
    };
    if at.elapsed() > ALERT_DURATION {
        *alert = None;
        return;
    }
    canvas.draw_text_clipped(message, 16, CONTENT_BOTTOM - 14, 288, ERROR_COLOR, 1);
}

fn draw_menu(canvas: &mut Canvas, menu: &ScrollState, filter: MenuFilter) {
    let filtered = filtered_indices(filter);
    let capacity = menu_capacity();
    let first = menu.offset;
    let last = (first + capacity).min(filtered.len());
    // Draw filter label
    canvas.draw_text_clipped(
        &format!("GRUPO: {} (< >)", filter.label()),
        10,
        CONTENT_TOP + 2,
        220,
        ACCENT_COLOR,
        1,
    );
    for (row, fidx) in (first..last).enumerate() {
        if let Some(&real_idx) = filtered.get(fidx) {
            let info = &MODULES[real_idx];
            let y = MENU_TOP + row as i32 * MENU_ROW_HEIGHT;
            draw_row(
                canvas,
                10,
                y,
                SCREEN_WIDTH as i32 - 20,
                MENU_ROW_HEIGHT - 2,
                info.name,
                info.description,
                fidx == menu.selected,
                Some(info.icon),
            );
        }
    }
    if filtered.is_empty() {
        canvas.draw_text_clipped("SIN MODULOS", 10, MENU_TOP + 10, 300, MUTED_COLOR, 1);
    }
    canvas.draw_text(
        &format!(
            "{}/{}",
            menu.selected.saturating_add(1),
            filtered.len().max(1)
        ),
        SCREEN_WIDTH as i32 - 48,
        CONTENT_TOP + 2,
        MUTED_COLOR,
        1,
    );
}

fn filtered_indices(filter: MenuFilter) -> Vec<usize> {
    MODULES
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let ok = match filter {
                MenuFilter::All => true,
                MenuFilter::Network => m.category == ModuleCategory::Network,
                MenuFilter::System => m.category == ModuleCategory::System,
            };
            if ok {
                Some(i)
            } else {
                None
            }
        })
        .collect()
}

fn menu_capacity() -> usize {
    (((CONTENT_BOTTOM - MENU_TOP) / MENU_ROW_HEIGHT).max(1)) as usize
}

fn app_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
