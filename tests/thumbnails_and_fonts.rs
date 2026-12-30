use image::{ImageFormat, Rgba, RgbaImage};
use miotune_windows::ui::{
    BoundedLruStore, ImageKind, MAX_BANNER_DIM, MAX_COVER_DIM, MAX_TEXTURE_CACHE_ENTRIES,
    SystemFontManager, WINDOWS_FONTS_DIR, contains_cjk, decode_and_resize_rgba,
    extract_ambient_color, load_base_system_fonts_from_dir, load_system_fonts_from_dir,
};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn encode_test_png(width: u32, height: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(width, height);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
    }
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .unwrap();
    out
}

#[test]
fn thumbnail_resizer_enforces_128_cover_and_256_banner_bounds() {
    // 512x512 cover -> strictly 128x128
    let square_big = encode_test_png(512, 512);
    let cover = decode_and_resize_rgba(&square_big, ImageKind::Cover).unwrap();
    assert!(cover.width <= MAX_COVER_DIM && cover.height <= MAX_COVER_DIM);
    assert_eq!((cover.width, cover.height), (128, 128));
    assert_eq!(cover.rgba.len(), (cover.width * cover.height * 4) as usize);

    // 640x360 widescreen -> aspect-preserving 128x72 for Cover, 256x144 for Banner
    let wide = encode_test_png(640, 360);
    let wide_cover = decode_and_resize_rgba(&wide, ImageKind::Cover).unwrap();
    assert!(wide_cover.width <= MAX_COVER_DIM && wide_cover.height <= MAX_COVER_DIM);
    assert_eq!(wide_cover.width, 128);
    assert_eq!(wide_cover.height, 72);

    let wide_banner = decode_and_resize_rgba(&wide, ImageKind::Banner).unwrap();
    assert!(wide_banner.width <= MAX_BANNER_DIM && wide_banner.height <= MAX_BANNER_DIM);
    assert_eq!(wide_banner.width, 256);
    assert_eq!(wide_banner.height, 144);

    // Small 64x64 image must NOT be upscaled
    let small = encode_test_png(64, 64);
    let small_cover = decode_and_resize_rgba(&small, ImageKind::Cover).unwrap();
    assert_eq!((small_cover.width, small_cover.height), (64, 64));

    // Empty or corrupt bytes fail cleanly
    assert!(decode_and_resize_rgba(&[], ImageKind::Cover).is_none());
    assert!(decode_and_resize_rgba(b"not-a-valid-image", ImageKind::Cover).is_none());
}

struct DropTracker {
    drops: Arc<AtomicUsize>,
}

impl Drop for DropTracker {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn lru_texture_cache_caps_at_100_evicts_oldest_and_drops_on_clear() {
    assert_eq!(MAX_TEXTURE_CACHE_ENTRIES, 100);

    let drops = Arc::new(AtomicUsize::new(0));
    let mut cache = BoundedLruStore::new(MAX_TEXTURE_CACHE_ENTRIES);

    // Insert 100 entries (k0..k99)
    for i in 0..100 {
        assert!(
            cache
                .insert(
                    format!("k{i}"),
                    DropTracker {
                        drops: Arc::clone(&drops)
                    }
                )
                .is_none()
        );
    }
    assert_eq!(cache.len(), 100);
    assert_eq!(drops.load(Ordering::Relaxed), 0);

    // Touch k0 so it becomes most-recently-used; k1 is now the LRU victim
    assert!(cache.get("k0").is_some());

    // Insert 50 more entries -> 50 oldest evicted and dropped immediately
    for i in 100..150 {
        let evicted = cache.insert(
            format!("k{i}"),
            DropTracker {
                drops: Arc::clone(&drops),
            },
        );
        assert!(evicted.is_some());
        drop(evicted);
    }

    assert_eq!(cache.len(), 100);
    assert!(cache.contains("k0"), "recently touched k0 should remain");
    assert!(!cache.contains("k1"), "LRU k1 should have been evicted");
    assert_eq!(drops.load(Ordering::Relaxed), 50);

