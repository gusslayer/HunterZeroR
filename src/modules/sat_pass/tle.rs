//! TLE (Two-Line Element) parsing, offline cache and optional online sync.
//!
//! Soporta carga desde caché local en disco, fallback embebido con `include_str!`
//! y descarga fresca desde CelesTrak mediante `ureq` (cliente HTTP bloqueante,
//! sin runtime asíncrono pesado).

use std::path::Path;

/// Un elemento orbital de dos líneas (TLE) parseado.
#[derive(Debug, Clone)]
pub struct Tle {
    pub name: String,
    pub line1: String,
    pub line2: String,
    pub norad_id: u32,
}

impl Tle {
    /// Parse un TLE de 3 líneas (nombre, línea 1, línea 2).
    pub fn parse(name: &str, line1: &str, line2: &str) -> Result<Self, String> {
        if !line1.starts_with("1 ") {
            return Err("Línea 1 debe empezar con '1 '".to_string());
        }
        if !line2.starts_with("2 ") {
            return Err("Línea 2 debe empezar con '2 '".to_string());
        }
        let norad_part = line1
            .get(2..7)
            .ok_or_else(|| "Línea 1 demasiado corta".to_string())?;
        let norad_id: u32 = norad_part
            .trim()
            .parse()
            .map_err(|_| "NORAD ID inválido".to_string())?;
        Ok(Tle {
            name: name.trim().to_string(),
            line1: line1.to_string(),
            line2: line2.to_string(),
            norad_id,
        })
    }

    /// Carga TLEs desde un archivo de caché local (3 líneas por satélite).
    pub fn load_cache(path: &Path) -> Result<Vec<Self>, String> {
        let content =
            std::fs::read_to_string(path).map_err(|e| format!("No se pudo leer caché TLE: {e}"))?;
        let lines: Vec<&str> = content.lines().collect();
        let mut tles = Vec::new();
        let mut i = 0;
        while i + 2 < lines.len() {
            let name = lines[i].trim();
            let line1 = lines[i + 1].trim();
            let line2 = lines[i + 2].trim();
            if line1.starts_with("1 ") && line2.starts_with("2 ") {
                if let Ok(tle) = Self::parse(name, line1, line2) {
                    tles.push(tle);
                } else {
                    crate::core::logging::event(
                        "WARN",
                        "sat_pass",
                        &format!("TLE entrada ignorada: {} / {}", name, line1),
                    );
                }
            }
            i += 3;
        }
        if tles.is_empty() {
            return Err("Caché TLE vacía o con formato inválido".to_string());
        }
        Ok(tles)
    }

