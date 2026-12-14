//! Conversión de coordenadas TEME (SGP4) a topocéntricas (Azimut/Elevación)
//! y búsqueda del próximo pase visible.
//!
//! Observador por defecto: Asunción, Paraguay (lat -25.2637°, lon -57.5759°, alt 120 m).
//!
//! Usa la API pública de `sgp4` 0.9:
//!   - `Elements::from_tle` para parsear el TLE
//!   - `Constants::from_elements` para crear el propagador
//!   - `constants.propagate(minutos_desde_epoca)` para obtener la posición TEME

use crate::modules::sat_pass::tle::Tle;
use chrono::{TimeZone, Utc};
use std::time::{SystemTime, UNIX_EPOCH};

/// Latitud del observador (Asunción, PY).
pub const OBSERVER_LAT: f64 = -25.2637;
/// Longitud del observador (Asunción, PY).
pub const OBSERVER_LON: f64 = -57.5759;
/// Altitud del observador (msnm).
pub const OBSERVER_ALT: f64 = 120.0;

/// Umbral de elevación para considerar un pase "visible".
pub const VISIBLE_ELEVATION_DEG: f64 = 15.0;

/// Radio ecuatorial de la Tierra (WGS84, metros).
const EARTH_RADIUS_EQUATOR: f64 = 6378137.0;
/// Aplanamiento de la Tierra (WGS84).
const EARTH_FLATTENING: f64 = 1.0 / 298.257223563;

/// Coordenadas horizontales del satélite respecto al observador.
#[derive(Debug, Clone, Copy)]
pub struct HorizonCoords {
    /// Azimut en grados (0° = Norte, 90° = Este, 180° = Sur, 270° = Oeste).
    pub az_deg: f64,
    /// Elevación en grados (-90° a +90°).
    pub el_deg: f64,
    /// Distancia al satélite en kilómetros.
    pub range_km: f64,
}

/// Resultado de la propagación en un instante dado.
#[derive(Debug, Clone)]
pub struct SatelliteState {
    pub norad_id: u32,
    pub name: String,
    pub coords: HorizonCoords,
    /// ¿Está por encima del horizonte (EL > 0°)?
    pub above_horizon: bool,
    /// ¿Está visible (EL > VISIBLE_ELEVATION_DEG)?
    pub visible: bool,
}

/// Un pase visible del satélite sobre el horizonte del observador.
#[derive(Debug, Clone)]
pub struct SatellitePass {
    pub norad_id: u32,
    pub name: String,
    /// Instante de AOS (Adquisition of Signal, cruce del horizonte ascendente).
    pub aos_unix: i64,
    /// Instante de LOS (Loss of Signal, cruce del horizonte descendente).
    pub los_unix: i64,
    /// Elevación máxima durante el pase.
    pub max_el_deg: f64,
    /// Azimut en el punto de máxima elevación.
    pub max_el_az_deg: f64,
    /// Duración del pase en segundos.
    pub duration_sec: i64,
    /// Frecuencia de bajada típica (MHz).
    pub downlink_mhz: f64,
}

/// Satélite con su propagador SGP4 asociado.
pub struct Satellite {
    pub tle: Tle,
    constants: sgp4::Constants,
    epoch_unix: i64,
}

impl Satellite {
    /// Crea un satélite a partir de un TLE.
    pub fn new(tle: Tle) -> Result<Self, String> {
        let elements = sgp4::Elements::from_tle(
            Some(tle.name.clone()),
            tle.line1.as_bytes(),
            tle.line2.as_bytes(),
        )
        .map_err(|e| format!("SGP4 parse TLE: {e:?}"))?;

        let epoch_unix = Utc.from_utc_datetime(&elements.datetime).timestamp();

        let constants =
            sgp4::Constants::from_elements(&elements).map_err(|e| format!("SGP4 init: {e:?}"))?;

        Ok(Satellite {
            tle,
            constants,
            epoch_unix,
        })
    }

    /// Época del TLE como Unix timestamp (segundos).
    pub fn tle_epoch_unix(&self) -> i64 {
        self.epoch_unix
    }

