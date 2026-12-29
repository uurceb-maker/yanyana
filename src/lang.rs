//! Arayüz dili: Windows Türkçeyse Türkçe, değilse İngilizce. Ayar dosyasındaki `lang` bunu değiştirir.

use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn en() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// `choice`: "tr", "en" veya boş (Windows'un dili).
pub fn set(choice: Option<&str>) {
    let english = match choice {
        Some("tr") => false,
        Some("en") => true,
        _ => unsafe { GetUserDefaultUILanguage() & 0x3ff != 0x1f },
    };
    ENGLISH.store(english, Ordering::Relaxed);
}

pub fn t(tr: &'static str, english: &'static str) -> &'static str {
    if en() {
        english
    } else {
        tr
    }
}

/// `format!` gibi, ama iki dilde.
macro_rules! tf {
    ($tr:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if crate::lang::en() { format!($en $(, $a)*) } else { format!($tr $(, $a)*) }
    };
}
