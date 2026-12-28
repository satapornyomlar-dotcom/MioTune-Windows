//! Zero-bundled-font Windows system font loader with LAZY CJK (`msyh.ttc`) loading.
//!
//! - At startup, loads ONLY `segoeui.ttf` (primary) and `leelawui.ttf` (Thai) via OS memory mapping.
//! - `msyh.ttc` (~20 MB CJK collection) is NOT loaded at startup — it is lazily loaded and
//!   registered into `egui` ONCE the very first time any CJK character is encountered in search
//!   queries, track titles/artists, playlists, or feeds (saves startup RAM & font shaping overhead).

use egui::{FontData, FontDefinitions, FontFamily};
use memmap2::Mmap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const WINDOWS_FONTS_DIR: &str = r"C:\Windows\Fonts";

struct FontSlot {
    key: &'static str,
    candidates: &'static [(&'static str, u32)],
}

const BASE_SLOTS: &[FontSlot] = &[
    FontSlot {
        key: "segoe_ui",
        candidates: &[
            ("segoeui.ttf", 0),
            ("SegoeUI.ttf", 0),
            ("arial.ttf", 0),
            ("tahoma.ttf", 0),
        ],
    },
    FontSlot {
        key: "leelawadee_ui",
        candidates: &[
            ("leelawui.ttf", 0),
            ("LeelawUI.ttf", 0),
            ("leelawad.ttf", 0),
            ("tahoma.ttf", 0),
        ],
    },
];

const CJK_SLOT: FontSlot = FontSlot {
    key: "ms_yahei_cjk",
    candidates: &[
        ("msyh.ttc", 0),
        ("MSYH.TTC", 0),
        ("YuGothR.ttc", 0),
        ("msgothic.ttc", 0),
        ("simsun.ttc", 0),
    ],
};

/// Returns `true` if `text` contains any CJK (Chinese, Japanese, Korean) or fullwidth character
/// that benefits from lazily loading `msyh.ttc`.
pub fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk_char)
}

#[inline]
pub fn is_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x3000..=0x303F   // CJK Symbols and Punctuation
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Halfwidth and Fullwidth Forms
    )
}

/// Summary of loaded system font faces.
#[derive(Debug, Default, Clone)]
pub struct LoadedFontsReport {
    pub loaded_keys: Vec<String>,
    pub loaded_paths: Vec<PathBuf>,
}

/// Stateful font manager that loads base fonts (`segoeui.ttf` + `leelawui.ttf`) at startup and
/// lazily loads `msyh.ttc` AT MOST ONCE when CJK text first appears.
pub struct SystemFontManager {
    fonts_dir: PathBuf,
    defs: FontDefinitions,
    cjk_attempted: bool,
    cjk_loaded: bool,
}

impl SystemFontManager {
    /// Initializes startup fonts (`segoeui.ttf` + `leelawui.ttf` ONLY) and applies them to `ctx`.
    pub fn init(ctx: &egui::Context) -> Self {
        Self::init_from_dir(Path::new(WINDOWS_FONTS_DIR), Some(ctx))
    }

    pub fn init_from_dir(fonts_dir: &Path, ctx: Option<&egui::Context>) -> Self {
        let (defs, _report) = load_base_system_fonts_from_dir(fonts_dir);
        if let Some(c) = ctx
            && !defs.font_data.is_empty()
        {
            c.set_fonts(defs.clone());
        }
        Self {
            fonts_dir: fonts_dir.to_path_buf(),
            defs,
            cjk_attempted: false,
            cjk_loaded: false,
        }
    }

    pub fn is_cjk_loaded(&self) -> bool {
        self.cjk_loaded
    }

    pub fn font_definitions(&self) -> &FontDefinitions {
        &self.defs
    }

    /// Scans `text` for any CJK character. If found and `msyh.ttc` hasn't been loaded yet,
    /// loads it ONCE, updates `ctx`, and never rebuilds fonts again. Returns `true` if newly loaded.
    pub fn ensure_cjk_for_text(&mut self, text: &str, ctx: Option<&egui::Context>) -> bool {
        if self.cjk_attempted || !contains_cjk(text) {
            return false;
        }
        self.load_cjk_once(ctx)
    }

