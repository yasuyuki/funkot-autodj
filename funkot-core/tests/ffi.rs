
use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use funkot_core::ffi::{
    funkot_engine_free, funkot_engine_new, funkot_engine_poll_event, funkot_engine_render,
    funkot_engine_stop, funkot_options_default, FunkotEvent, FunkotEventType, FunkotOptions,
};
use funkot_core::testutil::{synth_track, write_wav};

fn temp_dir(label: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "funkot_ffi_{}_{}_{}",
        label,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::create_dir_all(&p);
    p
}

fn c_path(path: &Path) -> CString {
    CString::new(path.to_str().expect("utf-8 path")).expect("no interior NUL")
}

fn event_path_str(event: &FunkotEvent) -> &str {
    // SAFETY: fill_event always NUL-terminates path.
    unsafe { CStr::from_ptr(event.path.as_ptr()) }
        .to_str()
        .expect("event.path must be valid UTF-8")
}

fn default_test_options(cache_dir: &CStr) -> FunkotOptions {
    let mut options = FunkotOptions {
        rate: 0.0,
        pitch_shift: 0,
        fade_bars: 0,
        highpass_hz: 0.0,
        gain_normalize: 0,
        random: 0,
        loop_playlist: 0,
        output_sample_rate: 0,
        cache_dir: std::ptr::null(),
    };
    // SAFETY: options is a valid local.
    unsafe {
        funkot_options_default(&mut options);
    }
    options.loop_playlist = 0;
    options.output_sample_rate = 44_100;
    options.cache_dir = cache_dir.as_ptr();
    options.gain_normalize = 0;
    options
}

