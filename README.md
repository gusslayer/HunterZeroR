# HunterZero-Rust

Portable diagnostics UI for **GPi Case 2W + Raspberry Pi Zero W v1.1** (PiOS Lite 32-bit, `armhf`), v0.2.0.

## Architecture

- **Software render**: `gfx::Canvas` 320×240, escalado 2× nearest-neighbor a 640×480.
- **Linux backend**: `/dev/fb0` (fbdev/KMS-DPI) + evdev (`/dev/input/event*`).
- **Windows backend**: GDI, solo para desarrollo.
- UI y módulos 100% Rust, dependencias ligeras.

## Native Modules (`src/modules/`)

| ID | Función |
|---|---|
| `arp_scan` | Escanea LAN con arp-scan y muestra IP, MAC y fabricante |
| `bleeding` | Bluetooth LE / BR-EDR scan, enum, DeAuth acotado |
| `logs` | Visor on-device de `logs/app.log` y `logs/commands/latest.log` |
| `nmap` | TCP connect scan acotado con NSE opcional |
| `nslookup` | DNS lookup interactivo (A/AAAA) |
| `ping` | ICMP echo manual |
| `proc_monitor` | Lista de procesos por CPU |
| `system_monitor` | CPU/RAM/temp/IP/Wi-Fi/batería/disco/reloj |
| `update` | Ejecuta `deploy/update.sh` y muestra salida |
| `wifi_connect` | Escanea y conecta a redes Wi-Fi usando nmcli |
| `wifi_survey` | Descubre SSID, selecciona uno y mide señal/curva en tiempo real |
| `radar` | Radar ADS-B tactico alrededor de Asuncion con zoom y lock-on. |
| `sat_pass` | Monitor y radar celeste de satelites (ISS, NOAA, METEOR) con SGP4. |
| `power` | Apagar o reiniciar el sistema desde la UI. |

## Assets

- `assets/icons/`: iconos PNG (`add`, `alert`, `battery`, `bleeding`, `bluetooth`, `config`, `exit`, `file`, `folder`, `help`, `info`, `menu`, `nmap`, `nslookup`, `ping`, `proc_monitor`, `search`, `settings`, `success`, `system_monitor`, `update`, `warning`, `wifi`, entre otros).
- `assets/fonts/PressStart2P-Regular.ttf`.

## Docs

- [`DESIGN.md`](DESIGN.md): sistema visual, layout, componentes y reglas UI.
- [`AGENTS.md`](AGENTS.md): contrato de módulos, input, logging, procesos no bloqueantes, gatekeeper.

## Structure

```text
.
├── .gitignore
├── AGENTS.md
├── Cargo.lock
├── Cargo.toml
├── DESIGN.md
├── README.md
├── assets/
│   ├── fonts/
│   └── icons/
├── deploy/
│   ├── config.txt
│   ├── deps.sh
│   ├── install.sh
│   └── update.sh
└── src/
    ├── core/        # input, font, logging, plugins, process_manager, state, system_stats, ui, validation
    ├── gfx.rs       # canvas 320x240
    ├── main.rs      # loop, menú, backend
    ├── modules/     # 13 ToolScreen modules
    ├── platform/    # linux fbdev+evdev, windows gdi
    └── theme.rs     # colores y layout
```

## Toolchain

Requisitos mínimos: Rust stable 1.75+ con `rustfmt` y `clippy`.

```bash
# Linux / Raspberry Pi OS
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
source "$HOME/.cargo/env"
rustup component add rustfmt clippy

# Dependencias de compilación y runtime en PiOS
sudo apt-get update
sudo apt-get install -y build-essential pkg-config file \
  bluez iw rfkill alsa-utils raspi-utils
```

En Windows (desarrollo) instala **Visual Studio Build Tools** con la carga de trabajo
“Desarrollo para el escritorio con C++” (aporta `link.exe`), o usa WSL/Pi para el
gatekeeper completo.

## Build

```bash
cargo fmt --all -- --check
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

## Detalles de implementación

### Voltaje del firmware (`get_throttled`)
La Pi Zero W v1.1 no tiene *fuel gauge* por I2C ni `/sys/class/power_supply/BAT*`. El estado de voltaje se lee del firmware de Raspberry Pi mediante `/sys/devices/platform/soc/soc:firmware/get_throttled` (con fallback a `vcgencmd get_throttled`):
- `0x0`: `VOLT: OK` (blanco/normal).
- Bit 0 activo: `LOW VOLT` (naranja, bajo voltaje ahora).
- Bit 16 activo: `VOLT WARN` (naranja, bajo voltaje desde el arranque).
Se muestra tanto en el HUD superior como en el módulo `system_monitor`.

### Apagado seguro por GPIO (GPi Case 2W)
El interruptor físico de la carcasa se vigila en Rust puro con `gpiocdev` sobre `/dev/gpiochip0`:
- **GPIO 27**: salida en alto, mantiene el latch de alimentación mientras la app está activa.
- **GPIO 26**: entrada con pull-up, detección de flanco de bajada (0% CPU en reposo).
Al detectar el flanco (confirmado tras 200 ms de debounce), se muestra `"APAGADO SEGURO..."` en pantalla y se ejecuta `systemctl poweroff` (o `shutdown -h now`).

El instalador (`deploy/install.sh`) agrega el usuario al grupo `gpio`, configura `sudoers` para `poweroff` sin contraseña y deshabilita cualquier servicio legacy de apagado para evitar conflicto en `/dev/gpiochip0`.

### Módulo `sat_pass` (Monitor y Radar Celeste)
Propagación orbital con `sgp4` y TLEs de CelesTrak. Observador por defecto: Asunción, Paraguay.
- Skyplot con círculos de 0°/30°/60° de elevación y marcas cardinales.
- Marcador en tiempo real del satélite seleccionado.
- Telemetría: AZ, EL, rango, próximo pase (AOS/LOS, elevación máxima, frecuencia de bajada).
- Controles: Up/Down cambiar satélite, Left/Right simular tiempo (±5 min), A saltar al AOS, START sincronizar TLEs, B volver.
- TLEs embebidos (ISS, NOAA 15/18/19, METEOR-M2) como fallback offline.