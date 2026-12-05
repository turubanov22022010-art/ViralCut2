//! Распознаём речь в SRT, для рендера создаём ASS в координатах кадра.

use crate::ffmpeg::{ensure_file, Toolchain};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_SIZE_PX: u32 = 84;
pub const DEFAULT_Y_PERCENT: f64 = 60.0;
pub const DEFAULT_OUTLINE_PX: f64 = 2.5;
pub const DEFAULT_COLOR: &str = "#FFFFFF";
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleStyle {
    #[serde(default = "default_size")]
    pub size: u32,
    #[serde(default = "default_x")]
    pub x_percent: f64,
    #[serde(default = "default_y")]
    pub y_percent: f64,
    #[serde(default = "default_color")]
    pub color: String,
    #[serde(default = "default_outline")]
    pub outline: f64,
    /// Стиль из редактора: classic, dense, karaoke, kinetic, hand, neon, meme,
    /// plate, stroke, shadow, caps, minimal. Неизвестное значение — classic.
    #[serde(default = "default_style_id")]
    pub style_id: String,
    /// Имя шрифта (из встроенных 26 кириллических TTF или системный). Пусто — шрифт стиля.
    #[serde(default)]
    pub font: String,
    /// Принудительный КАПС поверх стиля.
    #[serde(default)]
    pub uppercase: bool,
}

fn default_style_id() -> String {
    "classic".to_string()
}

/// Все стили, которые ядро умеет вжигать в кадр (см. `ass_spec`).
pub const STYLE_IDS: [&str; 12] = [
    "classic", "dense", "karaoke", "kinetic", "hand", "neon", "meme", "plate",
    "stroke", "shadow", "caps", "minimal",
];

/// Проверка стиля до рендера: опечатка должна падать понятной ошибкой,
/// а не молча превращаться в классику.
pub fn normalize_style_id(raw: &str) -> Result<String, String> {
    let value = raw.trim().to_ascii_lowercase();
    if STYLE_IDS.contains(&value.as_str()) {
        return Ok(value);
    }
    Err(format!(
        "неизвестный стиль субтитров «{raw}»: допустимы {}",
        STYLE_IDS.join(", ")
    ))
}

fn default_size() -> u32 {
    DEFAULT_SIZE_PX
}
pub fn default_x() -> f64 {
    50.0
}
fn default_y() -> f64 {
    DEFAULT_Y_PERCENT
}
fn default_color() -> String {
    DEFAULT_COLOR.to_string()
}
fn default_outline() -> f64 {
    DEFAULT_OUTLINE_PX
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            size: DEFAULT_SIZE_PX,
            x_percent: default_x(),
            y_percent: DEFAULT_Y_PERCENT,
            color: DEFAULT_COLOR.to_string(),
            outline: DEFAULT_OUTLINE_PX,
            style_id: default_style_id(),
            font: String::new(),
            uppercase: false,
        }
    }
}

impl SubtitleStyle {
    pub fn normalized(&self) -> SubtitleStyle {
        SubtitleStyle {
            size: self.size.clamp(40, 160),
            x_percent: if self.x_percent.is_finite() {
                self.x_percent.clamp(0.0, 100.0)
            } else {
                default_x()
            },
            y_percent: if self.y_percent.is_finite() {
                self.y_percent.clamp(0.0, 100.0)
            } else {
                DEFAULT_Y_PERCENT
            },
            color: normalize_color(&self.color),
            outline: if self.outline.is_finite() {
                self.outline.clamp(0.0, 8.0)
            } else {
                DEFAULT_OUTLINE_PX
            },
            style_id: self.style_id.clone(),
            font: self.font.trim().chars().take(64).collect(),
            uppercase: self.uppercase,
        }
    }

    /// ASS-цвет: &HAABBGGRR (альфа 00 = непрозрачный).
    pub fn ass_primary(&self) -> String {
        let color = normalize_color(&self.color);
        let rgb = color.trim_start_matches('#');
        let r = u8::from_str_radix(&rgb[0..2], 16).unwrap_or(255);
        let g = u8::from_str_radix(&rgb[2..4], 16).unwrap_or(255);
        let b = u8::from_str_radix(&rgb[4..6], 16).unwrap_or(255);
        format!("&H00{b:02X}{g:02X}{r:02X}")
    }
}

fn normalize_color(raw: &str) -> String {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if body.len() == 6 && body.chars().all(|ch| ch.is_ascii_hexdigit()) {
        format!("#{}", body.to_uppercase())
    } else {
        DEFAULT_COLOR.to_string()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcript {
    pub srt_path: String,
    /// Первые строки — для кнопки «Проверить текст».
    pub lines: Vec<String>,
    pub segments: usize,
    pub cached: bool,
    pub language: String,
}

#[derive(Debug, Clone)]
pub struct WhisperTools {
    pub cli: PathBuf,
    pub model: PathBuf,
}

impl WhisperTools {
    pub fn discover() -> Result<WhisperTools, String> {
        let cli = find_whisper_cli()?;
        let model = find_whisper_model()?;
        Ok(WhisperTools { cli, model })
    }
}

/// Язык для whisper: `auto`, `ru`, `en`. Остальное отвергаем заранее.
pub fn normalize_lang(raw: &str) -> Result<String, String> {
    let value = raw.trim().to_lowercase();
    match value.as_str() {
        "" | "auto" | "авто" => Ok("auto".to_string()),
        "ru" | "русский" => Ok("ru".to_string()),
        "en" | "английский" | "english" => Ok("en".to_string()),
        other => Err(format!(
            "неизвестный язык субтитров «{other}»: допустимы auto, ru, en"
        )),
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Первый выбор для кэша: ~/Library/Caches/ViralCut2/subs (macOS) или TEMP/subs.
pub fn cache_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir().join("Library/Caches/ViralCut2/subs")
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::temp_dir().join("ViralCut2/subs")
    }
}

/// Каталог, в который реально можно писать: основной кэш, а если он недоступен
/// (песочница, чужой HOME) — системный TEMP. Приложение не должно падать из-за
/// прав на кэш.
pub fn ensure_cache_dir() -> Result<PathBuf, String> {
    let primary = cache_dir();
    if fs::create_dir_all(&primary).is_ok() {
        return Ok(primary);
    }
    let fallback = std::env::temp_dir().join("ViralCut2").join("subs");
    fs::create_dir_all(&fallback).map_err(|e| {
        format!(
            "не удалось создать кэш субтитров ни в {}, ни в {}: {e}",
            primary.display(),
            fallback.display()
        )
    })?;
    Ok(fallback)
}

fn cache_path(dir: &Path, source: &Path, lang: &str) -> Result<PathBuf, String> {
    let meta = fs::metadata(source)
        .map_err(|e| format!("не удалось прочитать {}: {e}", source.display()))?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let stem = source
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string());
    let name = format!(
        "{}-{}-{}-{}.srt",
        safe_file_stem(&stem),
        lang,
        meta.len(),
        modified
    );
    Ok(dir.join(name))
}

/// Ищет уже готовый кэшированный SRT для файла (проверяет ru, auto, en),
/// чтобы анализ моментов мог учитывать смысл речи без повторного запуска whisper.
pub fn find_cached_cues(source: &Path) -> Option<(String, Vec<Cue>)> {
    let cache = ensure_cache_dir().ok()?;
    for lang in ["ru", "auto", "en"] {
        let Ok(path) = cache_path(&cache, source, lang) else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let cues = parse_srt(&text);
        if !cues.is_empty() {
            return Some((path.to_string_lossy().into_owned(), cues));
        }
    }
    None
}

/// Форматирует список реплик в валидный UTF-8 SRT.
pub fn format_srt(cues: &[Cue]) -> String {
    fn srt_tc(seconds: f64) -> String {
        let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
        let h = total_ms / 3_600_000;
        let m = (total_ms % 3_600_000) / 60_000;
        let s = (total_ms % 60_000) / 1_000;
        let ms = total_ms % 1_000;
        format!("{h:02}:{m:02}:{s:02},{ms:03}")
    }
    let mut out = String::new();
    for (idx, cue) in cues.iter().enumerate() {
        let text = cue.text.trim();
        if text.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            srt_tc(cue.start),
            srt_tc(cue.end.max(cue.start + 0.2)),
            text
        ));
    }
    out
}

