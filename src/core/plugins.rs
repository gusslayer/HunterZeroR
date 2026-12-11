//! Static module registry.
//!
//! The Python version discovered manifests at runtime and imported a Python
//! screen by name. In Rust every screen is linked into the binary, so the
//! registry is a compile-time table: a typo becomes a compile error instead of
//! a blank menu entry.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleCategory {
    Network,
    System,
}

#[derive(Debug, Clone, Copy)]
pub struct ModuleInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub icon: &'static str,
    pub category: ModuleCategory,
}

pub const MODULES: &[ModuleInfo] = &[
    ModuleInfo {
        id: "bleeding",
        name: "Bleeding",
        description: "Bluetooth LE / BR-EDR scanning, enumeration and bounded DeAuth.",
        icon: "bleeding",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "nmap",
        name: "Nmap",
        description: "Escaneo TCP connect con scripts NSE y opciones acotadas.",
        icon: "nmap",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "arp_scan",
        name: "ARP Scan",
        description: "Escanea la LAN y muestra IP, MAC y fabricante en tabla.",
        icon: "search",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "nslookup",
        name: "Nslookup",
        description: "Resolucion DNS interactiva con editor de dominios.",
        icon: "nslookup",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "ping",
        name: "Ping",
        description: "Envia paquetes ICMP a una IPv4 privada introducida con el D-pad.",
        icon: "ping",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "wifi_survey",
        name: "WiFi Survey",
        description: "Analizador de cobertura Wi-Fi con gradiente, zoom y curvas de nivel.",
        icon: "wifi",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "wifi_connect",
        name: "WiFi Connect",
        description: "Escanea y conecta a redes Wi-Fi usando nmcli.",
        icon: "wifi",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "radar",
        name: "Radar",
        description: "Radar ADS-B tactico alrededor de Asuncion con zoom y lock-on.",
        icon: "search",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "sat_pass",
        name: "Sat Pass",
        description: "Monitor y radar celeste de satelites (ISS, NOAA, METEOR).",
        icon: "search",
        category: ModuleCategory::Network,
    },
    ModuleInfo {
        id: "logs",
        name: "Logs",
        description: "Visor de logs de aplicacion y ultimo comando ejecutado.",
        icon: "file",
        category: ModuleCategory::System,
    },
    ModuleInfo {
        id: "proc_monitor",
        name: "Proc Monitor",
        description: "Lista de procesos activos ordenada por uso de CPU.",
        icon: "proc_monitor",
        category: ModuleCategory::System,
    },
    ModuleInfo {
        id: "system_monitor",
        name: "System Monitor",
        description: "Metricas de CPU, memoria, temperatura, disco, bateria y red.",
        icon: "system_monitor",
        category: ModuleCategory::System,
    },
    ModuleInfo {
        id: "update",
        name: "Actualizar",
        description: "Pull, build, instala y reinicia desde la UI.",
        icon: "update",
        category: ModuleCategory::System,
    },
    ModuleInfo {
        id: "power",
        name: "Apagado",
        description: "Apagar o reiniciar el sistema desde la UI.",
        icon: "exit",
        category: ModuleCategory::System,
    },
];