    /// Scans an iterator of strings for CJK characters and lazily loads `msyh.ttc` at most once.
    pub fn ensure_cjk_for_iter<'a, I>(&mut self, texts: I, ctx: Option<&egui::Context>) -> bool
    where
        I: IntoIterator<Item = &'a str>,
    {
        if self.cjk_attempted {
            return false;
        }
        if texts.into_iter().any(contains_cjk) {
            return self.load_cjk_once(ctx);
        }
        false
    }

    fn load_cjk_once(&mut self, ctx: Option<&egui::Context>) -> bool {
        if self.cjk_attempted {
            return false;
        }
        self.cjk_attempted = true;
        if append_cjk_font_from_dir(&mut self.defs, &self.fonts_dir) {
            self.cjk_loaded = true;
            if let Some(c) = ctx {
                c.set_fonts(self.defs.clone());
            }
            return true;
        }
        false
    }
}

/// Loads startup-only base system fonts (`segoeui.ttf` + `leelawui.ttf`) WITHOUT `msyh.ttc`.
pub fn load_base_system_fonts_from_dir(fonts_dir: &Path) -> (FontDefinitions, LoadedFontsReport) {
    let mut defs = FontDefinitions::empty();
    let mut report = LoadedFontsReport::default();
    let mut chain: Vec<String> = Vec::new();

    for slot in BASE_SLOTS {
        if let Some((path, data)) = load_first_available(fonts_dir, slot.candidates) {
            defs.font_data.insert(slot.key.to_string(), Arc::new(data));
            chain.push(slot.key.to_string());
            report.loaded_keys.push(slot.key.to_string());
            report.loaded_paths.push(path);
        }
    }

    defs.families
        .insert(FontFamily::Proportional, chain.clone());
    defs.families.insert(FontFamily::Monospace, chain);

    (defs, report)
}

/// Lazily loads and appends `msyh.ttc` (or CJK fallback) into an existing `FontDefinitions`.
pub fn append_cjk_font_from_dir(defs: &mut FontDefinitions, fonts_dir: &Path) -> bool {
    if defs.font_data.contains_key(CJK_SLOT.key) {
        return false;
    }
    let Some((_path, data)) = load_first_available(fonts_dir, CJK_SLOT.candidates) else {
        return false;
    };
    defs.font_data
        .insert(CJK_SLOT.key.to_string(), Arc::new(data));
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        let entry = defs.families.entry(family).or_default();
        if !entry.iter().any(|k| k == CJK_SLOT.key) {
            entry.push(CJK_SLOT.key.to_string());
        }
    }
    true
}

/// Loads all system fonts (base + CJK) from `fonts_dir` — kept as a convenience helper for tests.
pub fn load_system_fonts_from_dir(fonts_dir: &Path) -> (FontDefinitions, LoadedFontsReport) {
    let (mut defs, mut report) = load_base_system_fonts_from_dir(fonts_dir);
    if let Some((path, data)) = load_first_available(fonts_dir, CJK_SLOT.candidates) {
        defs.font_data
            .insert(CJK_SLOT.key.to_string(), Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            defs.families
                .entry(family)
                .or_default()
                .push(CJK_SLOT.key.to_string());
        }
        report.loaded_keys.push(CJK_SLOT.key.to_string());
        report.loaded_paths.push(path);
    }
    (defs, report)
}

fn load_first_available(dir: &Path, candidates: &[(&str, u32)]) -> Option<(PathBuf, FontData)> {
    for &(file_name, face_index) in candidates {
        let path = dir.join(file_name);
        if !path.is_file() {
            continue;
        }
        if let Some(font_data) = load_font_file(&path, face_index) {
            return Some((path, font_data));
        }
    }
    None
}

fn load_font_file(path: &Path, face_index: u32) -> Option<FontData> {
    if let Ok(file) = File::open(path) {
        #[allow(unsafe_code)]
        if let Ok(mmap) = unsafe { Mmap::map(&file) }
            && !mmap.is_empty()
        {
            return Some(FontData::from_blob(Arc::new(mmap), face_index));
        }
    }

    let bytes = fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(FontData::from_blob(Arc::new(bytes), face_index))
}