/// Возвращает уже готовый кэшированный Transcript для источника, если он есть на диске.
pub fn cached_transcript(source: &Path, preferred_lang: &str) -> Option<Transcript> {
    let cache = ensure_cache_dir().ok()?;
    let norm_pref = normalize_lang(preferred_lang).unwrap_or_else(|_| "ru".to_string());
    let langs: &[&str] = match norm_pref.as_str() {
        "ru" => &["ru"],
        "en" => &["en"],
        _ => &["ru", "auto"],
    };
    for &lang in langs {
        let Ok(path) = cache_path(&cache, source, lang) else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let cues = parse_srt(&text);
        if !cues.is_empty() {
            return Some(Transcript {
                srt_path: path.to_string_lossy().into_owned(),
                lines: preview_lines(&cues, 3),
                segments: cues.len(),
                cached: true,
                language: lang.to_string(),
            });
        }
    }
    None
}

#[cfg(windows)]
fn win_short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    extern "system" {
        fn GetShortPathNameW(
            long_path: *const u16,
            short_path: *mut u16,
            buffer_len: u32,
        ) -> u32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
    if written == 0 || written >= needed {
        return None;
    }
    buf.truncate(written as usize);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
}

fn whisper_work_dir() -> PathBuf {
    let primary = std::env::temp_dir().join("vc2w");
    let _ = fs::create_dir_all(&primary);

    #[cfg(windows)]
    {
        if primary.to_string_lossy().is_ascii() {
            return primary;
        }
        if let Some(short) = win_short_path(&primary) {
            if short.to_string_lossy().is_ascii() {
                return short;
            }
        }
        if let Some(public_dir) = std::env::var_os("PUBLIC") {
            let fallback = PathBuf::from(public_dir).join("ViralCut2_tmp");
            if fs::create_dir_all(&fallback).is_ok() && fallback.to_string_lossy().is_ascii() {
                return fallback;
            }
        }
    }

    primary
}

fn whisper_arg_path(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if s.is_ascii() {
            return s.into_owned();
        }
        if let Some(short) = win_short_path(path) {
            let short_s = short.to_string_lossy();
            if short_s.is_ascii() {
                return short_s.into_owned();
            }
        }
        s.into_owned()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn parse_detected_lang(line: &str) -> Option<String> {
    let rest = line.split("auto-detected language:").nth(1)?;
    let code = rest.split_whitespace().next()?.trim().to_ascii_lowercase();
    if code != "ru" && code != "en" {
        return None;
    }
    if let Some(p_part) = rest.split("p =").nth(1) {
        let num: String = p_part
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if let Ok(prob) = num.parse::<f64>() {
            if prob < 0.75 {
                return None;
            }
        }
    }
    Some(code)
}

fn run_whisper_wav(
    tc: &Toolchain,
    tools: &WhisperTools,
    wav: &Path,
    lang: &str,
    srt_path: &Path,
    on_pct: &mut dyn FnMut(f64),
) -> Result<(Vec<Cue>, Option<String>), String> {
    match run_whisper_once(tc, tools, wav, lang, srt_path, false, on_pct) {
        Ok(res) => Ok(res),
        Err(first_err) => {
            if crate::ffmpeg::cancel_requested() {
                return Err(first_err);
            }
            let is_whisper_cpp = tools
                .cli
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("whisper-cli"));
            if !is_whisper_cpp {
                return Err(first_err);
            }
            let _ = fs::remove_file(srt_path);
            run_whisper_once(tc, tools, wav, lang, srt_path, true, on_pct)
                .map_err(|cpu_err| format!("{first_err} (CPU fallback: {cpu_err})"))
        }
    }
}

