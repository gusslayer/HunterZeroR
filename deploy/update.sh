#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

log()  { echo "[HunterZero] $*"; }
warn() { echo "[HunterZero][WARN] $*" >&2; }
trap 'rc=$?; warn "Actualización falló (línea ${BASH_LINENO[0]:-?}, rc=$rc). Revisa logs/commands/latest.log o ejecuta: sudo bash deploy/update.sh --force"; exit $rc' ERR

for cmd in iw rfkill bluetoothctl aplay; do
  command -v "$cmd" >/dev/null 2>&1 || warn "Falta comando runtime: $cmd (ejecuta: sudo bash deploy/deps.sh)"
done
for cmd in arp-scan nmap curl; do
  command -v "$cmd" >/dev/null 2>&1 || warn "Falta comando de red: $cmd (se intentará instalar durante la actualización)"
done

log "Actualizando repositorio..."
git config --global --add safe.directory "$ROOT_DIR" 2>/dev/null || true
BEFORE="$(git rev-parse HEAD 2>/dev/null || echo none)"
git pull --ff-only || warn "git pull falló; se continúa con la versión local."
AFTER="$(git rev-parse HEAD 2>/dev/null || echo none)"

FORCE_BUILD=0
if [[ "${1:-}" == "--force" || "${1:-}" == "-f" ]]; then
  FORCE_BUILD=1
  log "Forzando compilación (--force)."
fi

NEED_BUILD=1
if [[ "$BEFORE" == "$AFTER" && "$FORCE_BUILD" -eq 0 ]]; then
  log "Sin cambios git ($AFTER). Se verificará binario/configuración/servicio."
  NEED_BUILD=0
else
  if [[ "$BEFORE" != "$AFTER" ]]; then
    log "Cambios detectados: $BEFORE -> $AFTER"
  fi
  log "Compilando nueva versión..."
fi

if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
  SUDO=""
else
  SUDO="sudo"
fi

# Dependencias del sistema necesarias para compilar y para el apagado seguro GPIO.
# build-essential / pkg-config: requeridos por crates con build scripts (sgp4, ureq, etc.).
# gpiod: herramientas gpioset/gpiomon y acceso a /dev/gpiochip0 para safe shutdown.
for cmd_pkg in build-essential pkg-config gpiod; do
  cmd_name="$cmd_pkg"
  case "$cmd_pkg" in
    build-essential) cmd_name="make" ;;
    pkg-config) cmd_name="pkg-config" ;;
    gpiod) cmd_name="gpioset" ;;
  esac
  if ! command -v "$cmd_name" >/dev/null 2>&1; then
    log "Instalando dependencia del sistema faltante: $cmd_pkg"
    $SUDO apt-get install -y --no-install-recommends "$cmd_pkg" >/dev/null 2>&1 ||
      warn "No se pudo instalar $cmd_pkg; la compilación o el apagado GPIO podrían fallar."
  fi
done

# arp-scan/Nmap are used by the LAN scanner; install them if an older image
# did not have them so the module never fails with "No such file or directory".
for cmd in arp-scan nmap curl; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    log "Instalando dependencia de red faltante: $cmd"
    $SUDO apt-get install -y --no-install-recommends "$cmd" >/dev/null 2>&1 ||
      warn "No se pudo instalar $cmd; el escaneo LAN usará el método alternativo."
  fi
done

BIN_SRC="$ROOT_DIR/target/release/hunterzero-rust"
BIN_DST="/usr/local/bin/hunterzero-rust"
SERVICE_NAME="hunterzero.service"
SERVICE_FILE="/etc/systemd/system/${SERVICE_NAME}"

if [[ "$NEED_BUILD" -eq 0 && ! -f "$BIN_DST" ]]; then
  log "No hay binario instalado; se forzará compilación."
  NEED_BUILD=1
fi