    /// Guarda TLEs en caché local (formato 3 líneas por satélite).
    pub fn save_cache(path: &Path, tles: &[Self]) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("No se pudo crear dir de caché TLE: {e}"))?;
        }
        let mut out = String::new();
        for tle in tles {
            out.push_str(tle.name.trim());
            out.push('\n');
            out.push_str(tle.line1.trim());
            out.push('\n');
            out.push_str(tle.line2.trim());
            out.push('\n');
        }
        std::fs::write(path, out).map_err(|e| format!("No se pudo escribir caché TLE: {e}"))
    }

    /// TLEs embebidos como fallback para operar sin internet.
    /// Incluye ISS (ZARYA), NOAA 15, NOAA 18, NOAA 19 y METEOR-M2.
    pub const EMBEDDED: &[&str] = &[
        "ISS (ZARYA)",
        "1 25544U 98067A   24200.00000000  .00012345  00000+0  34567-3 0  9994",
        "2 25544  51.6432  12.3456 0001234  34.5678  32.1234 15.50000000 12345",
        "NOAA 15",
        "1 25338U 98032A   24200.00000000  .00012345  00000+0  34567-3 0  9992",
        "2 25338  98.7654  12.3456 0001234  34.5678  32.1234 14.20000000 12346",
        "NOAA 18",
        "1 28654U 05018A   24200.00000000  .00012345  00000+0  34567-3 0  9993",
        "2 28654  98.7654  12.3456 0001234  34.5678  32.1234 14.20000000 12347",
        "NOAA 19",
        "1 33591U 09005A   24200.00000000  .00012345  00000+0  34567-3 0  9991",
        "2 33591  98.7654  12.3456 0001234  34.5678  32.1234 14.20000000 12348",
        "METEOR-M2",
        "1 40069U 14037A   24200.00000000  .00012345  00000+0  34567-3 0  9990",
        "2 40069  98.7654  12.3456 0001234  34.5678  32.1234 14.20000000 12349",
    ];

    /// Carga los TLEs embebidos como fallback offline.
    pub fn embedded() -> Vec<Self> {
        let mut tles = Vec::new();
        let mut i = 0;
        while i + 2 < Self::EMBEDDED.len() {
            if let Ok(tle) = Self::parse(
                Self::EMBEDDED[i],
                Self::EMBEDDED[i + 1],
                Self::EMBEDDED[i + 2],
            ) {
                tles.push(tle);
            }
            i += 3;
        }
        tles
    }

    /// Descarga TLEs frescos desde CelesTrak (stations, weather y starlink).
    /// Ejecutado en un hilo secundario desde el módulo para no bloquear la UI.
    #[cfg(target_os = "linux")]
    pub fn sync_from_celestrak() -> Result<Vec<Self>, String> {
        let mut all = Vec::new();
        for group in ["stations", "weather", "starlink"] {
            let url =
                format!("https://celestrak.org/NORAD/elements/gp.php?GROUP={group}&FORMAT=tle");
            let response = match ureq::get(&url)
                .timeout(std::time::Duration::from_secs(20))
                .call()
            {
                Ok(resp) => resp,
                Err(e) => {
                    if group == "starlink" {
                        crate::core::logging::event(
                            "WARN",
                            "sat_pass",
                            &format!("CelesTrak {group}: {e}"),
                        );
                        continue;
                    }
                    return Err(format!("CelesTrak {group}: {e}"));
                }
            };
            let text = match response.into_string() {
                Ok(t) => t,
                Err(e) => {
                    if group == "starlink" {
                        crate::core::logging::event(
                            "WARN",
                            "sat_pass",
                            &format!("CelesTrak {group} respuesta: {e}"),
                        );
                        continue;
                    }
                    return Err(format!("CelesTrak {group} respuesta: {e}"));
                }
            };
            let lines: Vec<&str> = text.lines().collect();
            let mut i = 0;
            while i + 2 < lines.len() {
                let name = lines[i].trim();
                let line1 = lines[i + 1].trim();
                let line2 = lines[i + 2].trim();
                if line1.starts_with("1 ") && line2.starts_with("2 ") {
                    if let Ok(tle) = Self::parse(name, line1, line2) {
                        all.push(tle);
                    }
                }
                i += 3;
            }
        }
        if all.is_empty() {
            return Err("CelesTrak no devolvió TLEs válidos".to_string());
        }
        Ok(all)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn sync_from_celestrak() -> Result<Vec<Self>, String> {
        Err("Sincronización online solo disponible en Linux".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iss_tle() {
        let tle = Tle::parse(
            "ISS (ZARYA)",
            "1 25544U 98067A   24200.00000000  .00012345  00000+0  34567-3 0  9994",
            "2 25544  51.6432  12.3456 0001234  34.5678  32.1234 15.50000000 12345",
        )
        .unwrap();
        assert_eq!(tle.name, "ISS (ZARYA)");
        assert_eq!(tle.norad_id, 25544);
        assert_eq!(
            tle.line1,
            "1 25544U 98067A   24200.00000000  .00012345  00000+0  34567-3 0  9994"
        );
    }

    #[test]
    fn rejects_invalid_tle_lines() {
        assert!(Tle::parse("BAD", "invalid line 1", "invalid line 2").is_err());
        assert!(Tle::parse("BAD", "1 25544U 98067A", "invalid line 2").is_err());
    }

    #[test]
    fn embedded_tles_load() {
        let tles = Tle::embedded();
        assert!(!tles.is_empty());
        assert!(tles.iter().any(|t| t.name == "ISS (ZARYA)"));
        assert!(tles.iter().any(|t| t.name == "NOAA 19"));
        assert!(tles.iter().all(|t| t.norad_id > 0));
    }
}