fn run_whisper_once(
    tc: &Toolchain,
    tools: &WhisperTools,
    wav: &Path,
    lang: &str,
    srt_path: &Path,
    no_gpu: bool,
    on_pct: &mut dyn FnMut(f64),
) -> Result<(Vec<Cue>, Option<String>), String> {
    let work_dir = whisper_work_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_srt = work_dir.join(format!("out-{}-{nanos}.srt", std::process::id()));
    let prefix = tmp_srt.with_extension("");

    let (model_arg, custom_cwd): (String, Option<PathBuf>) = {
        let raw = whisper_arg_path(&tools.model);
        #[cfg(windows)]
        {
            if !raw.is_ascii() {
                if let (Some(parent), Some(fname)) = (tools.model.parent(), tools.model.file_name()) {
                    if fname.to_string_lossy().is_ascii() {
                        (fname.to_string_lossy().into_owned(), Some(parent.to_path_buf()))
                    } else {
                        (raw, None)
                    }
                } else {
                    (raw, None)
                }
            } else {
                (raw, None)
            }
        }
        #[cfg(not(windows))]
        {
            (raw, None)
        }
    };

    let threads = tc.limits.threads().to_string();
    let mut args: Vec<String> = vec![
        "-m".into(),
        model_arg,
        "-f".into(),
        whisper_arg_path(wav),
        "-l".into(),
        lang.to_string(),
        "-t".into(),
        threads,
        "-osrt".into(),
        "-of".into(),
        prefix.to_string_lossy().into_owned(),
        "-pp".into(),
    ];
    if no_gpu {
        args.push("-ng".into());
    }

    let mut cmd = crate::resources::command(&tools.cli, tc.limits);
    if let Some(cwd) = custom_cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "не удалось запустить локальный движок субтитров ({}): {e}",
                tools.cli.display()
            )
        })?;

    let (tx, rx) = std::sync::mpsc::channel::<f64>();

    let tx_err = tx.clone();
    let stderr_handle = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            let mut tail: Vec<String> = Vec::new();
            let mut detected_lang: Option<String> = None;
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(pct) = parse_whisper_progress(&line) {
                    let _ = tx_err.send(pct);
                }
                if detected_lang.is_none() {
                    detected_lang = parse_detected_lang(&line);
                }
                tail.push(line);
                if tail.len() > 16 {
                    tail.remove(0);
                }
            }
            (tail.join("
"), detected_lang)
        })
    });

    let tx_out = tx.clone();
    let stdout_handle = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(pct) = parse_whisper_progress(&line) {
                    let _ = tx_out.send(pct);
                }
            }
        })
    });
    drop(tx);

    let mut max_pct = 0.0_f64;
    loop {
        if crate::ffmpeg::cancel_requested() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&tmp_srt);
            return Err("остановлено пользователем".to_string());
        }
        match rx.recv_timeout(std::time::Duration::from_millis(120)) {
            Ok(pct) => {
                if pct > max_pct {
                    max_pct = pct;
                    on_pct(max_pct);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    if let Some(h) = stdout_handle {
        let _ = h.join();
    }
    let (err_tail, detected_lang) = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let status = child
        .wait()
        .map_err(|e| format!("не удалось дождаться завершения распознавания: {e}"))?;

    if !status.success() {
        let _ = fs::remove_file(&tmp_srt);
        return Err(format!("ошибка распознавания речи: {}", tail_text(&err_tail)));
    }
    if !tmp_srt.is_file() {
        return Ok((Vec::new(), detected_lang));
    }

    if let Some(parent) = srt_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::copy(&tmp_srt, srt_path).map_err(|e| {
        format!(
            "не удалось сохранить SRT из {} в {}: {e}",
            tmp_srt.display(),
            srt_path.display()
        )
    })?;
    let _ = fs::remove_file(&tmp_srt);

    let cues = load_cues_from_path(srt_path)?;
    Ok((cues, detected_lang))
}

fn merge_time_windows(raw: &[(f64, f64)], media_dur: f64) -> Vec<(f64, f64)> {
    let mut items: Vec<(f64, f64)> = raw
        .iter()
        .filter_map(|&(s, e)| {
            if !s.is_finite() || !e.is_finite() || e <= s + 0.1 {
                return None;
            }
            let from = (s - 0.8).max(0.0);
            let to = if media_dur > 0.0 {
                (e + 0.8).min(media_dur)
            } else {
                e + 0.8
            };
            (to > from + 0.2).then_some((from, to))
        })
        .collect();
    items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (s, e) in items {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 + 3.0 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

/// Расшифровка файла целиком. Повторный вызов берёт готовый SRT из кэша.
pub fn transcribe(
    tc: &Toolchain,
    source: &Path,
    lang: &str,
    progress: &mut dyn FnMut(f64, &str),
) -> Result<Transcript, String> {
    transcribe_with_options(tc, source, lang, None, false, progress)
}

/// Расшифровка речи локально (офлайн): поддерживает как весь файл, так и быстрый режим
/// только по выбранным клипам пачки (`windows`), чтобы на часовых видео субтитры делались за секунды.
pub fn transcribe_with_options(
    tc: &Toolchain,
    source: &Path,
    lang: &str,
    windows: Option<&[(f64, f64)]>,
    force: bool,
    progress: &mut dyn FnMut(f64, &str),
) -> Result<Transcript, String> {
    ensure_file(source)?;
    let lang = normalize_lang(lang)?;
    let tools = WhisperTools::discover()?;

    let info = crate::media::probe(tc, source).ok();
    if let Some(ref m) = info {
        if !m.has_audio {
            return Err("в этом видео нет звуковой дорожки — добавьте реплики вручную или загрузите .srt".to_string());
        }
    }
    let media_dur = info.as_ref().map(|m| m.duration).unwrap_or(0.0);

    let cache = ensure_cache_dir()?;
    let full_srt_path = cache_path(&cache, source, &lang)?;
    if !force && full_srt_path.is_file() {
        if let Ok(text) = fs::read_to_string(&full_srt_path) {
            let cues = parse_srt(&text);
            if !cues.is_empty() {
                return Ok(Transcript {
                    srt_path: full_srt_path.to_string_lossy().into_owned(),
                    lines: preview_lines(&cues, 3),
                    segments: cues.len(),
                    cached: true,
                    language: lang,
                });
            }
        }
    }

    // Проверяем, выгодно ли распознать только окна выбранных клипов.
    let merged_wins = windows
        .map(|w| merge_time_windows(w, media_dur))
        .unwrap_or_default();
    let win_sum: f64 = merged_wins.iter().map(|(s, e)| e - s).sum();
    let use_slice_mode = !merged_wins.is_empty()
        && win_sum > 0.3
        && (media_dur <= 0.0 || (media_dur > 90.0 && win_sum < media_dur * 0.72));

    if use_slice_mode {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        full_srt_path.to_string_lossy().hash(&mut hasher);
        for &(s, e) in &merged_wins {
            ((s * 10.0).round() as i64).hash(&mut hasher);
            ((e * 10.0).round() as i64).hash(&mut hasher);
        }
        let slice_srt_path = cache.join(format!("clips-{lang}-{:016x}.srt", hasher.finish()));
        if !force && slice_srt_path.is_file() {
            if let Ok(text) = fs::read_to_string(&slice_srt_path) {
                let cues = parse_srt(&text);
                if !cues.is_empty() {
                    return Ok(Transcript {
                        srt_path: slice_srt_path.to_string_lossy().into_owned(),
                        lines: preview_lines(&cues, 3),
                        segments: cues.len(),
                        cached: true,
                        language: lang,
                    });
                }
            }
        }

        let total_wins = merged_wins.len();
        let mut combined_cues: Vec<Cue> = Vec::new();
        let mut completed_dur = 0.0f64;
        let mut effective_lang = lang.clone();

        for (idx, &(w_start, w_end)) in merged_wins.iter().enumerate() {
            let w_dur = (w_end - w_start).max(0.3);
            let base_share = completed_dur / win_sum.max(0.3);
            let span_share = w_dur / win_sum.max(0.3);
            let wav = temp_path("wav");
            let seg_srt = temp_path("srt");

            let extract_msg = format!(
                "Извлекаю речь клипа {} из {} ({:.0} с)…",
                idx + 1,
                total_wins,
                w_dur
            );
            progress((base_share * 95.0).clamp(1.0, 95.0), &extract_msg);
            let extracted = tc.extract_wav_slice(source, w_start, w_dur, &wav, &mut |p| {
                let cur = (base_share + span_share * (p / 100.0) * 0.2) * 95.0;
                progress(cur.clamp(1.0, 96.0), &extract_msg);
            });
            if let Err(err) = extracted {
                let _ = fs::remove_file(&wav);
                let _ = fs::remove_file(&seg_srt);
                return Err(format!("не удалось извлечь звук клипа: {err}"));
            }

            let recog_msg = format!(
                "Локальное распознавание речи (клип {} из {})…",
                idx + 1,
                total_wins
            );
            let res = run_whisper_wav(tc, &tools, &wav, &effective_lang, &seg_srt, &mut |wp| {
                let cur = (base_share + span_share * (0.2 + (wp / 100.0) * 0.8)) * 95.0;
                progress(cur.clamp(2.0, 98.0), &recog_msg);
            });
            let _ = fs::remove_file(&wav);
            let _ = fs::remove_file(&seg_srt);
            let _ = fs::remove_file(seg_srt.with_extension("words.json"));
            let (seg_cues, detected) = res?;
            if effective_lang == "auto" && !seg_cues.is_empty() {
                if let Some(dl) = detected {
                    effective_lang = dl;
                }
            }
            for mut cue in seg_cues {
                cue.start += w_start;
                cue.end += w_start;
                for w in &mut cue.words {
                    w.start += w_start;
                    w.end += w_start;
                }
                combined_cues.push(cue);
            }
            completed_dur += w_dur;
        }

        if combined_cues.is_empty() {
            return Err(
                "В выбранных клипах не обнаружена разборчивая речь — проверьте громкость или добавьте реплику вручную"
                    .to_string(),
            );
        }

        let formatted = format_srt(&combined_cues);
        fs::write(&slice_srt_path, &formatted)
            .map_err(|e| format!("не удалось сохранить SRT {}: {e}", slice_srt_path.display()))?;
        if let Ok(words_json) = serde_json::to_string(&combined_cues) {
            let _ = fs::write(slice_srt_path.with_extension("words.json"), words_json);
        }

        progress(100.0, "Локальные субтитры готовы");
        return Ok(Transcript {
            srt_path: slice_srt_path.to_string_lossy().into_owned(),
            lines: preview_lines(&combined_cues, 3),
            segments: combined_cues.len(),
            cached: false,
            language: lang,
        });
    }

    if let Some(parent) = full_srt_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("не удалось создать кэш {}: {e}", parent.display()))?;
    }

    let wav = temp_path("wav");
    progress(2.0, "Извлекаю звук 16 кГц для локального распознавания…");
    let prepared = tc.extract_wav(source, &wav, media_dur, &mut |p| {
        progress(2.0 + p * 0.18, "Извлекаю звук 16 кГц…");
    });
    if let Err(err) = prepared {
        let _ = fs::remove_file(&wav);
        return Err(format!("не удалось подготовить звук для распознавания: {err}"));
    }

    progress(20.0, "Локальное распознавание речи (офлайн Whisper)…");
    let cues_res = run_whisper_wav(tc, &tools, &wav, &lang, &full_srt_path, &mut |percent| {
        progress(20.0 + percent * 0.78, "Локальное распознавание речи (офлайн Whisper)…");
    });
    let _ = fs::remove_file(&wav);
    let (cues, detected) = cues_res?;
    let final_lang = if lang == "auto" {
        detected.unwrap_or(lang)
    } else {
        lang
    };

    if cues.is_empty() {
        let _ = fs::remove_file(&full_srt_path);
        return Err(
            "В звуковой дорожке не распознано ни одной реплики — проверьте звук или добавьте субтитры вручную"
                .to_string(),
        );
    }

    progress(100.0, "Локальные субтитры готовы");
    Ok(Transcript {
        srt_path: full_srt_path.to_string_lossy().into_owned(),
        lines: preview_lines(&cues, 3),
        segments: cues.len(),
        cached: false,
        language: final_lang,
    })
}

/// Прогресс whisper.cpp: `whisper_print_progress_callback: progress =  42%`.
pub fn parse_whisper_progress(line: &str) -> Option<f64> {
    let marker = "progress =";
    let at = line.find(marker)?;
    let rest = line[at + marker.len()..].trim();
    let number: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    number.parse::<f64>().ok().map(|value| value.clamp(0.0, 100.0))
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CueWord {
    pub word: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<CueWord>,
}

/// Читает SRT и (если рядом лежит `<prefix>.words.json` от local_whisper) подцепляет
/// точные голосовые таймкоды каждого слова для идеальной синхронизации караоке.
pub fn load_cues_from_path(srt_path: &Path) -> Result<Vec<Cue>, String> {
    let text = fs::read_to_string(srt_path)
        .map_err(|e| format!("не удалось прочитать SRT {}: {e}", srt_path.display()))?;
    let mut cues = parse_srt(&text);
    let words_path = srt_path.with_extension("words.json");
    if words_path.is_file() {
        if let Ok(raw_json) = fs::read_to_string(&words_path) {
            if let Ok(rich) = serde_json::from_str::<Vec<Cue>>(&raw_json) {
                if rich.len() == cues.len() {
                    for (cue, rich_cue) in cues.iter_mut().zip(rich.into_iter()) {
                        if cue.text.trim() == rich_cue.text.trim() && !rich_cue.words.is_empty() {
                            cue.words = rich_cue.words;
                        }
                    }
                }
            }
        }
    }
    Ok(cues)
}

/// Разбор SRT: номер, таймкод, текст. Устойчив к лишним пробелам и BOM.
pub fn parse_srt(text: &str) -> Vec<Cue> {
    let clean = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut cues: Vec<Cue> = Vec::new();

    for block in clean.split("\n\n") {
        let lines: Vec<&str> = block.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let time_index = lines
            .iter()
            .position(|line| line.contains("-->"))
            .unwrap_or(usize::MAX);
        if time_index == usize::MAX {
            continue;
        }
        let Some((start, end)) = parse_timecode_pair(lines[time_index]) else {
            continue;
        };
        let text = lines[time_index + 1..]
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            continue;
        }
         cues.push(Cue {
            start,
            end,
            text,
            words: Vec::new(),
        });
    }
    cues
}

fn parse_timecode_pair(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    Some((parse_timecode(left.trim())?, parse_timecode(right.trim())?))
}

fn parse_timecode(raw: &str) -> Option<f64> {
    let value = raw.trim().replace(',', ".");
    let mut parts = value.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

fn preview_lines(cues: &[Cue], limit: usize) -> Vec<String> {
    cues.iter()
        .take(limit)
        .map(|cue| cue.text.clone())
        .collect()
}

fn clip_cues_slice(cues: &[Cue], offset: f64, duration: f64) -> Vec<Cue> {
    cues.iter()
        .cloned()
        .filter_map(|mut cue| {
            cue.start = (cue.start - offset).max(0.0);
            cue.end = (cue.end - offset).min(duration);
            if cue.end <= cue.start + 0.05 {
                return None;
            }
            if !cue.words.is_empty() {
                cue.words = cue
                    .words
                    .into_iter()
                    .filter_map(|mut w| {
                        w.start = (w.start - offset).clamp(cue.start, cue.end);
                        w.end = (w.end - offset).clamp(w.start + 0.04, cue.end);
                        (w.end > w.start).then_some(w)
                    })
                    .collect();
            }
            Some(cue)
        })
        .collect()
}

#[cfg(test)]
fn clip_cues(text: &str, offset: f64, duration: f64) -> Vec<Cue> {
    clip_cues_slice(&parse_srt(text), offset, duration)
}

fn ass_time(seconds: f64) -> String {
    let cs = (seconds * 100.0).round() as u64;
    format!("{}:{:02}:{:02}.{:02}", cs / 360000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssStyleKind {
    Classic,
    Dense,
    Karaoke,
    Kinetic,
    Hand,
    Neon,
    Meme,
    Plate,
    Stroke,
    Shadow,
    Caps,
    Minimal,
}

impl AssStyleKind {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dense" => Self::Dense,
            "karaoke" => Self::Karaoke,
            "kinetic" => Self::Kinetic,
            "hand" => Self::Hand,
            "neon" => Self::Neon,
            "meme" => Self::Meme,
            "plate" => Self::Plate,
            "stroke" => Self::Stroke,
            "shadow" => Self::Shadow,
            "caps" => Self::Caps,
            "minimal" => Self::Minimal,
            _ => Self::Classic,
        }
    }
}

/// Как стиль из редактора превращается в параметры ASS.
/// Задача — не «похоже на превью», а то же самое, вжигаемое в mp4.
struct AssSpec {
    font: &'static str,
    bold: i32,
    italic: i32,
    border_style: i32,
    scale_x: i32,
    spacing: f64,
    outline_scale: f64,
    shadow: f64,
    /// Цвет текста поверх пользовательского (ASS BGR).
    primary: Option<&'static str>,
    /// Цвет обводки, если отличается от чёрного.
    outline_color: Option<&'static str>,
    uppercase: bool,
    /// Прозрачная заливка, остаётся только обводка.
    hollow: bool,
    karaoke: bool,
    blur: f64,
}

/// #8b5cf6 → ASS BGR (неоновое свечение).
const ASS_ACCENT: &str = "&H00F65C8B";
/// Белый цвет ещё не произнесённых слов в караоке (1:1 как в превью).
const ASS_WHITE: &str = "&H00FFFFFF";
/// Полупрозрачная тёмная плашка для стилей Plate / Dense (`BorderStyle=3`).
const ASS_BOX_BG: &str = "&H3614100C";

#[cfg(target_os = "macos")]
const HAND_FONT: &str = "Caveat Bold";
#[cfg(not(target_os = "macos"))]
const HAND_FONT: &str = "Caveat Bold";

fn ass_spec(raw: &str) -> AssSpec {
    let base = AssSpec {
        font: "Montserrat ExtraBold",
        bold: -1,
        italic: 0,
        border_style: 1,
        scale_x: 100,
        spacing: 0.0,
        outline_scale: 1.9,
        shadow: 2.0,
        primary: None,
        outline_color: None,
        uppercase: false,
        hollow: false,
        karaoke: false,
        blur: 0.0,
    };
    match AssStyleKind::parse(raw) {
        AssStyleKind::Classic => base,
        AssStyleKind::Dense => AssSpec {
            font: "Inter Black",
            border_style: 3,
            spacing: -1.0,
            outline_scale: 5.5,
            shadow: 0.0,
            outline_color: Some(ASS_BOX_BG),
            ..base
        },
        AssStyleKind::Karaoke => AssSpec {
            karaoke: true,
            bold: -1,
            outline_scale: 2.0,
            shadow: 2.2,
            ..base
        },
        AssStyleKind::Kinetic => AssSpec {
            font: "Unbounded Bold",
            italic: -1,
            scale_x: 106,
            shadow: 3.0,
            outline_scale: 2.0,
            ..base
        },
        AssStyleKind::Hand => AssSpec {
            font: HAND_FONT,
            bold: 0,
            italic: -1,
            outline_scale: 1.7,
            shadow: 1.8,
            ..base
        },
        AssStyleKind::Neon => AssSpec {
            font: "Rubik ExtraBold",
            outline_scale: 2.4,
            shadow: 0.0,
            outline_color: Some(ASS_ACCENT),
            blur: 3.0,
            ..base
        },
        AssStyleKind::Meme => AssSpec {
            font: "Arial Black",
            uppercase: true,
            outline_scale: 2.8,
            shadow: 3.0,
            spacing: 1.0,
            ..base
        },
        AssStyleKind::Plate => AssSpec {
            font: "Manrope ExtraBold",
            border_style: 3,
            outline_scale: 8.5,
            shadow: 0.0,
            outline_color: Some(ASS_BOX_BG),
            ..base
        },
        AssStyleKind::Stroke => AssSpec {
            font: "Unbounded Bold",
            hollow: true,
            outline_scale: 2.3,
            shadow: 0.0,
            ..base
        },
        AssStyleKind::Shadow => AssSpec {
            font: "Geologica",
            shadow: 5.0,
            outline_scale: 0.9,
            ..base
        },
        AssStyleKind::Caps => AssSpec {
            font: "Oswald Bold",
            uppercase: true,
            spacing: 3.0,
            outline_scale: 2.0,
            shadow: 2.0,
            ..base
        },
        AssStyleKind::Minimal => AssSpec {
            font: "Golos Text Bold",
            bold: 0,
            outline_scale: 0.8,
            shadow: 2.0,
            ..base
        },
    }
}

fn resolve_ass_font(raw: &str, fallback: &str) -> String {
    match raw.trim() {
        "" => fallback.to_string(),
        "Montserrat" => "Montserrat ExtraBold".to_string(),
        "IBM Plex Sans Condensed" => "IBM Plex Sans Cond SmBld".to_string(),
        other => other.replace(',', " "),
    }
}

/// Разбивает длинную строку по словам так же, как превью (`max_chars`), соединяя через `\N`.
fn wrap_ass_words(words: &[String], max_chars: usize) -> Vec<Vec<usize>> {
    let limit = max_chars.max(10);
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut cur_len = 0usize;
    for (idx, word) in words.iter().enumerate() {
        let w_len = word.chars().count();
        let next_len = if current.is_empty() { w_len } else { cur_len + 1 + w_len };
        if !current.is_empty() && next_len > limit {
            lines.push(current);
            current = vec![idx];
            cur_len = w_len;
        } else {
            current.push(idx);
            cur_len = next_len;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Текст реплики в ASS: экранирование, КАПС, перенос строк и караоке по реальным таймингам слов.
fn ass_text_cue(cue: &Cue, spec: &AssSpec, max_chars_per_line: usize) -> String {
    let duration = (cue.end - cue.start).clamp(0.1, 600.0);
    let clean = cue
        .text
        .replace('\\', "\\\u{2060}")
        .replace('{', "\\{")
        .replace('}', "\\}");
    let clean = if spec.uppercase { clean.to_uppercase() } else { clean };
    let words: Vec<String> = clean.split_whitespace().map(str::to_string).collect();
    if words.is_empty() {
        return clean;
    }

    let lines = wrap_ass_words(&words, max_chars_per_line);
    if !spec.karaoke {
        return lines
            .into_iter()
            .map(|idxs| idxs.into_iter().map(|i| words[i].as_str()).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\\N");
    }

    // Если есть точные голосовые тайминги каждого слова от local_whisper — используем их (\k в сотых секунды).
    let shares_cs: Vec<u64> = if cue.words.len() == words.len() {
        let mut out_cs = Vec::with_capacity(words.len());
        let mut cursor = cue.start;
        for (i, w) in cue.words.iter().enumerate() {
            let target_end = if i + 1 == words.len() {
                cue.end
            } else {
                w.end.clamp(cursor + 0.04, cue.end)
            };
            let cs = ((target_end - cursor).max(0.04) * 100.0).round() as u64;
            out_cs.push(cs.max(1));
            cursor = target_end;
        }
        out_cs
    } else {
        let total_cs = (duration * 100.0).max(words.len() as f64) as u64;
        let weights: Vec<usize> = words.iter().map(|w| w.chars().count().max(1)).collect();
        let weight_sum: usize = weights.iter().sum();
        let mut used = 0u64;
        let mut out_cs = Vec::with_capacity(words.len());
        for (i, _) in words.iter().enumerate() {
            let share = if i + 1 == words.len() {
                total_cs.saturating_sub(used)
            } else {
                (total_cs as f64 * weights[i] as f64 / weight_sum as f64).round() as u64
            };
            used += share;
            out_cs.push(share.max(1));
        }
        out_cs
    };

    lines
        .into_iter()
        .map(|idxs| {
            idxs.into_iter()
                .map(|i| format!("{{\\kf{}}}{}", shares_cs[i], words[i]))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\\N")
}

#[cfg(test)]
fn ass_text(raw: &str, spec: &AssSpec, duration: f64) -> String {
    let cue = Cue {
        start: 0.0,
        end: duration.max(0.1),
        text: raw.to_string(),
        words: Vec::new(),
    };
    ass_text_cue(&cue, spec, 40)
}

#[derive(Debug, Clone)]
pub struct HookOverlay {
    pub text: String,
    pub duration: f64,
    pub y_percent: f64,
}

#[allow(dead_code)]
fn clip_ass(cues: &[Cue], style: &SubtitleStyle, width: u32, height: u32) -> String {
    clip_ass_with_hook(cues, style, None, width, height)
}

fn clip_ass_with_hook(
    cues: &[Cue],
    style: &SubtitleStyle,
    hook: Option<&HookOverlay>,
    width: u32,
    height: u32,
) -> String {
    let style = style.normalized();
    let mut spec = ass_spec(&style.style_id);
    if style.uppercase {
        spec.uppercase = true;
    }
    let font_name = resolve_ass_font(&style.font, spec.font);
    let ref_scale = (width.min(height) as f64 / 1080.0).clamp(0.35, 3.0);
    // Компенсация метрик TrueType (winAscent+winDescent) в libass, чтобы физическая высота букв 1:1 совпадала с превью.
    let ass_font_px = ((style.size as f64) * 1.24 * ref_scale).round().clamp(24.0, 260.0) as u32;
    let max_chars = (((width as f64 * 0.86) / ((style.size as f64) * 0.50 * ref_scale)).round() as usize).clamp(14, 34);
    let margin_lr = ((width as f64) * 0.07).round() as u32;

    let x = (width as f64 * style.x_percent / 100.0).round();
    let y = (height as f64 * style.y_percent / 100.0).round();
    let primary = if spec.hollow {
        "&HFF000000".to_string()
    } else {
        spec.primary
            .map(str::to_string)
            .unwrap_or_else(|| style.ass_primary())
    };
    let secondary = if spec.karaoke { ASS_WHITE } else { "&H000000FF" };
    let outline_color = if spec.hollow {
        style.ass_primary()
    } else {
        spec.outline_color.unwrap_or("&H00000000").to_string()
    };
    let outline_px = (style.outline * spec.outline_scale * ref_scale).clamp(0.0, 26.0);
    let shadow_px = (spec.shadow * ref_scale).clamp(0.0, 12.0);
    let back_color = if spec.border_style == 3 {
        ASS_BOX_BG
    } else {
        "&H64000000"
    };
    let hook_font_px = (62.0 * 1.24 * ref_scale).round().clamp(22.0, 180.0) as u32;
    let hook_pad_px = (16.0 * ref_scale).clamp(4.0, 28.0);
    let mut out = format!(
        "[Script Info]\nScriptType: v4.00+\nWrapStyle: 0\nPlayResX: {width}\nPlayResY: {height}\nScaledBorderAndShadow: yes\n\n\
         [V4+ Styles]\nFormat: Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,Bold,Italic,Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,Encoding\n\
         Style: Default,{},{},{},{},{},{},{},{},0,0,{},100,{:.1},0,{},{:.1},{:.1},5,{margin_lr},{margin_lr},0,1\n\
         Style: HookBanner,Montserrat ExtraBold,{hook_font_px},&H006DE6FF,&H006DE6FF,&H2214100C,&H2214100C,-1,0,0,0,100,100,0.5,0,3,{hook_pad_px:.1},0.0,5,{margin_lr},{margin_lr},0,1\n\n\
         [Events]\nFormat: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text\n",
        font_name,
        ass_font_px,
        primary,
        secondary,
        outline_color,
        back_color,
        spec.bold,
        spec.italic,
        spec.scale_x,
        spec.spacing,
        spec.border_style,
        outline_px,
        shadow_px
    );
    if let Some(h) = hook {
        let raw_hook = h
            .text
            .trim()
            .replace('\\', "\\\u{2060}")
            .replace('{', "\\{")
            .replace('}', "\\}");
        if !raw_hook.is_empty() && h.duration > 0.2 {
            let h_words: Vec<String> = raw_hook.split_whitespace().map(str::to_string).collect();
            let h_lines = wrap_ass_words(&h_words, 26);
            let h_body = h_lines
                .into_iter()
                .map(|idxs| idxs.into_iter().map(|i| h_words[i].as_str()).collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join("\\N");
            let hx = (width as f64 * 0.5).round();
            let hy = (height as f64 * h.y_percent.clamp(8.0, 92.0) / 100.0).round();
            out.push_str(&format!(
                "Dialogue: 2,0:00:00.00,{},HookBanner,,{margin_lr},{margin_lr},0,,{{\\pos({hx},{hy})}}{h_body}\n",
                ass_time(h.duration)
            ));
        }
    }
    for cue in cues {
        let text = ass_text_cue(cue, &spec, max_chars);
        let tags = if spec.blur > 0.0 {
            format!("\\pos({x},{y})\\blur{:.1}", spec.blur)
        } else {
            format!("\\pos({x},{y})")
        };
        out.push_str(&format!(
            "Dialogue: 0,{},{},Default,,{margin_lr},{margin_lr},0,,{{{tags}}}{text}\n",
            ass_time(cue.start),
            ass_time(cue.end)
        ));
    }
    out
}

/// Папка со встроенными кириллическими TTF для libass (`fontsdir`).
pub fn find_fonts_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("VIRALCUT2_FONTS_DIR") {
        let p = PathBuf::from(raw);
        if p.is_dir() {
            return Some(p);
        }
    }
    let mut tried = Vec::new();
    for candidate in candidates("fonts", "app/src-tauri/resources/fonts", &mut tried) {
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    let mut tried2 = Vec::new();
    for candidate in candidates("fonts", "resources/fonts", &mut tried2) {
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

pub fn burn_filter(ass: &Path) -> String {
    match find_fonts_dir() {
        Some(dir) => format!(
            "subtitles=filename={}:fontsdir={}",
            filter_path(ass),
            filter_path(&dir)
        ),
        None => format!("subtitles=filename={}", filter_path(ass)),
    }
}

/// Экранирование пути для графа фильтров ffmpeg (без shell).
fn filter_path(path: &Path) -> String {
    // ffmpeg сначала разбирает граф фильтров, затем список параметров фильтра.
    fn escape(value: &str, separators: &str) -> String {
        let mut result = String::new();
        for ch in value.chars() {
            if separators.contains(ch) || ch.is_whitespace() {
                result.push('\\');
            }
            result.push(ch);
        }
        result
    }
    let option = escape(&path.to_string_lossy(), "\\':");
    escape(&option, "\\'[],;")
}

/// Имя без пробелов и двоеточий — чтобы путь в фильтре не ломался.
pub fn safe_file_stem(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if ch.is_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "clip".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn temp_path(extension: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    whisper_work_dir().join(format!(
        "viralcut2-{}-{nanos}.{extension}",
        std::process::id()
    ))
}

/// Сохраняет отредактированный текст в отдельный SRT для экспорта.
pub fn write_edited_srt(text: &str) -> Result<PathBuf, String> {
    if parse_srt(text).is_empty() {
        return Err("в отредактированном тексте нет ни одной реплики".to_string());
    }
    let dir = ensure_cache_dir()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("edited-{}-{nanos}.srt", std::process::id()));
    fs::write(&path, text)
        .map_err(|e| format!("не удалось сохранить SRT {}: {e}", path.display()))?;
    Ok(path)
}

pub fn write_clip_ass_with_hook(
    all_cues: Option<&[Cue]>,
    start: f64,
    duration: f64,
    style: &SubtitleStyle,
    hook: Option<&HookOverlay>,
    width: u32,
    height: u32,
) -> Result<Option<PathBuf>, String> {
    let cues = all_cues
        .map(|list| clip_cues_slice(list, start, duration))
        .unwrap_or_default();
    let valid_hook = hook.filter(|h| !h.text.trim().is_empty() && h.duration > 0.2);
    if cues.is_empty() && valid_hook.is_none() {
        return Ok(None);
    }
    let clamped_hook = valid_hook.map(|h| HookOverlay {
        text: h.text.clone(),
        duration: h.duration.min(duration),
        y_percent: h.y_percent,
    });
    let path = temp_path("ass");
    fs::write(
        &path,
        clip_ass_with_hook(&cues, style, clamped_hook.as_ref(), width, height),
    )
    .map_err(|e| format!("не удалось записать ASS клипа {}: {e}", path.display()))?;
    Ok(Some(path))
}

/// Переводит локальное время клипа `t` (0..duration) в новое время после вырезки пауз `keep_segments` и ускорения `speed`.
pub fn map_edit_time(t: f64, keep_segments: &[(f64, f64)], speed: f64) -> f64 {
    let spd = speed.clamp(0.5, 2.0);
    if keep_segments.is_empty() {
        return (t.max(0.0)) / spd;
    }
    let mut acc = 0.0_f64;
    for &(s, e) in keep_segments {
        if t <= s {
            break;
        } else if t < e {
            acc += t - s;
            break;
        } else {
            acc += (e - s).max(0.0);
        }
    }
    acc / spd
}

/// Нарезает и пересчитывает таймкоды реплик и слов под вырезку пауз (`keep_segments`) и скорость (`speed`).
pub fn remap_cues_with_cuts_and_speed(
    all_cues: &[Cue],
    start: f64,
    duration: f64,
    keep_segments: &[(f64, f64)],
    speed: f64,
) -> Vec<Cue> {
    let sliced = clip_cues_slice(all_cues, start, duration);
    let spd = speed.clamp(0.5, 2.0);
    let trivial_cuts = keep_segments.len() <= 1
        && keep_segments
            .first()
            .map(|&(a, b)| a.abs() < 0.02 && (b - duration).abs() < 0.05)
            .unwrap_or(true);
    if trivial_cuts && (spd - 1.0).abs() < 0.005 {
        return sliced;
    }

    sliced
        .into_iter()
        .filter_map(|mut cue| {
            cue.start = map_edit_time(cue.start, keep_segments, spd);
            cue.end = map_edit_time(cue.end, keep_segments, spd);
            if cue.end <= cue.start + 0.05 {
                return None;
            }
            if !cue.words.is_empty() {
                cue.words = cue
                    .words
                    .into_iter()
                    .filter_map(|mut w| {
                        w.start = map_edit_time(w.start, keep_segments, spd).clamp(cue.start, cue.end);
                        w.end = map_edit_time(w.end, keep_segments, spd).clamp(w.start + 0.03, cue.end);
                        (w.end > w.start).then_some(w)
                    })
                    .collect();
            }
            Some(cue)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn write_clip_ass_transformed(
    all_cues: Option<&[Cue]>,
    start: f64,
    duration: f64,
    keep_segments: &[(f64, f64)],
    speed: f64,
    out_duration: f64,
    style: &SubtitleStyle,
    hook: Option<&HookOverlay>,
    width: u32,
    height: u32,
) -> Result<Option<PathBuf>, String> {
    let cues = all_cues
        .map(|list| remap_cues_with_cuts_and_speed(list, start, duration, keep_segments, speed))
        .unwrap_or_default();
    let valid_hook = hook.filter(|h| !h.text.trim().is_empty() && h.duration > 0.2);
    if cues.is_empty() && valid_hook.is_none() {
        return Ok(None);
    }
    let clamped_hook = valid_hook.map(|h| HookOverlay {
        text: h.text.clone(),
        duration: h.duration.min(out_duration.max(0.5)),
        y_percent: h.y_percent,
    });
    let path = temp_path("ass");
    fs::write(
        &path,
        clip_ass_with_hook(&cues, style, clamped_hook.as_ref(), width, height),
    )
    .map_err(|e| format!("не удалось записать ASS клипа {}: {e}", path.display()))?;
    Ok(Some(path))
}

#[allow(dead_code)]
pub fn write_clip_ass_cues(
    all_cues: &[Cue],
    start: f64,
    duration: f64,
    style: &SubtitleStyle,
    width: u32,
    height: u32,
) -> Result<Option<PathBuf>, String> {
    write_clip_ass_with_hook(Some(all_cues), start, duration, style, None, width, height)
}

#[allow(dead_code)]
pub fn write_clip_ass(
    text: &str,
    start: f64,
    duration: f64,
    style: &SubtitleStyle,
    width: u32,
    height: u32,
) -> Result<Option<PathBuf>, String> {
    write_clip_ass_cues(&parse_srt(text), start, duration, style, width, height)
}

/// Есть ли в этой сборке локальный движок распознавания речи и офлайн-модель.
pub fn whisper_available() -> bool {
    WhisperTools::discover().is_ok()
}

fn find_whisper_cli() -> Result<PathBuf, String> {
    let mut tried: Vec<PathBuf> = Vec::new();
    if let Some(raw) = std::env::var_os("VIRALCUT2_WHISPER") {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "VIRALCUT2_WHISPER указывает на несуществующий файл: {}",
            path.display()
        ));
    }

    // 1. Встроенный автономный офлайн-движок local_whisper (faster-whisper + Silero VAD).
    let local_bin = if cfg!(target_os = "windows") {
        "local_whisper/local_whisper.exe"
    } else {
        "local_whisper/local_whisper"
    };
    let local_dev_bin = if cfg!(target_os = "windows") {
        ".tools/local_whisper/local_whisper.exe"
    } else {
        ".tools/local_whisper/local_whisper"
    };
    for candidate in candidates(local_bin, local_dev_bin, &mut tried) {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    // 2. whisper.cpp CLI в отдельной папке resources/whisper/ (рядом со своими DLL на Windows).
    let bundled_whisper = if cfg!(target_os = "windows") {
        "whisper/whisper-cli.exe"
    } else {
        "whisper/whisper-cli"
    };
    let dev_bin = if cfg!(target_os = "windows") {
        ".tools/whisper.cpp/build/bin/whisper-cli.exe"
    } else {
        ".tools/whisper.cpp/build/bin/whisper-cli"
    };
    for candidate in candidates(bundled_whisper, dev_bin, &mut tried) {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    // 3. whisper.cpp CLI напрямую в Resources или PATH.
    let bin = if cfg!(target_os = "windows") {
        "whisper-cli.exe"
    } else {
        "whisper-cli"
    };
    for candidate in candidates(bin, dev_bin, &mut tried) {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "Локальный движок субтитров не найден (local_whisper / whisper-cli).\nПроверены пути:\n{}",
        tried
            .iter()
            .take(10)
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

fn find_whisper_model() -> Result<PathBuf, String> {
    let mut tried: Vec<PathBuf> = Vec::new();
    if let Some(raw) = std::env::var_os("VIRALCUT2_WHISPER_MODEL") {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
        let nested = path.join("model.bin");
        if nested.is_file() {
            return Ok(nested);
        }
        return Err(format!(
            "VIRALCUT2_WHISPER_MODEL указывает на несуществующий файл: {}",
            path.display()
        ));
    }

    // 1. Встроенная офлайн-модель faster-whisper small (CTranslate2).
    for dev_rel in [
        ".tools/models/whisper-small/model.bin",
        "apps/shorts16/build/whisper-small/model.bin",
        "app/src-tauri/resources/models/whisper-small/model.bin",
    ] {
        for candidate in candidates("models/whisper-small/model.bin", dev_rel, &mut tried) {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    // 2. Модели ggml для whisper.cpp (в порядке приоритета).
    for name in [
        "ggml-large-v3-turbo-q5_0.bin",
        "ggml-large-v3-turbo.bin",
        "ggml-medium-q5_0.bin",
        "ggml-small-q5_1.bin",
        "ggml-small.bin",
        "ggml-base.bin",
        "ggml-tiny.bin",
    ] {
        let bundled = format!("models/{name}");
        let dev = format!(".tools/models/{name}");
        for candidate in candidates(&bundled, &dev, &mut tried) {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "Локальная модель Whisper не найдена.\nПроверены пути:\n{}",
        tried
            .iter()
            .take(10)
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// Пути: env → рядом с бинарником (dev и .app/Contents/Resources) → вверх по дереву → cwd.
fn candidates(bundled_rel: &str, dev_rel: &str, tried: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !out.contains(&path) {
            tried.push(path.clone());
            out.push(path);
        }
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            push(dir.join("../Resources").join(bundled_rel));
            push(dir.join("Resources").join(bundled_rel));

            let mut current = Some(dir);
            for _ in 0..8 {
                if let Some(node) = current {
                    push(node.join(dev_rel));
                    push(node.join(bundled_rel));
                    current = node.parent();
                } else {
                    break;
                }
            }
            // dev: target/release → корень репозитория
            for ups in ["../../", "../../../", "../../../../"] {
                push(dir.join(ups).join(dev_rel));
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        push(cwd.join(dev_rel));
        push(cwd.join(bundled_rel));
    }
    out
}

fn tail_text(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "без подробностей".to_string();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    let start = lines.len().saturating_sub(6);
    lines[start..].join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "1\r\n00:00:00,000 --> 00:00:04,500\r\n Привет, это проверка субтитров.\r\n\r\n2\r\n00:00:10,000 --> 00:00:14,250\r\n Второй блок текста.\r\n\r\n3\r\n00:00:14,250 --> 00:00:18,000\r\nТретий.\r\n";

    #[test]
    fn parses_srt_with_crlf_and_leading_space() {
        let cues = parse_srt(SAMPLE);
        assert_eq!(cues.len(), 3);
        assert!((cues[0].start - 0.0).abs() < 0.001);
        assert!((cues[1].end - 14.25).abs() < 0.001);
        assert_eq!(cues[0].text, "Привет, это проверка субтитров.");
        assert_eq!(preview_lines(&cues, 2), vec![
            "Привет, это проверка субтитров.",
            "Второй блок текста."
        ]);
    }

    #[test]
    fn slice_shifts_and_drops_outside_cues() {
        let cues = clip_cues(SAMPLE, 10.0, 6.0);
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start - 0.0).abs() < 0.001);
        assert!((cues[0].end - 4.25).abs() < 0.001);
        assert!((cues[1].end - 6.0).abs() < 0.001);
        assert!(!cues.iter().any(|cue| cue.text.contains("Привет")));

        assert!(clip_cues(SAMPLE, 100.0, 5.0).is_empty());
    }

    #[test]
    fn styles_reach_the_burned_ass() {
        let cues = vec![Cue {
            start: 0.0,
            end: 2.0,
            text: "Привет мир".to_string(),
            words: Vec::new(),
        }];
        let make = |id: &str| {
            let style = SubtitleStyle {
                style_id: id.to_string(),
                ..SubtitleStyle::default()
            };
            clip_ass(&cues, &style, 1080, 1920)
        };

        assert!(make("classic").contains("Привет мир"), "классика без КАПСА");
        assert!(make("meme").contains("Arial Black"));
        assert!(make("meme").contains("ПРИВЕТ МИР"), "мем капсом");
        assert!(make("caps").contains("ПРИВЕТ МИР"));
        assert!(make("plate").contains(",3,"), "плашка — BorderStyle 3");
        assert!(make("dense").contains(",3,"));
        assert!(make("stroke").contains("&HFF000000"), "обводка — прозрачная заливка");
        assert!(make("karaoke").contains("\\kf"));
        assert!(make("karaoke").contains("&H00FFFFFF"), "караоке держит белыми непроизнесённые слова");
        assert!(make("neon").contains("\\blur3.0"));
        // Неизвестный стиль не должен ломать рендер — падаем в классику.
        assert!(make("нет-такого").contains("Привет мир"));
    }

    #[test]
    fn style_ids_are_validated() {
        assert_eq!(normalize_style_id("Meme").unwrap(), "meme");
        assert_eq!(normalize_style_id(" classic ").unwrap(), "classic");
        assert!(normalize_style_id("comic-sans").is_err());
    }

    #[test]
    fn karaoke_splits_duration_between_words() {
        let spec = ass_spec("karaoke");
        let text = ass_text("раз два три", &spec, 3.0);
        assert_eq!(text.matches("\\kf").count(), 3);
        let total: u64 = text
            .split("\\kf")
            .skip(1)
            .filter_map(|part| part.split('}').next())
            .filter_map(|value| value.parse::<u64>().ok())
            .sum();
        assert!((290..=300).contains(&total), "делим ~300 cs, получили {total}");
    }

    #[test]
    fn subtitles_use_full_frame_coordinates() {
        let style = SubtitleStyle { x_percent: 12.5, y_percent: 97.0, ..SubtitleStyle::default() };
        let ass = clip_ass(&clip_cues(SAMPLE, 10.0, 6.0), &style, 1080, 1920);
        assert!(ass.contains("PlayResX: 1080\nPlayResY: 1920"));
        assert!(ass.contains(r"{\pos(135,1862)}Второй"));
        assert!(ass.contains("0:00:00.00,0:00:04.25"));
    }

    #[test]
    fn colors_become_ass_bgr() {
        let style = SubtitleStyle {
            color: "#FF0000".to_string(),
            ..SubtitleStyle::default()
        };
        assert_eq!(style.ass_primary(), "&H000000FF");
        let broken = SubtitleStyle {
            color: "жёлтый".to_string(),
            ..SubtitleStyle::default()
        };
        assert_eq!(broken.ass_primary(), "&H00FFFFFF");
        assert_eq!(normalize_color("#a1b2c3"), "#A1B2C3");
    }

    #[test]
    fn languages_are_validated() {
        assert_eq!(normalize_lang("RU").unwrap(), "ru");
        assert_eq!(normalize_lang("авто").unwrap(), "auto");
        assert!(normalize_lang("de").is_err());
        assert_eq!(parse_whisper_progress("whisper_print_progress_callback: progress =  42%"), Some(42.0));
        assert_eq!(parse_whisper_progress("main: processing"), None);
    }

    #[test]
    fn transcribes_real_speech_from_inbox() {
        let Ok(tc) = Toolchain::discover() else {
            return; // тест окружения: без ffmpeg нечего проверять
        };
        if WhisperTools::discover().is_err() {
            return; // whisper не собран в этой сборке
        }
        let source = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../inbox/IMG_24693.mp4"
        ));
        if !source.exists() {
            return; // входное видео не обязательно для чистой сборки
        }

        let mut progress = |_: f64, _: &str| {};
        let transcript = transcribe(&tc, source, "ru", &mut progress).expect("распознавание речи");
        assert!(transcript.segments >= 1, "нет реплик: {transcript:?}");
        assert!(!transcript.lines.is_empty());
        let text = fs::read_to_string(&transcript.srt_path).expect("SRT читается");
        assert!(text.contains("-->"), "SRT без таймкодов: {text}");
        assert!(!clip_cues(&text, 0.0, 6.0).is_empty());
    }

    #[test]
    fn edited_srt_is_written_and_read_back() {
        let text = "1\n00:00:01,000 --> 00:00:02,500\nНовый текст\n";
        let path = write_edited_srt(text).expect("SRT сохраняется");
        let read = fs::read_to_string(&path).expect("SRT читается");
        assert_eq!(read, text);
        assert_eq!(parse_srt(&read)[0].text, "Новый текст");
        assert!(write_edited_srt("не srt").is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn timecodes_format_roundtrip() {
        assert_eq!(ass_time(83.5), "0:01:23.50");
        assert_eq!(parse_timecode("00:01:23,500"), Some(83.5));
        assert_eq!(safe_file_stem("IMG 21249 / тест:1"), "IMG_21249_тест_1");
    }

    #[test]
    fn custom_font_and_uppercase_reach_ass() {
        let cues = vec![Cue {
            start: 0.0,
            end: 2.0,
            text: "Проверка шрифта".to_string(),
            words: Vec::new(),
        }];
        let style = SubtitleStyle {
            font: "Montserrat".to_string(),
            uppercase: true,
            ..SubtitleStyle::default()
        };
        let ass = clip_ass(&cues, &style, 1080, 1920);
        assert!(ass.contains("Style: Default,Montserrat ExtraBold,"));
        assert!(ass.contains("ПРОВЕРКА ШРИФТА"));
    }
}
