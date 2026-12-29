#![cfg_attr(not(test), windows_subsystem = "windows")]

#[macro_use]
mod lang;
mod clip;
mod drag;
mod anim;
mod audio;
mod engine;
mod fec;
mod files;
mod gpu;
mod look;
mod net;
mod panel;
mod proto;
mod setup;
mod video;
mod viewer;
mod win;
mod wire;

use engine::Side;
use lang::t;
use std::io::Write;
use std::path::PathBuf;

pub struct Config {
    pub key: [u8; 32],
    /// Doluysa bu adrese bağlanır, boşsa bağlantı bekler.
    pub peer: Option<String>,
    pub port: u16,
    pub side: Side,
    /// Yalnızca deneme için: yazılımla üretilen fare hareketlerini de kabul eder.
    pub test: bool,
    /// Yeni eşleştirildi: pencere kendiliğinden açılsın.
    pub first: bool,
}

pub fn dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Into::into)).unwrap_or_default()
}

pub fn log(s: &str) {
    let path = dir().join("yanyana.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::rename(&path, dir().join("yanyana.old.log"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {s}", win::now());
    }
}

fn value(text: &str, k: &str) -> Option<String> {
    text.trim_start_matches('\u{feff}').lines().find_map(|l| {
        let (a, b) = l.split_once('=')?;
        (a.trim() == k && !b.trim().is_empty()).then(|| b.trim().to_string())
    })
}

fn parse(text: &str) -> Result<Config, String> {
    // İlk sürümlerin Türkçe ayar adları da geçerlidir.
    let get = |k: &str, old: &str| value(text, k).or_else(|| value(text, old));
    let hex = get("key", "anahtar").ok_or(t("anahtar yok", "key is missing"))?;
    if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(t("anahtar 64 haneli olmalı", "key must have 64 hex digits").into());
    }
    let mut key = [0u8; 32];
    for (i, k) in key.iter_mut().enumerate() {
        *k = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
    }
    let side = match get("side", "obur_pc").as_deref() {
        Some("left" | "sol") => Side::Left,
        Some("right" | "sag") => Side::Right,
        _ => return Err(t("side left veya right olmalı", "side must be left or right").into()),
    };
    let port = match value(text, "port") {
        Some(p) => p.parse().map_err(|_| t("port hatalı", "bad port"))?,
        None => 24817,
    };
    Ok(Config { key, peer: get("peer", "adres"), port, side, test: get("test", "deneme").as_deref() == Some("1"), first: false })
}

fn main() {
    let file = dir().join("yanyana.ini");
    let chosen = std::fs::read_to_string(&file).ok().and_then(|s| value(&s, "lang"));
    lang::set(chosen.or_else(|| std::env::var("YANYANA_LANG").ok()).as_deref());
    let first = !file.exists();
    if first {
        match setup::run(&file) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => return win::error_box(&e),
        }
    }
    let cfg = std::fs::read_to_string(&file).map_err(|e| e.to_string()).and_then(|s| parse(&s));
    match cfg {
        Ok(c) => {
            if let Err(e) = win::run(Config { first, ..c }) {
                log(&tf!("hata: {e}", "error: {e}"));
                win::error_box(&e);
            }
        }
        Err(e) => {
            log(&tf!("ayar hatası: {e}", "settings error: {e}"));
            win::error_box(&tf!("Ayar dosyası okunamadı ({}): {e}", "Could not read the settings file ({}): {e}", file.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_config() {
        let key = "ab".repeat(32);
        let c = parse(&format!("anahtar = {key}\r\nadres=PC-2\r\nobur_pc = sol\r\n")).unwrap();
        assert_eq!((c.key[0], c.port, c.side), (0xab, 24817, Side::Left));
        assert_eq!(c.peer.as_deref(), Some("PC-2"));
        assert!(!c.test);
        assert!(parse("anahtar=12\nobur_pc=sol").is_err());
        assert!(parse(&format!("anahtar={key}")).is_err());
    }
}