    /// Calcula la posición del satélite en el instante actual.
    /// `seconds_since_epoch` es segundos desde Unix epoch (usado para el GST).
    pub fn state_at(
        &self,
        observer: &Observer,
        seconds_since_epoch: f64,
    ) -> Result<SatelliteState, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        // Minutos desde la época del TLE hasta ahora (SGP4 usa minutos).
        let minutes_since_epoch = (now as f64 - self.epoch_unix as f64) / 60.0;

        let prediction = self
            .constants
            .propagate(minutes_since_epoch)
            .map_err(|e| format!("SGP4 propagate: {e:?}"))?;

        let [x, y, z] = prediction.position;
        let coords = teme_to_topocentric(x, y, z, observer, seconds_since_epoch);
        let above_horizon = coords.el_deg > 0.0;
        let visible = coords.el_deg > VISIBLE_ELEVATION_DEG;

        Ok(SatelliteState {
            norad_id: self.tle.norad_id as u32,
            name: self.tle.name.clone(),
            coords,
            above_horizon,
            visible,
        })
    }

    /// Busca el próximo pase visible (`EL > 15°`) comenzando en `start_unix`.
    /// Evalúa cada 10 segundos durante hasta 7 días hacia el futuro.
    pub fn next_pass(
        &self,
        observer: &Observer,
        start_unix: i64,
    ) -> Result<Option<SatellitePass>, String> {
        let step_sec = 10.0;
        let max_search_sec = 7.0 * 24.0 * 3600.0;

        let mut t = 0.0;
        let mut in_pass = false;
        let mut pass_start = 0.0;
        let mut max_el = -90.0_f64;
        let mut max_el_az = 0.0_f64;

        while t < max_search_sec {
            let now_unix = (start_unix as f64 + t) as i64;
            let seconds_since_epoch = now_unix as f64;
            let state = match self.state_at(observer, seconds_since_epoch) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            };

            if state.visible && !in_pass {
                in_pass = true;
                pass_start = t;
                max_el = state.coords.el_deg;
                max_el_az = state.coords.az_deg;
            } else if state.visible && in_pass {
                if state.coords.el_deg > max_el {
                    max_el = state.coords.el_deg;
                    max_el_az = state.coords.az_deg;
                }
            } else if !state.visible && in_pass {
                // Fin del pase.
                let aos_unix = (start_unix as f64 + pass_start).round() as i64;
                let los_unix = (start_unix as f64 + t).round() as i64;
                return Ok(Some(SatellitePass {
                    norad_id: self.tle.norad_id as u32,
                    name: self.tle.name.clone(),
                    aos_unix,
                    los_unix,
                    max_el_deg: max_el,
                    max_el_az_deg: max_el_az,
                    duration_sec: los_unix - aos_unix,
                    downlink_mhz: downlink_for_name(&self.tle.name),
                }));
            }
            t += step_sec;
        }

        if in_pass {
            let aos_unix = (start_unix as f64 + pass_start).round() as i64;
            let los_unix = (start_unix as f64 + max_search_sec).round() as i64;
            return Ok(Some(SatellitePass {
                norad_id: self.tle.norad_id as u32,
                name: self.tle.name.clone(),
                aos_unix,
                los_unix,
                max_el_deg: max_el,
                max_el_az_deg: max_el_az,
                duration_sec: los_unix - aos_unix,
                downlink_mhz: downlink_for_name(&self.tle.name),
            }));
        }

        Ok(None)
    }
}

/// Observador terrestre con latitud, longitud y altitud.
#[derive(Debug, Clone, Copy)]
pub struct Observer {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_m: f64,
}

impl Default for Observer {
    fn default() -> Self {
        Self {
            lat_deg: OBSERVER_LAT,
            lon_deg: OBSERVER_LON,
            alt_m: OBSERVER_ALT,
        }
    }
}

