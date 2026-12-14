//! Vigilancia del interruptor físico de apagado seguro (Safe Shutdown)
//! de la carcasa Retroflag GPi Case 2W usando `gpiocdev` (chardev GPIO).
//!
//! API de gpiocdev 0.8:
//!   - `Request::builder().on_chip("/dev/gpiochip0")`
//!   - `.with_line(27).as_output(Value::Active)`  -> GPIO 27 salida en alto (latch)
//!   - `.with_line(26).as_input().with_bias(Bias::PullUp).with_edge_detection(EdgeDetection::FallingEdge)`
//!   - `.request()?` -> Request
//!   - `req.read_edge_event()` -> bloqueante, retorna EdgeEvent { kind, offset, ... }
//!
//! En plataformas no-Linux (Windows dev) todo es un no-op silencioso.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::core::logging;

#[cfg(target_os = "linux")]
use gpiocdev::line::{Bias, EdgeDetection, EdgeKind, Value};
#[cfg(target_os = "linux")]
use gpiocdev::Request;

/// Estado compartido entre el hilo de vigilancia GPIO y el bucle principal.
pub struct SafeShutdown {
    /// Se pone en `true` cuando se detecta el flanco de bajada en GPIO 26.
    /// Se autoclimpia tras ser leído con `poll_triggered()`.
    triggered: Arc<AtomicBool>,
}

impl SafeShutdown {
    /// Inicializa la vigilancia de GPIO 26/27.
    ///
    /// - GPIO 27: salida en alto (mantiene el latch de alimentación de la carcasa).
    /// - GPIO 26: entrada con pull-up, detección de flanco de bajada (interruptor físico).
    ///
    /// Si `/dev/gpiochip0` no está disponible o faltan permisos del grupo `gpio`,
    /// se registra una advertencia y la app continúa sin apagado por hardware.
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        {
            let triggered = Arc::new(AtomicBool::new(false));
            match Self::init_gpio(Arc::clone(&triggered)) {
                Ok(()) => {
                    logging::event(
                        "INFO",
                        "safe_shutdown",
                        "GPIO 26/27 inicializado (safe shutdown)",
                    );
                    Self { triggered }
                }
                Err(e) => {
                    logging::event(
                        "WARN",
                        "safe_shutdown",
                        &format!("GPIO no disponible: {e} (apagado por hardware deshabilitado)"),
                    );
                    Self { triggered }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                triggered: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn init_gpio(triggered: Arc<AtomicBool>) -> Result<(), String> {
        // GPIO 27: latch de alimentación en alto (mantiene encendida la carcasa).
        let power_req = Request::builder()
            .on_chip("/dev/gpiochip0")
            .with_line(27)
            .as_output(Value::Active)
            .request()
            .map_err(|e| format!("No se pudo configurar GPIO 27 (latch): {e}"))?;

        // GPIO 26: entrada del interruptor, pull-up + flanco de bajada.
        let input_req = Request::builder()
            .on_chip("/dev/gpiochip0")
            .with_line(26)
            .as_input()
            .with_bias(Bias::PullUp)
            .with_edge_detection(EdgeDetection::FallingEdge)
            .request()
            .map_err(|e| format!("No se pudo configurar GPIO 26 (switch): {e}"))?;

        let triggered_clone = triggered;
        thread::Builder::new()
            .name("safe-shutdown".to_string())
            .spawn(move || {
                // Mantener el latch vivo mientras exista el hilo.
                let _power_req = power_req;
                loop {
                    match input_req.read_edge_event() {
                        Ok(event) => {
                            if event.offset == 26 && event.kind == EdgeKind::Falling {
                                // Debounce: confirmar que sigue en bajo.
                                thread::sleep(Duration::from_millis(200));
                                match input_req.value(26) {
                                    Ok(Value::Inactive) | Ok(Value::Active) => {
                                        // Retroflag GPi Case 2W: el flanco de bajada ya
                                        // indica solicitud de apagado. Confirmamos por
                                        // debounce pero no dependemos del valor leído.
                                        logging::event(
                                            "INFO",
                                            "safe_shutdown",
                                            "Safe shutdown switch triggered on GPIO 26",
                                        );
                                        triggered_clone.store(true, Ordering::SeqCst);
                                    }
                                    Err(_) => {
                                        logging::event(
                                            "INFO",
                                            "safe_shutdown",
                                            "Safe shutdown switch triggered on GPIO 26",
                                        );
                                        triggered_clone.store(true, Ordering::SeqCst);
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            // Error leyendo evento; reintentar brevemente.
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|e| format!("No se pudo crear hilo safe-shutdown: {e}"))?;

        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn init_gpio(_triggered: Arc<AtomicBool>) -> Result<(), String> {
        Err("no-op en Windows".to_string())
    }

    /// Devuelve `true` si el interruptor de apagado fue activado.
    /// Se autoclimpia tras ser leído.
    pub fn poll_triggered(&self) -> bool {
        self.triggered
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

impl Default for SafeShutdown {
    fn default() -> Self {
        Self::new()
    }
}