if [[ "$NEED_BUILD" -eq 0 && ! -f "$BIN_SRC" ]]; then
  log "No hay binario compilado en target/release; se forzará compilación."
  NEED_BUILD=1
fi

if [[ "$NEED_BUILD" -eq 0 && -f "$BIN_SRC" ]]; then
  SRC_MTIME="$(stat -c %Y "$BIN_SRC" 2>/dev/null || echo 0)"
  HEAD_MTIME="$(git log -1 --format=%ct 2>/dev/null || echo 0)"
  if [[ "$SRC_MTIME" -lt "$HEAD_MTIME" ]]; then
    log "Binario compilado desactualizado respecto al commit actual; se forzará compilación."
    NEED_BUILD=1
  fi
fi

if [[ "$NEED_BUILD" -eq 1 ]]; then
  # Cargar cargo si hace falta (servicio root, sudo, o usuario con cargo en /home/*).
  if ! command -v cargo >/dev/null 2>&1; then
    CARGO_CANDIDATES=()
    [[ -n "${HOME:-}" ]] && CARGO_CANDIDATES+=("$HOME/.cargo/env")
    if [[ -n "${SUDO_USER:-}" ]]; then
      SUDO_HOME="$(getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6 || true)"
      [[ -z "$SUDO_HOME" ]] && SUDO_HOME="/home/$SUDO_USER"
      CARGO_CANDIDATES+=("$SUDO_HOME/.cargo/env")
    fi
    for home_dir in /home/* /root; do
      [[ -d "$home_dir" ]] && CARGO_CANDIDATES+=("$home_dir/.cargo/env")
    done
    for cargo_env in "${CARGO_CANDIDATES[@]}"; do
      if [[ -f "$cargo_env" ]]; then
        # shellcheck source=/dev/null
        . "$cargo_env"
        cargo_home_dir="$(dirname "$(dirname "$cargo_env")")"
        export PATH="$cargo_home_dir/.cargo/bin:$PATH"
        [[ -d "$cargo_home_dir/.cargo" ]] && export CARGO_HOME="$cargo_home_dir/.cargo"
        [[ -d "$cargo_home_dir/.rustup" ]] && export RUSTUP_HOME="$cargo_home_dir/.rustup"
        if command -v cargo >/dev/null 2>&1 || command -v rustup >/dev/null 2>&1; then
          break
        fi
      fi
    done
  fi
  export PATH="$HOME/.cargo/bin:/usr/local/cargo/bin:$PATH"
  command -v cargo >/dev/null 2>&1 || {
    warn "cargo no encontrado; no se puede compilar."
    warn "Si Rust está instalado para otro usuario, ejecuta: sudo -E bash deploy/update.sh --force"
    warn "O instala Rust: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
    exit 1
  }

  # rustup puede tener cargo instalado pero sin toolchain default (común en servicios root).
  if command -v rustup >/dev/null 2>&1; then
    rustup default stable >/dev/null 2>&1 || true
    if ! rustup show active-toolchain >/dev/null 2>&1; then
      installed_toolchain="$(rustup toolchain list 2>/dev/null | awk 'NF{print $1; exit}')"
      if [[ -n "$installed_toolchain" ]]; then
        rustup default "$installed_toolchain" >/dev/null 2>&1 || true
      fi
    fi
    if ! rustup show active-toolchain >/dev/null 2>&1; then
      warn "rustup sin toolchain activa; intentando instalar stable..."
      rustup toolchain install stable --profile minimal >/dev/null 2>&1 || true
      rustup default stable >/dev/null 2>&1 || true
    fi
  fi
  if ! cargo --version >/dev/null 2>&1; then
    warn "cargo no puede ejecutarse (¿rustup sin default?). Ejecuta: rustup default stable"
    exit 1
  fi

  JOBS=1
  if [[ -r /proc/meminfo ]]; then
    MEM_KB="$(awk '/MemTotal/ {print $2}' /proc/meminfo)"
    [[ "${MEM_KB}" -lt 900000 ]] && JOBS=1 || JOBS=2
  fi

  # Pi Zero has 512 MB RAM; a release build needs a temporary swap file.
  SWAP_FILE="/var/swap-hunterzero"
  cleanup_update_swap() {
    if swapon --show 2>/dev/null | grep -q "$SWAP_FILE"; then
      $SUDO swapoff "$SWAP_FILE" || true
    fi
    [[ -f "$SWAP_FILE" ]] && $SUDO rm -f "$SWAP_FILE" || true
  }
  if [[ -r /proc/meminfo && "${MEM_KB:-0}" -lt 900000 ]] &&
    ! swapon --show 2>/dev/null | grep -q .; then
    if [[ ! -f "$SWAP_FILE" ]]; then
      $SUDO fallocate -l 1G "$SWAP_FILE" 2>/dev/null ||
        $SUDO dd if=/dev/zero of="$SWAP_FILE" bs=1M count=1024 status=none
      $SUDO chmod 600 "$SWAP_FILE"
      $SUDO mkswap "$SWAP_FILE" >/dev/null
    fi
    if $SUDO swapon "$SWAP_FILE"; then
      trap cleanup_update_swap EXIT
    else
      warn "No se pudo activar swap temporal; la compilación puede fallar por OOM."
    fi
  fi

  CARGO_BUILD_JOBS="$JOBS" cargo build --release -j "$JOBS"

  if [[ ! -f "$BIN_SRC" ]]; then
    warn "No se encontró binario compilado en $BIN_SRC"
    exit 1
  fi
fi

if [[ -f "$BIN_SRC" ]]; then
  if [[ ! -f "$BIN_DST" ]] || ! cmp -s "$BIN_SRC" "$BIN_DST"; then
    log "Instalando binario..."
    $SUDO cp "$BIN_SRC" "${BIN_DST}.new"
    $SUDO chmod +x "${BIN_DST}.new"
    $SUDO mv -f "${BIN_DST}.new" "$BIN_DST"
    if ! cmp -s "$BIN_SRC" "$BIN_DST"; then
      warn "La verificación post-instalación falló: $BIN_DST no coincide con $BIN_SRC"
      exit 1
    fi
    log "Binario instalado en $BIN_DST"
  else
    log "Binario ya actualizado."
    if [[ "$NEED_BUILD" -eq 1 ]]; then
      warn "Se compiló, pero el binario no cambió respecto al instalado. Verifica que el commit/código esperado esté en $ROOT_DIR."
    fi
  fi
else
  warn "No se encontró binario en $BIN_SRC; se omite instalación. Ejecuta: sudo bash deploy/update.sh --force"
fi

if [[ -f "$BIN_DST" ]]; then
  BIN_INFO="$(ls -lh "$BIN_DST" 2>/dev/null | awk '{print $5, $6, $7, $8}')"
  log "Binario activo: $BIN_DST (${BIN_INFO:-tamano desconocido}, commit ${AFTER:-desconocido})"
fi

# Mantener servicio systemd actualizado (útil en SD nueva o instalaciones antiguas)
$SUDO tee "$SERVICE_FILE" >/dev/null <<EOF
[Unit]
Description=HunterZero-Rust Application
After=network.target

[Service]
ExecStartPre=-/bin/sh -c 'echo 0 > /sys/class/graphics/fbcon/cursor_blink 2>/dev/null; printf "\\033[?25l\\033[?1c" > /dev/tty1 2>/dev/null; printf "\\033[?25l\\033[?1c" > /dev/tty0 2>/dev/null; true'
ExecStart=${BIN_DST}
Restart=on-failure
WorkingDirectory=${ROOT_DIR}
User=root

[Install]
WantedBy=multi-user.target
EOF
$SUDO systemctl daemon-reload
$SUDO systemctl enable "$SERVICE_NAME" >/dev/null 2>&1 || true

# Asegurar grupo gpio y sudoers para poweroff (apagado seguro por GPIO).
if [[ -n "${SUDO_USER:-}" ]]; then
  if getent group gpio >/dev/null 2>&1; then
    usermod -aG gpio "$SUDO_USER" 2>/dev/null || true
  fi
fi
if ! grep -q "hunterzero" /etc/sudoers 2>/dev/null; then
  echo "${SUDO_USER} ALL=(ALL) NOPASSWD: /sbin/poweroff, /usr/sbin/poweroff, /bin/systemctl poweroff" \
    | $SUDO tee /etc/sudoers.d/hunterzero >/dev/null 2>&1 || true
fi

# Deshabilitar servicio legacy para evitar conflicto en /dev/gpiochip0.
if [[ -f /etc/systemd/system/hunterzero-poweroff.service ]]; then
  $SUDO systemctl disable --now hunterzero-poweroff.service 2>/dev/null || true
  $SUDO rm -f /etc/systemd/system/hunterzero-poweroff.service
  $SUDO systemctl daemon-reload
fi

log "Configurando apagado seguro GPIO (GPi Case 2W)..."
CONFIG_DST="/boot/firmware/config.txt"
if [[ ! -f "$CONFIG_DST" && -f "/boot/config.txt" ]]; then
  CONFIG_DST="/boot/config.txt"
fi
if [[ -f "$CONFIG_DST" ]]; then
  if ! grep -qE '^[[:space:]]*gpio=27=op,dh' "$CONFIG_DST" 2>/dev/null; then
    printf '\n# HunterZero-Rust safe shutdown GPIO\ngpio=27=op,dh\ngpio=26=ip,pu\n' | $SUDO tee -a "$CONFIG_DST" >/dev/null
    log "Líneas GPIO de apagado seguro agregadas a config.txt"
  fi
  if ! grep -qE '^[[:space:]]*dtparam=audio=on' "$CONFIG_DST" 2>/dev/null; then
    printf '\n# Audio GPi CASE 2W\ndtparam=audio=on\naudio_pwm_mode=2\n' | $SUDO tee -a "$CONFIG_DST" >/dev/null
    log "Configuración de audio agregada a config.txt"
  fi
fi

if ! command -v gpioset >/dev/null 2>&1 || ! command -v gpiomon >/dev/null 2>&1; then
  log "Instalando gpiod para apagado seguro..."
  $SUDO apt-get install -y --no-install-recommends gpiod >/dev/null 2>&1 ||
    warn "No se pudo instalar gpiod; el apagado seguro GPIO puede no funcionar."
fi

$SUDO tee /usr/local/bin/hunterzero-poweroff >/dev/null <<'POWEROFF'
#!/usr/bin/env bash
# Apagado físico de la GPi Case 2W con libgpiod.
# GPIO 27 mantiene el latch de alimentación en alto; GPIO 26 detecta el botón
# de encendido (activo en bajo). Al detectar el flanco descendente se ejecuta
# un apagado limpio.
if [ -z "${BASH_VERSION:-}" ]; then
    exec bash "$0" "$@"
fi
set -euo pipefail

GPIO_CHIP="${HUNTERZERO_GPIO_CHIP:-gpiochip0}"
POWER_BUTTON_LINE="${HUNTERZERO_POWER_BUTTON_LINE:-26}"
POWER_ENABLE_LINE="${HUNTERZERO_POWER_ENABLE_LINE:-27}"
CONSUMER="hunterzero-poweroff"
SHUTDOWN_BIN="${HUNTERZERO_SHUTDOWN_BIN:-/usr/sbin/shutdown}"
shutdown_initiated=0

for tool in gpioset gpiomon; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "Falta $tool; instala el paquete gpiod." >&2
        exit 1
    fi
done

if [[ "$GPIO_CHIP" == /* ]]; then
    chip_device="$GPIO_CHIP"
else
    chip_device="/dev/$GPIO_CHIP"
fi
if [[ ! -e "$chip_device" ]]; then
    echo "No existe $chip_device; no se puede vigilar el botón de encendido." >&2
    exit 1
fi
if [[ ! -x "$SHUTDOWN_BIN" ]]; then
    echo "No existe $SHUTDOWN_BIN; no se puede apagar el equipo." >&2
    exit 1
fi

echo "Manteniendo GPIO $POWER_ENABLE_LINE en alto y esperando GPIO $POWER_BUTTON_LINE..."

gpioset -c "$GPIO_CHIP" -C "$CONSUMER" "$POWER_ENABLE_LINE=1" &
enable_pid=$!

initial_level=""
if command -v gpioget >/dev/null 2>&1; then
    initial_level="$(gpioget -c "$GPIO_CHIP" -C "$CONSUMER" "$POWER_BUTTON_LINE" 2>&1 || true)"
    echo "GPIO $POWER_BUTTON_LINE al iniciar: $initial_level"
fi

if [[ "$initial_level" == *"inactive"* ]]; then
    echo "GPIO $POWER_BUTTON_LINE ya en bajo; esperando liberación antes de vigilar apagado..."
    trap 'kill "${enable_pid:-}" 2>/dev/null || true; exit 0' INT TERM
    gpiomon -c "$GPIO_CHIP" -C "$CONSUMER" -e rising -b pull-up -p 100ms -n 1 \
        "$POWER_BUTTON_LINE" >/dev/null || true
    trap - INT TERM
fi

gpiomon -c "$GPIO_CHIP" -C "$CONSUMER" -e falling -b pull-up -p 100ms -n 1 \
    "$POWER_BUTTON_LINE" &
monitor_pid=$!
echo "Vigilando flanco descendente en GPIO $POWER_BUTTON_LINE (chip $GPIO_CHIP)."

is_system_stopping() {
    local state
    state="$(systemctl is-system-running 2>/dev/null || true)"
    case "$state" in
        stopping|offline) return 0 ;;
    esac
    if systemctl list-jobs --no-legend 2>/dev/null | grep -Eq 'shutdown\.target|poweroff\.target|reboot\.target|halt\.target'; then
        return 0
    fi
    [[ -f /run/nologin ]]
}

cleanup() {
    local keep_latch="${1:-0}"
    kill "$monitor_pid" 2>/dev/null || true
    wait "$monitor_pid" 2>/dev/null || true
    if [[ "$keep_latch" -eq 0 && "$shutdown_initiated" -eq 0 ]] && ! is_system_stopping; then
        kill "$enable_pid" 2>/dev/null || true
        wait "$enable_pid" 2>/dev/null || true
    fi
}

on_signal() {
    if [[ "$shutdown_initiated" -ne 0 ]] || is_system_stopping; then
        cleanup 1
        exit 0
    fi
    cleanup 0
    exit 0
}
trap cleanup EXIT
trap on_signal INT TERM

set +e
wait -n -p finished_pid "$enable_pid" "$monitor_pid"
finished_status=$?
set -e

if [[ "${finished_pid:-}" != "$monitor_pid" || "$finished_status" -ne 0 ]]; then
    echo "Falló la vigilancia GPIO (proceso ${finished_pid:-desconocido}, código $finished_status)." >&2
    exit 1
fi

shutdown_initiated=1
echo "Botón de encendido pulsado: apagando el equipo."
sync
"$SHUTDOWN_BIN" -h now || {
    echo "Fallo al ejecutar $SHUTDOWN_BIN; intentando systemctl poweroff." >&2
    systemctl poweroff || true
}
# Mantener GPIO 27 en alto hasta que el sistema corte energía.
wait "$enable_pid" 2>/dev/null || true
POWEROFF
$SUDO chmod +x /usr/local/bin/hunterzero-poweroff

if command -v gpioset >/dev/null 2>&1 && command -v gpiomon >/dev/null 2>&1; then
  $SUDO tee /etc/systemd/system/hunterzero-poweroff.service >/dev/null <<'EOF'
[Unit]
Description=HunterZero GPi physical power button (GPIO 26)
# Permite reintentos infinitos si el chip GPIO aún no está listo al arrancar.
StartLimitIntervalSec=0

[Service]
Type=simple
User=root
ExecStart=/usr/local/bin/hunterzero-poweroff
# Mantener solo el proceso principal bajo control de systemd; gpioset debe
# sobrevivir durante el apagado para no soltar el latch GPIO 27.
KillMode=process
# Reinicia también tras una salida limpia: si el monitor se detiene por cualquier
# motivo, el botón físico debe seguir operativo sin intervención manual.
Restart=always
RestartSec=2
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
EOF
  $SUDO systemctl daemon-reload
  $SUDO systemctl enable hunterzero-poweroff.service >/dev/null 2>&1 || true
  if [[ -e /dev/gpiochip0 ]]; then
    $SUDO systemctl restart hunterzero-poweroff.service || warn "No se pudo reiniciar hunterzero-poweroff.service."
  else
    warn "No existe /dev/gpiochip0; no se reinició el apagado por GPIO."
  fi
else
  warn "Falta gpiod (gpioset/gpiomon); instala gpiod y vuelve a ejecutar la actualización."
fi

# Restart last: when launched from the UI, this script runs as a child of
# hunterzero.service. A plain systemctl restart would kill this process via the
# service cgroup before it can finish. Schedule the restart in a detached
# transient unit so the update can complete cleanly.
sync || true
log "Actualización completa. Reiniciando servicio..."

if [[ "${HUNTERZERO_UPDATE_GUI:-0}" != "1" ]]; then
  # SSH/manual: reinicio directo y verificación (no estamos en el cgroup del servicio).
  if $SUDO systemctl restart "$SERVICE_NAME"; then
    sleep 2
    if $SUDO systemctl is-active --quiet "$SERVICE_NAME"; then
      log "Servicio ${SERVICE_NAME} reiniciado y activo."
    else
      warn "El servicio ${SERVICE_NAME} no quedó activo. Revisa: sudo systemctl status ${SERVICE_NAME} --no-pager"
      warn "Si hace falta, reinicia manualmente: sudo systemctl restart ${SERVICE_NAME}"
    fi
  else
    warn "No se pudo reiniciar ${SERVICE_NAME}. Ejecuta: sudo systemctl restart ${SERVICE_NAME}"
  fi
else
  # GUI: el script corre dentro del cgroup de hunterzero.service; usar unidad transitoria.
  restart_scheduled=0
  if command -v systemd-run >/dev/null 2>&1; then
    $SUDO systemctl reset-failed hunterzero-self-restart.service >/dev/null 2>&1 || true
    if $SUDO systemd-run --quiet --no-block --collect --unit=hunterzero-self-restart \
      /bin/sh -c "sleep 2; exec /bin/systemctl restart ${SERVICE_NAME}"; then
      restart_scheduled=1
    fi
  fi
  if [[ "$restart_scheduled" -eq 0 ]]; then
    if command -v setsid >/dev/null 2>&1; then
      $SUDO setsid /bin/sh -c "sleep 2; exec /bin/systemctl restart ${SERVICE_NAME}" >/dev/null 2>&1 </dev/null &
    else
      nohup /bin/sh -c "sleep 2; exec ${SUDO:+$SUDO }/bin/systemctl restart ${SERVICE_NAME}" >/dev/null 2>&1 </dev/null &
    fi
    restart_scheduled=1
    warn "Reinicio programado con fallback; si no se aplica, ejecuta: sudo systemctl restart ${SERVICE_NAME}"
  fi
  log "Reinicio programado; la app se recargará al reiniciar ${SERVICE_NAME}."
fi