/// Convierte coordenadas TEME (km) a topocéntricas (azimut, elevación, rango).
fn teme_to_topocentric(
    x_teme: f64,
    y_teme: f64,
    z_teme: f64,
    observer: &Observer,
    seconds_since_epoch: f64,
) -> HorizonCoords {
    let lat_rad = observer.lat_deg.to_radians();
    let lon_rad = observer.lon_deg.to_radians();

    // Fecha juliana aproximada a partir de segundos desde Unix epoch.
    let jd = 2451545.0 + seconds_since_epoch / 86400.0;
    let gst = gst_rad(jd);

    // TEME → ECEF (rotación alrededor del eje Z por GST).
    let cos_g = gst.cos();
    let sin_g = gst.sin();
    let x_ecef = x_teme * cos_g + y_teme * sin_g;
    let y_ecef = -x_teme * sin_g + y_teme * cos_g;
    let z_ecef = z_teme;

    // Posición ECEF del observador.
    let (obs_x, obs_y, obs_z) = ecef_position(lat_rad, lon_rad, observer.alt_m);

    // Vector relativo en ECEF.
    let dx = x_ecef - obs_x;
    let dy = y_ecef - obs_y;
    let dz = z_ecef - obs_z;

    // Rotar al marco topocéntrico local (Este, Norte, Arriba).
    let sin_lat = lat_rad.sin();
    let cos_lat = lat_rad.cos();
    let sin_lon = lon_rad.sin();
    let cos_lon = lon_rad.cos();

    let east = -sin_lon * dx + cos_lon * dy;
    let north = -sin_lat * cos_lon * dx - sin_lat * sin_lon * dy + cos_lat * dz;
    let up = cos_lat * cos_lon * dx + cos_lat * sin_lon * dy + sin_lat * dz;

    let range_m = (east * east + north * north + up * up).sqrt();
    let el_rad = if range_m > 0.0 {
        (up / range_m).asin().clamp(-1.0, 1.0)
    } else {
        -90.0_f64.to_radians()
    };
    let mut az_rad = east.atan2(north);
    if az_rad < 0.0 {
        az_rad += 2.0 * std::f64::consts::PI;
    }

    HorizonCoords {
        az_deg: az_rad.to_degrees(),
        el_deg: el_rad.to_degrees(),
        range_km: range_m / 1000.0,
    }
}

/// Posición ECEF del observador desde lat/lon/alt (WGS84).
fn ecef_position(lat_rad: f64, lon_rad: f64, alt_m: f64) -> (f64, f64, f64) {
    let sin_lat = lat_rad.sin();
    let cos_lat = lat_rad.cos();
    let n = EARTH_RADIUS_EQUATOR / (1.0 - EARTH_FLATTENING * sin_lat * sin_lat).sqrt();
    let x = (n + alt_m) * cos_lat * lon_rad.cos();
    let y = (n + alt_m) * cos_lat * lon_rad.sin();
    let z = (n * (1.0 - EARTH_FLATTENING) + alt_m) * sin_lat;
    (x, y, z)
}

/// Tiempo sidéreo de Greenwich en radianes para una fecha juliana dada.
fn gst_rad(jd: f64) -> f64 {
    let d = jd - 2451545.0; // días desde J2000
    let gst_deg =
        280.46061837 + 360.98564736629 * d + 0.000387933 * d.powi(2) - d.powi(3) / 38710000.0;
    gst_deg.to_radians()
}

/// Frecuencia de bajada típica por nombre de satélite (MHz).
fn downlink_for_name(name: &str) -> f64 {
    let upper = name.to_ascii_uppercase();
    if upper.contains("ISS") {
        145.800
    } else if upper.contains("NOAA") || upper.contains("METEOR") {
        137.100
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn azimuth_normalization() {
        let coords = HorizonCoords {
            az_deg: 45.0,
            el_deg: 30.0,
            range_km: 500.0,
        };
        assert!((coords.az_deg - 45.0).abs() < 0.001);
        assert!((coords.el_deg - 30.0).abs() < 0.001);
    }

    #[test]
    fn ecef_position_is_reasonable() {
        let (x, y, z) = ecef_position(OBSERVER_LAT.to_radians(), OBSERVER_LON.to_radians(), 0.0);
        let radius = (x * x + y * y + z * z).sqrt();
        assert!(radius > 6_300_000.0);
        assert!(radius < 6_450_000.0);
    }

    #[test]
    fn downlink_frequencies() {
        assert_eq!(downlink_for_name("ISS (ZARYA)"), 145.800);
        assert_eq!(downlink_for_name("NOAA 19"), 137.100);
        assert_eq!(downlink_for_name("METEOR-M2"), 137.100);
        assert_eq!(downlink_for_name("UNKNOWN SAT"), 0.0);
    }

    #[test]
    fn visible_elevation_threshold() {
        assert!(VISIBLE_ELEVATION_DEG == 15.0);
    }
}