#[test]
fn ffi_single_track_render_and_events() {
    let dir = temp_dir("single");
    let cache = dir.join("cache");
    let _ = std::fs::create_dir_all(&cache);
    let track_path = dir.join("track.wav");
    let audio = synth_track(180.0, 16, 16, 16, 44_100);
    write_wav(&track_path, &audio).expect("write wav");

    let cache_c = c_path(&cache);
    let track_c = c_path(&track_path);
    let path_ptrs = [track_c.as_ptr()];
    let options = default_test_options(cache_c.as_c_str());

    let mut err = [0i8; 256];
    let engine =
        // SAFETY: each pointer is null or a live local with the length passed.
        unsafe { funkot_engine_new(&options, path_ptrs.as_ptr(), 1, err.as_mut_ptr(), err.len()) };
    assert!(
        !engine.is_null(),
        "engine_new failed: {}",
        // SAFETY: write_err always NUL-terminates err.
        unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy()
    );

    let mut buf = vec![0.0f32; 4096 * 2];
    let mut produced_audio = false;
    let mut spins = 0u64;
    loop {
        // SAFETY: engine is live and unshared; buf holds two samples per frame.
        let n = unsafe { funkot_engine_render(engine, buf.as_mut_ptr(), 4096) };
        if n == 0 {
            break;
        }
        if buf[..n * 2].iter().any(|s| s.abs() > 1e-8) {
            produced_audio = true;
        }
        spins += 1;
        if spins > 10_000_000 {
            panic!("timed out rendering");
        }
    }
    assert!(produced_audio, "expected non-silent audio");

    let mut saw_started = false;
    let mut saw_finished = false;
    let expected_path = track_path.to_str().expect("utf-8");
    loop {
        let mut event = FunkotEvent {
            type_: FunkotEventType::None,
            track_index: -1,
            path: [0; 512],
            detail: [0; 256],
        };
        // SAFETY: engine is live and unshared; event is a valid local.
        let got = unsafe { funkot_engine_poll_event(engine, &mut event) };
        if got == 0 {
            break;
        }
        match event.type_ {
            FunkotEventType::TrackStarted => {
                assert_eq!(event.track_index, 0);
                assert_eq!(event_path_str(&event), expected_path);
                saw_started = true;
            }
            FunkotEventType::Finished => {
                saw_finished = true;
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(saw_started, "TRACK_STARTED missing");
    assert!(saw_finished, "FINISHED missing");

    // SAFETY: engine came from funkot_engine_new and is not used again.
    unsafe {
        funkot_engine_free(engine);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_null_and_invalid_inputs() {
    let mut err = [0i8; 128];
    // SAFETY: each pointer is null or a live local with the length passed.
    let engine = unsafe {
        funkot_engine_new(
            std::ptr::null(),
            std::ptr::null(),
            0,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(engine.is_null());
    // SAFETY: write_err always NUL-terminates err.
    let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy();
    assert!(msg.contains("NULL"), "err={msg}");

    let dir = temp_dir("empty");
    let cache = dir.join("cache");
    let _ = std::fs::create_dir_all(&cache);
    let cache_c = c_path(&cache);
    let options = default_test_options(cache_c.as_c_str());
    err = [0i8; 128];
    let engine =
        // SAFETY: each pointer is null or a live local with the length passed.
        unsafe { funkot_engine_new(&options, std::ptr::null(), 0, err.as_mut_ptr(), err.len()) };
    assert!(!engine.is_null(), "empty playlist should succeed");

    let mut buf = vec![1.0f32; 64];
    let mut n = 1usize;
    for _ in 0..500 {
        // SAFETY: engine is live and unshared; buf holds two samples per frame.
        n = unsafe { funkot_engine_render(engine, buf.as_mut_ptr(), 32) };
        if n == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(n, 0, "empty playlist should finish");

    let mut event = FunkotEvent {
        type_: FunkotEventType::None,
        track_index: -1,
        path: [0; 512],
        detail: [0; 256],
    };
    let mut saw_finished = false;
    // SAFETY: engine is live and unshared; event is a valid local.
    while unsafe { funkot_engine_poll_event(engine, &mut event) } == 1 {
        if event.type_ == FunkotEventType::Finished {
            saw_finished = true;
        }
    }
    assert!(saw_finished, "FINISHED should be queued for empty playlist");
    // SAFETY: engine came from funkot_engine_new and is not used again.
    unsafe {
        funkot_engine_free(engine);
    }

    let bad: &[u8] = b"bad\xffpath\0";
    let bad_ptr = bad.as_ptr().cast::<c_char>();
    let path_ptrs = [bad_ptr];
    err = [0i8; 128];
    let engine =
        // SAFETY: each pointer is null or a live local with the length passed.
        unsafe { funkot_engine_new(&options, path_ptrs.as_ptr(), 1, err.as_mut_ptr(), err.len()) };
    assert!(engine.is_null());
    // SAFETY: write_err always NUL-terminates err.
    let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy();
    assert!(msg.contains("UTF-8"), "err={msg}");

    // SAFETY: null pointers are documented as accepted.
    unsafe {
        funkot_engine_free(std::ptr::null_mut());
        funkot_engine_stop(std::ptr::null_mut());
    }

    assert_eq!(
        // SAFETY: null pointers are documented as accepted.
        unsafe { funkot_engine_poll_event(std::ptr::null_mut(), std::ptr::null_mut()) },
        0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_path_truncation_valid_utf8() {
    let dir = temp_dir("trunc");
    let cache = dir.join("cache");
    let _ = std::fs::create_dir_all(&cache);

    // Build a path longer than 512 bytes via nested directories (NAME_MAX is 255).
    let mut deep = dir.clone();
    for _ in 0..8 {
        deep = deep.join("x".repeat(80));
        std::fs::create_dir_all(&deep).expect("mkdir");
    }
    let track_path = deep.join("track.wav");
    let full = track_path.to_str().expect("utf-8 path");
    assert!(full.len() > 512, "test setup path len={}", full.len());

    let audio = synth_track(180.0, 16, 8, 8, 44_100);
    write_wav(&track_path, &audio).expect("write wav");

    let cache_c = c_path(&cache);
    let track_c = c_path(&track_path);
    let path_ptrs = [track_c.as_ptr()];
    let options = default_test_options(cache_c.as_c_str());

    let engine =
        // SAFETY: each pointer is null or a live local with the length passed.
        unsafe { funkot_engine_new(&options, path_ptrs.as_ptr(), 1, std::ptr::null_mut(), 0) };
    assert!(!engine.is_null());

    let mut buf = vec![0.0f32; 1024 * 2];
    let mut started_path = None;
    for _ in 0..10_000_000 {
        // SAFETY: engine is live and unshared; buf holds two samples per frame.
        let _ = unsafe { funkot_engine_render(engine, buf.as_mut_ptr(), 1024) };
        let mut event = FunkotEvent {
            type_: FunkotEventType::None,
            track_index: -1,
            path: [0; 512],
            detail: [0; 256],
        };
        // SAFETY: engine is live and unshared; event is a valid local.
        while unsafe { funkot_engine_poll_event(engine, &mut event) } == 1 {
            if event.type_ == FunkotEventType::TrackStarted {
                let s = event_path_str(&event).to_string();
                assert!(s.len() < 512);
                assert!(
                    full.starts_with(&s),
                    "truncated path is not a prefix:\n  got={s}\n  full={full}"
                );
                assert!(s.len() < full.len());
                started_path = Some(s);
                break;
            }
        }
        if started_path.is_some() {
            break;
        }
    }
    assert!(started_path.is_some(), "TRACK_STARTED not observed");

    // SAFETY: engine came from funkot_engine_new and is not used again.
    unsafe {
        funkot_engine_free(engine);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn strip_c_and_rust_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            let ch = src[i..].chars().next().expect("valid utf-8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn count_params(params: &str) -> usize {
    let trimmed = params.trim();
    if trimmed.is_empty() || trimmed == "void" {
        return 0;
    }
    trimmed
        .split(',')
        .filter(|part| !part.trim().is_empty())
        .count()
}

fn extract_braced_body<'a>(text: &'a str, marker: &str) -> &'a str {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("missing `{marker}` while checking funkot-core/src/ffi.rs vs include/funkot.h"));
    let after = &text[start + marker.len()..];
    let open = after
        .find('{')
        .unwrap_or_else(|| panic!("missing `{{` after `{marker}`"));
    let body_start = open + 1;
    let close = after[body_start..]
        .find('}')
        .unwrap_or_else(|| panic!("missing `}}` after `{marker}`"));
    &after[body_start..body_start + close]
}

fn parse_rust_ffi_exports(src: &str) -> Vec<(String, usize)> {
    let clean = strip_c_and_rust_comments(src).replace("\r\n", "\n");
    let mut exports = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = clean[search_from..].find("#[no_mangle]") {
        let pos = search_from + rel + "#[no_mangle]".len();
        let rest = &clean[pos..];
        let fn_rel = rest
            .find("fn ")
            .expect("expected `fn` after #[no_mangle] in funkot-core/src/ffi.rs");
        let after_fn = rest[fn_rel + 3..].trim_start();
        let paren_open = after_fn.find('(').expect("expected `(` in ffi export");
        let name = after_fn[..paren_open].trim().to_string();
        let paren_close = after_fn[paren_open + 1..]
            .find(')')
            .expect("expected `)` in ffi export");
        let params = &after_fn[paren_open + 1..paren_open + 1 + paren_close];
        exports.push((name, count_params(params)));
        search_from = pos + fn_rel + 3;
    }
    exports.sort();
    exports
}

fn parse_c_header_exports(header: &str) -> Vec<(String, usize)> {
    let stripped = strip_c_and_rust_comments(header).replace("\r\n", "\n");
    let no_pp: String = stripped
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let mut exports = Vec::new();
    for stmt in no_pp.split(';') {
        let s = stmt.trim();
        if s.is_empty() || s.starts_with("typedef ") || !s.contains('(') {
            continue;
        }
        let paren_open = s.find('(').expect("`(`");
        let paren_close = s.rfind(')').expect("`)`");
        let before = s[..paren_open].trim();
        let name = before
            .split(|c: char| c.is_whitespace() || c == '*')
            .rfind(|part| !part.is_empty())
            .expect("function name in include/funkot.h")
            .to_string();
        let params = &s[paren_open + 1..paren_close];
        exports.push((name, count_params(params)));
    }
    exports.sort();
    exports
}

fn parse_rust_struct_fields(src: &str, name: &str) -> Vec<(String, Option<usize>)> {
    let clean = strip_c_and_rust_comments(src).replace("\r\n", "\n");
    let body = extract_braced_body(&clean, &format!("pub struct {name}"));
    body.split(',')
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let colon = trimmed.find(':')?;
            let raw_name = trimmed[..colon].trim();
            let field_name = raw_name.strip_prefix("pub ").unwrap_or(raw_name).trim();
            let normalized = if field_name == "type_" {
                "type"
            } else {
                field_name
            };
            let ty = trimmed[colon + 1..].trim();
            let array_len = ty.strip_prefix('[').and_then(|inner| {
                let semi = inner.find(';')?;
                let end = inner.find(']')?;
                inner[semi + 1..end].trim().parse::<usize>().ok()
            });
            Some((normalized.to_string(), array_len))
        })
        .collect()
}

fn parse_c_struct_fields(header: &str, name: &str) -> Vec<(String, Option<usize>)> {
    let clean = strip_c_and_rust_comments(header).replace("\r\n", "\n");
    let body = extract_braced_body(&clean, &format!("typedef struct {name}"));
    body.split(';')
        .filter_map(|decl| {
            let trimmed = decl.trim();
            if trimmed.is_empty() {
                return None;
            }
            let last_tok = trimmed.split_whitespace().last()?;
            if let Some(bracket) = last_tok.find('[') {
                let end = last_tok.find(']').expect("closing `]` in C struct field");
                let len = last_tok[bracket + 1..end]
                    .trim()
                    .parse::<usize>()
                    .expect("array length in C struct field");
                Some((last_tok[..bracket].to_string(), Some(len)))
            } else {
                Some((last_tok.trim_start_matches('*').to_string(), None))
            }
        })
        .collect()
}

fn camel_to_upper_snake(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len() + 4);
    for (idx, ch) in ident.chars().enumerate() {
        if ch.is_uppercase() && idx > 0 {
            out.push('_');
        }
        for up in ch.to_uppercase() {
            out.push(up);
        }
    }
    out
}

fn parse_rust_enum_variants(src: &str, name: &str) -> Vec<(String, i32)> {
    let clean = strip_c_and_rust_comments(src).replace("\r\n", "\n");
    let body = extract_braced_body(&clean, &format!("pub enum {name}"));
    body.split(',')
        .filter_map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (variant, val) = trimmed.split_once('=')?;
            let c_name = format!("FUNKOT_EVENT_{}", camel_to_upper_snake(variant.trim()));
            let num = val.trim().parse::<i32>().expect("enum discriminant");
            Some((c_name, num))
        })
        .collect()
}

fn parse_c_enum_variants(header: &str, name: &str) -> Vec<(String, i32)> {
    let clean = strip_c_and_rust_comments(header).replace("\r\n", "\n");
    let body = extract_braced_body(&clean, &format!("typedef enum {name}"));
    body.split(',')
        .filter_map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (variant, val) = trimmed.split_once('=')?;
            let num = val.trim().parse::<i32>().expect("C enum discriminant");
            Some((variant.trim().to_string(), num))
        })
        .collect()
}

#[test]
fn ffi_header_matches_rust_exports_and_types() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let rust_path = manifest_dir.join("src/ffi.rs");
    let header_path = manifest_dir.join("../include/funkot.h");
    let rust_src = std::fs::read_to_string(&rust_path).expect("read funkot-core/src/ffi.rs");
    let header_src = std::fs::read_to_string(&header_path).expect("read include/funkot.h");

    let rust_exports = parse_rust_ffi_exports(&rust_src);
    let header_exports = parse_c_header_exports(&header_src);
    assert!(
        !rust_exports.is_empty(),
        "parsed zero #[no_mangle] exports from funkot-core/src/ffi.rs"
    );
    assert_eq!(
        rust_exports, header_exports,
        "funkot-core/src/ffi.rs and include/funkot.h disagree on exported functions; update both files together"
    );

    for struct_name in ["FunkotOptions", "FunkotEvent"] {
        let rust_fields = parse_rust_struct_fields(&rust_src, struct_name);
        let header_fields = parse_c_struct_fields(&header_src, struct_name);
        assert!(
            !rust_fields.is_empty(),
            "parsed zero fields for {struct_name} in funkot-core/src/ffi.rs"
        );
        assert_eq!(
            rust_fields, header_fields,
            "funkot-core/src/ffi.rs and include/funkot.h disagree on {struct_name} fields; update both files together"
        );
    }

    let rust_variants = parse_rust_enum_variants(&rust_src, "FunkotEventType");
    let header_variants = parse_c_enum_variants(&header_src, "FunkotEventType");
    assert!(
        !rust_variants.is_empty(),
        "parsed zero variants for FunkotEventType in funkot-core/src/ffi.rs"
    );
    assert_eq!(
        rust_variants, header_variants,
        "funkot-core/src/ffi.rs and include/funkot.h disagree on FunkotEventType variants; update both files together"
    );
}