    // clear() (for System Tray minimize in Phase 2) must drop all 100 remaining handles
    cache.clear();
    assert!(cache.is_empty());
    assert_eq!(cache.len(), 0);
    assert_eq!(drops.load(Ordering::Relaxed), 150);
}

#[test]
fn system_fonts_fallback_gracefully_and_load_windows_fonts() {
    // Missing directory must not panic and returns empty FontDefinitions
    let (empty_defs, empty_report) =
        load_system_fonts_from_dir(Path::new(r"C:\NonExistent_MioTune_Fonts_Dir_9999"));
    assert!(empty_defs.font_data.is_empty());
    assert!(empty_report.loaded_keys.is_empty());

    // Real Windows Fonts directory should load Segoe UI + Leelawadee UI + Microsoft YaHei CJK
    let win_dir = Path::new(WINDOWS_FONTS_DIR);
    if win_dir.is_dir() {
        let (defs, report) = load_system_fonts_from_dir(win_dir);
        assert!(
            defs.font_data.contains_key("segoe_ui"),
            "expected segoeui.ttf to load"
        );
        assert!(
            defs.font_data.contains_key("leelawadee_ui"),
            "expected leelawui.ttf to load"
        );
        assert!(
            defs.font_data.contains_key("ms_yahei_cjk"),
            "expected msyh.ttc to load"
        );
        assert!(report.loaded_keys.len() >= 3);
    }
}

#[test]
fn lazy_cjk_font_skips_msyh_at_startup_and_loads_once_on_first_cjk() {
    assert!(!contains_cjk("Hello MioTune 123"));
    assert!(!contains_cjk("เพลงไทยเพราะๆ สบายๆ"));
    assert!(contains_cjk("周杰伦 晴天"));
    assert!(contains_cjk("YOASOBI アイドル"));
    assert!(contains_cjk("아이유 밤편지"));

    let win_dir = Path::new(WINDOWS_FONTS_DIR);
    if !win_dir.is_dir() {
        return;
    }

    // Startup base fonts must NEVER include msyh.ttc
    let (base_defs, base_report) = load_base_system_fonts_from_dir(win_dir);
    assert!(base_defs.font_data.contains_key("segoe_ui"));
    assert!(base_defs.font_data.contains_key("leelawadee_ui"));
    assert!(
        !base_defs.font_data.contains_key("ms_yahei_cjk"),
        "msyh.ttc must NOT be loaded at startup"
    );
    assert_eq!(base_report.loaded_keys.len(), 2);

    // SystemFontManager must keep CJK unloaded for English & Thai, then load ONCE on CJK
    let mut mgr = SystemFontManager::init_from_dir(win_dir, None);
    assert!(!mgr.is_cjk_loaded());
    assert!(!mgr.font_definitions().font_data.contains_key("ms_yahei_cjk"));

    assert!(!mgr.ensure_cjk_for_text("Daft Punk - Instant Crush", None));
    assert!(!mgr.ensure_cjk_for_text("bodyslam - แสงสุดท้าย", None));
    assert!(!mgr.is_cjk_loaded());

    // First CJK string triggers one-shot lazy load
    assert!(mgr.ensure_cjk_for_text("周杰伦 - 晴天", None));
    assert!(mgr.is_cjk_loaded());
    assert!(mgr.font_definitions().font_data.contains_key("ms_yahei_cjk"));

    // Subsequent Chinese/Japanese strings must NOT rebuild or reload msyh.ttc
    assert!(!mgr.ensure_cjk_for_text("YOASOBI - アイドル", None));
    assert!(!mgr.ensure_cjk_for_iter(["夜に駆ける", "稻香"], None));
    assert!(!mgr.is_korean_loaded());

    // First Korean string triggers one-shot lazy load of malgun.ttf
    assert!(mgr.ensure_cjk_for_text("작은 것들을 위한 시 (Boy with Luv)", None));
    assert!(mgr.is_korean_loaded());
    assert!(mgr.font_definitions().font_data.contains_key("malgun_gothic_kr"));
    assert!(!mgr.ensure_cjk_for_text("아이유 - 밤편지", None));
}

#[test]
fn ambient_color_extractor_picks_vivid_clamped_tint_and_handles_monochrome() {
    // 1. Vivid blue cover -> blue channel dominates, brightness clamped to dark-theme-safe range
    let mut blue_rgba = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..(16 * 16) {
        blue_rgba.extend_from_slice(&[20, 90, 240, 255]);
    }
    let blue_col = extract_ambient_color(&blue_rgba, 16, 16).unwrap();
    assert!(
        blue_col.b() > blue_col.r() && blue_col.b() > blue_col.g(),
        "expected blue-dominant ambient tint, got {blue_col:?}"
    );
    assert!(
        blue_col.b() <= 195,
        "ambient brightness should be clamped for dark UI readability, got {blue_col:?}"
    );

    // 2. Pure black cover -> returns subtle non-zero slate fallback instead of failing
    let black_rgba = [0u8, 0, 0, 255].repeat(16 * 16);
    let black_col = extract_ambient_color(&black_rgba, 16, 16).unwrap();
    assert!(black_col.r() > 0 || black_col.b() > 0);

    // 3. Invalid / empty buffer returns None cleanly
    assert!(extract_ambient_color(&[], 0, 0).is_none());
    assert!(extract_ambient_color(&[0, 0, 0], 4, 4).is_none());
}
