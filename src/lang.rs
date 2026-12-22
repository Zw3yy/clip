//! The languages of the interface.
//!
//! Every text is written where it is used, in all languages at once:
//! `t!("Cancel", "Cancelar", "Cancelar")` picks one, and `tf!` does the same for
//! `format!`. The order is always English, Portuguese, Spanish, and leaving one
//! out doesn't compile.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use windows::Win32::Globalization::GetUserDefaultUILanguage;

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(u8)]
pub enum Language {
    English,
    Portuguese,
    Spanish,
}

static CURRENT: AtomicU8 = AtomicU8::new(Language::English as u8);

/// The `language` setting: "auto" follows Windows. CLIP_LANG (en, pt, es) overrides it,
/// for testing.
pub fn init(setting: &str) {
    let chosen = std::env::var("CLIP_LANG").ok();
    CURRENT.store(resolve(chosen.as_deref().unwrap_or(setting)) as u8, Relaxed);
}

pub fn resolve(setting: &str) -> Language {
    match setting {
        "en" => Language::English,
        "pt" => Language::Portuguese,
        "es" => Language::Spanish,
        _ => windows_language(),
    }
}

pub fn windows_language() -> Language {
    const PRIMARY_LANGUAGE: u16 = 0x3ff;
    const PORTUGUESE: u16 = 0x16;
    const SPANISH: u16 = 0x0a;
    match unsafe { GetUserDefaultUILanguage() } & PRIMARY_LANGUAGE {
        PORTUGUESE => Language::Portuguese,
        SPANISH => Language::Spanish,
        _ => Language::English,
    }
}

pub fn current() -> Language {
    match CURRENT.load(Relaxed) {
        1 => Language::Portuguese,
        2 => Language::Spanish,
        _ => Language::English,
    }
}

impl Language {
    /// In its own language, so anyone can find theirs.
    pub fn name(self) -> &'static str {
        match self {
            Language::English => "English",
            Language::Portuguese => "Português (Brasil)",
            Language::Spanish => "Español",
        }
    }
}

/// Picks the text in the current language: English, Portuguese, Spanish.
#[macro_export]
macro_rules! t {
    ($en:expr, $pt:expr, $es:expr $(,)?) => {
        match $crate::lang::current() {
            $crate::lang::Language::English => $en,
            $crate::lang::Language::Portuguese => $pt,
            $crate::lang::Language::Spanish => $es,
        }
    };
}

/// Like `format!`, with one format string per language before the arguments.
#[macro_export]
macro_rules! tf {
    ($en:literal, $pt:literal, $es:literal $(, $arg:expr)* $(,)?) => {
        $crate::t!(
            format!($en $(, $arg)*),
            format!($pt $(, $arg)*),
            format!($es $(, $arg)*),
        )
    };
}
