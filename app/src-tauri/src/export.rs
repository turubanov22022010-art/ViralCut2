//! Экспорт нарезок через ffmpeg: H.264, yuv420p, 30 fps, AAC 192k.
//!
//! Композиция кадра:
//! - 9:16 — второе видео на нижней половине, баннер поверх;
//! - 1:1 и 16:9 — второе видео в PiP-углу (низ-право), баннер поверх.
//! Звук берётся только из основного видео; у второго дорожка не подключается.

use crate::analyze::Moment;
use crate::ffmpeg::{ensure_file, Toolchain};
use crate::media::{self, MediaInfo};
use crate::subs::{self, SubtitleStyle};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Vertical,
    Portrait45,
    Square,
    Classic43,
    Wide,
    Cinematic219,
    Portrait34,
    Portrait23,
}

impl Format {
    pub fn parse(raw: &str) -> Result<Format, String> {
        match raw.trim() {
            "9:16" | "9x16" | "vertical" => Ok(Format::Vertical),
            "4:5" | "4x5" => Ok(Format::Portrait45),
            "1:1" | "1x1" | "square" => Ok(Format::Square),
            "4:3" | "4x3" => Ok(Format::Classic43),
            "16:9" | "16x9" | "wide" => Ok(Format::Wide),
            "21:9" | "21x9" => Ok(Format::Cinematic219),
            "3:4" | "3x4" => Ok(Format::Portrait34),
            "2:3" | "2x3" => Ok(Format::Portrait23),
            other => Err(format!(
                "неизвестный формат «{other}»: допустимы 9:16, 4:5, 1:1, 4:3, 16:9, 21:9, 3:4, 2:3"
            )),
        }
    }

    pub fn dims(self) -> (u32, u32) {
        match self {
            Format::Vertical => (1080, 1920),
            Format::Portrait45 => (1080, 1350),
            Format::Square => (1080, 1080),
            Format::Classic43 => (1440, 1080),
            Format::Wide => (1920, 1080),
            Format::Cinematic219 => (2560, 1080),
            Format::Portrait34 => (1080, 1440),
            Format::Portrait23 => (1080, 1620),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::Vertical => "9:16",
            Format::Portrait45 => "4:5",
            Format::Square => "1:1",
            Format::Classic43 => "4:3",
            Format::Wide => "16:9",
            Format::Cinematic219 => "21:9",
            Format::Portrait34 => "3:4",
            Format::Portrait23 => "2:3",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOptions {
    pub input: String,
    #[serde(default)]
    pub project: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default)]
    pub moments: Vec<Moment>,
    #[serde(default)]
    pub second_video: Option<String>,
    /// Композиция второго видео: `clean`, `dual` (50/50), `pip` (в углу).
    /// Пусто — авто (9:16 → dual, остальные → pip) для обратной совместимости.
    #[serde(default)]
    pub composition: String,
    #[serde(default)]
    pub banner: Option<String>,
    #[serde(default = "default_banner_x")]
    pub banner_x: f64,
    #[serde(default = "default_banner_y")]
    pub banner_y: f64,
    /// Ширина баннера в процентах от ширины кадра (15–90, по умолчанию 40).
    #[serde(default = "default_banner_scale")]
    pub banner_scale: f64,
    #[serde(default)]
    pub output_dir: Option<String>,
    /// Субтитры: включены ли, где SRT и какой стиль.
    #[serde(default)]
    pub subs: SubtitleOptions,
    #[serde(default)]
    pub clip_subs: std::collections::HashMap<usize, SubtitleStyle>,
    /// Лимит ресурсов 20–100 %; ffmpeg получает `-threads`.
    #[serde(default)]
    pub resource_percent: Option<u32>,
    /// Энкодер: `auto`, `libx264`, `videotoolbox`, `mf`, `nvenc`, `openh264`.
    #[serde(default)]
    pub encoder: Option<String>,
    /// Плавный авто-кроп по лицу (если выключен — статичный `crop_x`).
    #[serde(default)]
    pub crop_track: bool,
    /// Ручной горизонтальный центр кропа (0..100, по умолчанию 50).
    #[serde(default = "default_crop_x")]
    pub crop_x: f64,
    /// Ручной вертикальный центр кропа (0..100, по умолчанию 50).
    #[serde(default = "default_crop_y")]
    pub crop_y: f64,
    /// Масштаб (зум) кадра в процентах (100..250, по умолчанию 100).
    #[serde(default = "default_crop_zoom")]
    pub crop_zoom: f64,
    /// Плавность авто-кропа (10..100, по умолчанию 70).
    #[serde(default = "default_crop_smooth")]
    pub crop_smooth: f64,
    /// Мёртвая зона авто-кропа (0..25 %, по умолчанию 8).
    #[serde(default = "default_crop_dead_zone")]
    pub crop_dead_zone: f64,
    /// Разное смещение старта второго видео для каждого клипа пачки (анти-дубликат видеоряда).
    #[serde(default)]
    pub second_random_offset: bool,
    /// Вжигать ли экранный заголовок-хук на первые секунды каждого клипа.
    #[serde(default)]
    pub hook_enabled: bool,
    /// Длительность показа заголовка-хука в секундах (по умолчанию 3.0 с).
    #[serde(default = "default_hook_duration")]
    pub hook_duration: f64,
    /// Положение заголовка-хука по вертикали в % от высоты кадра (по умолчанию 18 %).
    #[serde(default = "default_hook_y")]
    pub hook_y: f64,
    /// Скорость воспроизведения клипа (0.8..=1.5, по умолчанию 1.0).
    #[serde(default = "default_speed")]
    pub speed: f64,
    /// Необязательная фоновая музыка под голос (MP3 / M4A / WAV).
    #[serde(default)]
    pub music_path: Option<String>,
    /// Громкость фоновой музыки в % (0..=100, по умолчанию 22 %).
    #[serde(default = "default_music_volume")]
    pub music_volume: f64,
    /// Автоматическое приглушение музыки во время речи (Auto-Ducking).
    #[serde(default = "default_true")]
    pub music_ducking: bool,
    /// Вырезать ли затяжные паузы тишины (> 0.6 с) внутри клипа.
    #[serde(default)]
    pub trim_silence: bool,
    /// Называть ли выходные файлы по тексту заголовка-хука (`01_Заголовок.mp4`).
    #[serde(default)]
    pub named_files: bool,
    /// Сохранять ли готовую вертикальную обложку (`*_cover.jpg`) рядом с каждым MP4.
    #[serde(default)]
    pub generate_covers: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleOptions {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub srt: Option<String>,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_sub_size")]
    pub size: u32,
    #[serde(default = "subs::default_x")]
    pub x_percent: f64,
    #[serde(default = "default_sub_y")]
    pub y_percent: f64,
    #[serde(default = "default_sub_color")]
    pub color: String,
    #[serde(default = "default_sub_outline")]
    pub outline: f64,
    #[serde(default = "default_sub_style")]
    pub style_id: String,
    #[serde(default)]
    pub font: String,
    #[serde(default)]
    pub uppercase: bool,
}

fn default_lang() -> String {
    "auto".to_string()
}
fn default_sub_size() -> u32 {
    subs::DEFAULT_SIZE_PX
}
fn default_sub_y() -> f64 {
    subs::DEFAULT_Y_PERCENT
}
fn default_sub_color() -> String {
    subs::DEFAULT_COLOR.to_string()
}
fn default_sub_outline() -> f64 {
    subs::DEFAULT_OUTLINE_PX
}
fn default_sub_style() -> String {
    "classic".to_string()
}

impl Default for SubtitleOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            srt: None,
            lang: default_lang(),
            size: default_sub_size(),
            x_percent: subs::default_x(),
            y_percent: default_sub_y(),
            color: default_sub_color(),
            outline: default_sub_outline(),
            style_id: default_sub_style(),
            font: String::new(),
            uppercase: false,
        }
    }
}

impl SubtitleOptions {
    pub fn style(&self) -> SubtitleStyle {
        SubtitleStyle {
            size: self.size,
            x_percent: self.x_percent,
            y_percent: self.y_percent,
            color: self.color.clone(),
            outline: self.outline,
            style_id: self.style_id.clone(),
            font: self.font.clone(),
            uppercase: self.uppercase,
        }
    }
}

fn default_format() -> String {
    "9:16".to_string()
}
fn default_banner_x() -> f64 {
    50.0
}
fn default_banner_y() -> f64 {
    86.0
}
fn default_banner_scale() -> f64 {
    40.0
}
fn default_crop_x() -> f64 {
    50.0
}
fn default_crop_y() -> f64 {
    50.0
}
fn default_crop_zoom() -> f64 {
    100.0
}
fn default_crop_smooth() -> f64 {
    70.0
}
fn default_crop_dead_zone() -> f64 {
    8.0
}
fn default_hook_duration() -> f64 {
    3.0
}
fn default_hook_y() -> f64 {
    18.0
}
fn default_speed() -> f64 {
    1.0
}
fn default_music_volume() -> f64 {
    22.0
}
fn default_true() -> bool {
    true
}

/// Детерминированное смещение старта второго видео для каждого клипа пачки (совпадает 1:1 с превью).
pub fn calc_second_offset(
    clip_index: usize,
    moment_id: usize,
    moment_start: f64,
    second_duration: f64,
) -> f64 {
    let span = (second_duration - 2.0).floor();
    if !span.is_finite() || span < 2.0 {
        return 0.0;
    }
    let modulus = span as u64;
    let seed = (clip_index as u64)
        .wrapping_mul(37)
        .wrapping_add((moment_id as u64).wrapping_mul(19))
        .wrapping_add((moment_start.max(0.0).round() as u64).wrapping_mul(7));
    (seed % modulus) as f64
}

#[derive(Debug, Clone)]
pub struct ExportTick {
    /// Индекс текущего клипа, 0-based.
    pub completed: usize,
    pub total: usize,
    /// Процент внутри текущего клипа, 0–100.
    pub clip_percent: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub size_bytes: u64,
    pub index: usize,
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub folder: String,
    pub files: Vec<ExportedFile>,
    /// SRT, которым вжигали субтитры (если они включены).
    pub srt_path: Option<String>,
    /// В сколько клипов субтитры реально попали (были реплики).
    pub subtitled_clips: usize,
}

/// Безопасные границы клипа: `clamp` не должен получить min > max.
///
/// Раньше вызов `moment.end.clamp(start + 0.2, duration)` паниковал, если
/// момент начинался ближе 0,2 с к концу файла: фоновый поток умирал, а задача
/// навсегда оставалась «в работе».
fn clip_bounds(start: f64, end: f64, duration: f64) -> Result<(f64, f64, f64), String> {
    if !start.is_finite() || !end.is_finite() {
        return Err("некорректные таймкоды".to_string());
    }
    if !duration.is_finite() || duration < 0.2 {
        return Err("видео короче 0,2 с — экспорт невозможен".to_string());
    }
    let latest_start = (duration - 0.2).max(0.0);
    let start = start.clamp(0.0, latest_start);
    let end = end.clamp(start + 0.2, duration);
    let length = end - start;
    if length + 1e-9 < 0.2 {
        return Err("клип короче 0,2 с".to_string());
    }
    Ok((start, end, length))
}

/// Режет выбранные моменты в отдельные mp4.
pub fn export(
    tc: &Toolchain,
    options: &ExportOptions,
    progress: &mut dyn FnMut(ExportTick),
) -> Result<ExportResult, String> {
    if options.moments.is_empty() {
        return Err("не выбрано ни одного момента".to_string());
    }

    let input = PathBuf::from(&options.input);
    ensure_file(&input)?;
    // Лимит ресурсов из настроек главнее того, с которым создан Toolchain:
    // так `-threads` и nice действуют на каждый клип, откуда бы ни позвали.
    let requested = crate::resources::ResourceLimit::from_option(options.resource_percent)?;
    let toolchain = if requested.percent() == tc.limits.percent() {
        tc.clone()
    } else {
        Toolchain::discover_with(requested)?
    };
    let tc = &toolchain;
    let media = media::probe(tc, &input)?;
    let format = Format::parse(&options.format)?;

    let comp_norm = options.composition.trim().to_ascii_lowercase();
    let second = if comp_norm == "blur" || comp_norm == "clean" {
        None
    } else {
        optional_file(options.second_video.as_deref(), "второе видео")?
    };
    let second_duration = second
        .as_deref()
        .and_then(|p| media::probe(tc, p).ok())
        .map(|m| m.duration)
        .unwrap_or(0.0);
    let music = optional_file(options.music_path.as_deref(), "фоновая музыка")?;
    let eff_speed = if options.speed.is_finite() {
        options.speed.clamp(0.8, 1.5)
    } else {
        1.0
    };
    let banner = optional_file(options.banner.as_deref(), "баннер")?;
    let banner_size = match &banner {
        Some(path) => Some(png_size(path)?),
        None => None,
    };
    if !options.banner_x.is_finite() || !options.banner_y.is_finite() {
        return Err("координаты баннера должны быть числами".to_string());
    }

    let srt_cues = prepare_subtitles(&options.subs)?;
    let is_auto_req = options
        .encoder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.eq_ignore_ascii_case("auto"))
        .unwrap_or(true);
    let encoder = if is_auto_req {
        probe_best_gpu_encoder(&tc.ffmpeg)
    } else {
        encoder_name(options.encoder.as_deref())?
    };

    let project = sanitize_file_name(&options.project);
    let project = if project == "clip" && options.project.trim().is_empty() {
        sanitize_file_name(&file_stem(&input))
    } else {
        project
    };
    let folder = match options
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(custom) => PathBuf::from(custom),
        None => default_project_dir(&project)?,
    };
    fs::create_dir_all(&folder)
        .map_err(|e| format!("не удалось создать папку {}: {e}", folder.display()))?;

    let stem = sanitize_file_name(&file_stem(&input));
    let total = options.moments.len();
    let mut files: Vec<ExportedFile> = Vec::with_capacity(total);
    let mut subtitled_clips = 0usize;

    let mut passport_blocks: Vec<String> = Vec::with_capacity(total);

    for (index, moment) in options.moments.iter().enumerate() {
        if !moment.start.is_finite() || !moment.end.is_finite() {
            return Err(format!("момент {} содержит некорректные таймкоды", index + 1));
        }
        let (start, end, duration) = clip_bounds(moment.start, moment.end, media.duration)
            .map_err(|err| format!("момент {}: {err}", index + 1))?;

        let raw_hook_title = moment
            .hook
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                srt_cues.as_deref().and_then(|list| {
                    list.iter()
                        .find(|c| c.end > start + 0.1 && c.start < end)
                        .map(|c| {
                            c.text
                                .split_whitespace()
                                .take(6)
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                })
            });

        let file_stem_part = if options.named_files {
            if let Some(ref title) = raw_hook_title {
                let slug: String = sanitize_file_name(title).chars().take(42).collect();
                let slug = slug.trim_matches('_').to_string();
                if !slug.is_empty() {
                    format!("{:02}_{slug}", index + 1)
                } else {
                    format!("{stem}_{:02}_{}", index + 1, clock_file(start))
                }
            } else {
                format!("{stem}_{:02}_{}", index + 1, clock_file(start))
            }
        } else {
            format!("{stem}_{:02}_{}", index + 1, clock_file(start))
        };

        let mut output = folder.join(format!("{file_stem_part}.mp4"));
        if files.iter().any(|f| Path::new(&f.path) == output) {
            output = folder.join(format!("{file_stem_part}_{}.mp4", clock_file(start)));
        }

        progress(ExportTick {
            completed: index,
            total,
            clip_percent: 0.0,
        });

        // Автовырезка длинных пауз (> 0.6 с), если включена и есть звук.
        let keep_segments: Vec<(f64, f64)> = if options.trim_silence && media.has_audio {
            detect_voiced_segments(tc, &input, start, duration)
        } else {
            vec![(0.0, duration)]
        };
        let has_jump_cuts = keep_segments.len() > 1;
        let kept_dur: f64 = keep_segments.iter().map(|(a, b)| (b - a).max(0.0)).sum();
        let out_duration = (kept_dur.max(0.2) / eff_speed).max(0.2);

        // Субтитры клипа + опциональный заголовок-хук (с точным пересчётом под вырезанные паузы и скорость).
        let mut clip_ass: Option<PathBuf> = None;
        let mut subs_filter: Option<String> = None;
        let hook_overlay = if options.hook_enabled {
            moment
                .hook
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .or_else(|| raw_hook_title.clone())
                .map(|t| subs::HookOverlay {
                    text: t,
                    duration: options.hook_duration.clamp(1.0, 8.0),
                    y_percent: options.hook_y.clamp(8.0, 90.0),
                })
        } else {
            None
        };
        if srt_cues.is_some() || hook_overlay.is_some() {
            let (width, height) = format.dims();
            let style = options.clip_subs.get(&moment.id).cloned().unwrap_or_else(|| options.subs.style());
            match subs::write_clip_ass_transformed(
                srt_cues.as_deref(),
                start,
                duration,
                &keep_segments,
                eff_speed,
                out_duration,
                &style,
                hook_overlay.as_ref(),
                width,
                height,
            ) {
                Ok(Some(path)) => {
                    subs_filter = Some(subs::burn_filter(&path));
                    clip_ass = Some(path);
                    if srt_cues.is_some() {
                        subtitled_clips += 1;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(format!("не удалось подготовить субтитры клипа: {err}"));
                }
            }
        }

        // Плавный авто-кроп по лицу (для режимов с обрезкой кадра; в режиме blur кадр виден целиком).
        let crop_x_expr: Option<String> = if options.crop_track && comp_norm != "blur" && !has_jump_cuts {
            let (out_w, out_h) = format.dims();
            let split_dual = second.is_some()
                && match comp_norm.as_str() {
                    "dual" => true,
                    "pip" => false,
                    _ => format == Format::Vertical,
                };
            let base_h = if split_dual { even(out_h / 2) } else { out_h };
            let slot_aspect = out_w as f64 / (base_h.max(1) as f64);
            match crate::facecrop::analyze_clip_for_slot(
                tc,
                &input,
                start,
                duration,
                options.crop_smooth,
                options.crop_dead_zone,
                slot_aspect,
                options.crop_zoom,
            ) {
                Ok(traj) if traj.available && traj.face_coverage_pct > 5.0 => {
                    Some(crate::facecrop::ffmpeg_crop_x_expr(&traj.points, out_w))
                }
                _ => None,
            }
        } else {
            None
        };

        let second_offset = if options.second_random_offset {
            calc_second_offset(index, moment.id, start, second_duration)
        } else {
            0.0
        };

        let build_for_encoder = |enc: &str| -> Vec<String> {
            if !has_jump_cuts && (eff_speed - 1.0).abs() < 0.005 && music.is_none() {
                build_args_with_offset_crop(
                    &input,
                    &media,
                    format,
                    start,
                    duration,
                    second.as_deref(),
                    second_offset,
                    &options.composition,
                    banner.as_deref(),
                    banner_size,
                    options.banner_x,
                    options.banner_y,
                    options.banner_scale,
                    options.crop_x,
                    options.crop_y,
                    options.crop_zoom,
                    crop_x_expr.as_deref(),
                    subs_filter.as_deref(),
                    enc,
                    &output,
                )
            } else {
                build_args_advanced(
                    &input,
                    &media,
                    format,
                    start,
                    duration,
                    out_duration,
                    &keep_segments,
                    eff_speed,
                    second.as_deref(),
                    second_offset,
                    &options.composition,
                    banner.as_deref(),
                    banner_size,
                    options.banner_x,
                    options.banner_y,
                    options.banner_scale,
                    options.crop_x,
                    options.crop_y,
                    options.crop_zoom,
                    crop_x_expr.as_deref(),
                    subs_filter.as_deref(),
                    music.as_deref(),
                    options.music_volume,
                    options.music_ducking,
                    enc,
                    &output,
                )
            }
        };
        let args = build_for_encoder(encoder);
        let output_display = output.to_string_lossy().into_owned();
        let is_auto_encoder = options
            .encoder
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.eq_ignore_ascii_case("auto"))
            .unwrap_or(true);

        let mut rendered = tc.run_with_progress(&args, out_duration, &mut |percent| {
            progress(ExportTick {
                completed: index,
                total,
                clip_percent: percent,
            });
        });
        if rendered.is_err() && is_auto_encoder && encoder != "libx264" && !cfg!(target_os = "android") && !crate::ffmpeg::cancel_requested() {
            let _ = fs::remove_file(&output);
            let sw_args = build_for_encoder("libx264");
            rendered = tc.run_with_progress(&sw_args, out_duration, &mut |percent| {
                progress(ExportTick {
                    completed: index,
                    total,
                    clip_percent: percent,
                });
            });
        }
        if let Some(path) = clip_ass {
            let _ = fs::remove_file(path);
        }
        rendered?;

        let size_bytes = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
        if size_bytes < 1024 {
            return Err(format!(
                "ffmpeg создал пустой файл: {} — проверьте исходник и наложения",
                output.display()
            ));
        }

        let cover_path = if options.generate_covers {
            let cov = output.with_file_name(format!(
                "{}_cover.jpg",
                output.file_stem().and_then(|s| s.to_str()).unwrap_or("clip")
            ));
            generate_cover_jpeg(
                tc,
                &output,
                out_duration,
                if !options.hook_enabled { raw_hook_title.as_deref() } else { None },
                format,
                &cov,
            )
            .ok()
            .map(|_| cov.to_string_lossy().into_owned())
        } else {
            None
        };

        let description = build_clip_description(
            index,
            raw_hook_title.as_deref(),
            srt_cues.as_deref(),
            start,
            end,
            &options.project,
        );
        passport_blocks.push(format!(
            "=== Клип {:02}: {} ({} – {}) ===\nФайл: {}\n{}\n",
            index + 1,
            raw_hook_title.as_deref().unwrap_or("Момент"),
            clock_file(start).replace('-', ":"),
            clock_file(end).replace('-', ":"),
            output.file_name().and_then(|s| s.to_str()).unwrap_or(""),
            description
        ));

        files.push(ExportedFile {
            path: output_display,
            cover_path,
            description: Some(description),
            size_bytes,
            index,
            start: round(start, 2),
            end: round(end, 2),
        });
    }

    if !passport_blocks.is_empty() {
        let _ = fs::write(
            folder.join("ПАСПОРТ_ПАЧКИ.txt"),
            passport_blocks.join("\n"),
        );
    }

    Ok(ExportResult {
        folder: folder.to_string_lossy().into_owned(),
        files,
        srt_path: options.subs.srt.clone(),
        subtitled_clips,
    })
}

/// Имя энкодера ffmpeg. `auto` — аппаратный на macOS/Windows, CPU на остальных.
fn encoder_name(raw: Option<&str>) -> Result<&'static str, String> {
    let value = raw.map(str::trim).filter(|value| !value.is_empty()).unwrap_or("auto");
    match value.to_ascii_lowercase().as_str() {
        "auto" => {
            if cfg!(target_os = "macos") {
                Ok("h264_videotoolbox")
            } else if cfg!(target_os = "windows") {
                Ok("h264_mf")
            } else if cfg!(target_os = "android") {
                Ok("h264_mediacodec")
            } else {
                Ok("libx264")
            }
        }
        "cpu" | "x264" | "libx264" => Ok("libx264"),
        "videotoolbox" | "h264_videotoolbox" => Ok("h264_videotoolbox"),
        "mediacodec" | "h264_mediacodec" => Ok("h264_mediacodec"),
        "mf" | "mediafoundation" | "h264_mf" => Ok("h264_mf"),
        "nvenc" | "h264_nvenc" => Ok("h264_nvenc"),
        "amf" | "h264_amf" => Ok("h264_amf"),
        "qsv" | "h264_qsv" => Ok("h264_qsv"),
        "vulkan" | "h264_vulkan" => Ok("h264_vulkan"),
        "openh264" | "libopenh264" => Ok("libopenh264"),
        other => Err(format!(
            "неизвестный энкодер «{other}»: допустимы auto, cpu/libx264, videotoolbox, mf, nvenc, amf, qsv, vulkan, openh264"
        )),
    }
}

static BEST_GPU_ENCODER: OnceLock<&'static str> = OnceLock::new();

/// Одноразовая 1-кадровая проверка, реально ли работает аппаратный энкодер на этой машине.
pub fn smoke_test_encoder(ffmpeg: &Path, encoder: &str) -> bool {
    let mut cmd = crate::resources::command(ffmpeg, crate::resources::ResourceLimit::default());
    cmd.args(["-nostdin", "-hide_banner", "-y", "-v", "error"]);
    if encoder == "h264_vulkan" {
        cmd.args(["-init_hw_device", "vulkan=vk:0", "-filter_hw_device", "vk"]);
    }
    cmd.args(["-f", "lavfi", "-i", "color=black:s=256x256:d=0.04", "-frames:v", "1"]);
    if encoder == "h264_vulkan" {
        cmd.args(["-vf", "format=nv12,hwupload"]);
    } else {
        cmd.args(["-pix_fmt", "yuv420p"]);
    }
    cmd.args(["-c:v", encoder]);
    if encoder == "h264_videotoolbox" {
        cmd.args(["-allow_sw", "1"]);
    }
    cmd.args(["-f", "null", "-"]);
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

/// Автоопределение лучшего рабочего GPU-энкодера (кэшируется на время сессии).
/// На Windows проверяет NVENC → AMD AMF → Intel QSV → Vulkan → MediaFoundation → CPU.
pub fn probe_best_gpu_encoder(ffmpeg: &Path) -> &'static str {
    *BEST_GPU_ENCODER.get_or_init(|| {
        if cfg!(target_os = "macos") {
            return "h264_videotoolbox";
        }
        if cfg!(target_os = "android") {
            return "h264_mediacodec";
        }
        if !cfg!(target_os = "windows") {
            return "libx264";
        }
        let available = crate::resources::command(ffmpeg, crate::resources::ResourceLimit::default())
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();

        for candidate in ["h264_nvenc", "h264_amf", "h264_qsv", "h264_vulkan", "h264_mf"] {
            if available.contains(&format!(" {candidate} ")) && smoke_test_encoder(ffmpeg, candidate) {
                return candidate;
            }
        }
        "libx264"
    })
}

/// Список ID энкодеров (в формате UI), реально доступных на этой машине.
pub fn detect_available_encoders(ffmpeg: &Path) -> Vec<String> {
    let available = crate::resources::command(ffmpeg, crate::resources::ResourceLimit::default())
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let mut out = vec!["auto".to_string()];
    let pairs: &[(&str, &str)] = if cfg!(target_os = "macos") {
        &[("videotoolbox", "h264_videotoolbox"), ("libx264", "libx264")]
    } else if cfg!(target_os = "windows") {
        &[
            ("nvenc", "h264_nvenc"),
            ("amf", "h264_amf"),
            ("qsv", "h264_qsv"),
            ("vulkan", "h264_vulkan"),
            ("mf", "h264_mf"),
            ("libx264", "libx264"),
        ]
    } else if cfg!(target_os = "android") {
        &[("mediacodec", "h264_mediacodec"), ("openh264", "libopenh264")]
    } else {
        &[("libx264", "libx264")]
    };
    for &(id, ff_name) in pairs {
        if ff_name == "libx264"
            || (available.contains(&format!(" {ff_name} ")) && smoke_test_encoder(ffmpeg, ff_name))
        {
            out.push(id.to_string());
        }
    }
    out
}

/// Целевая громкость для лент: TikTok/Reels/Shorts ждут около −14 LUFS.
/// Однопроходный loudnorm держит интеграл ±1 LU на речи; пик ограничен −1,5 dBTP.
pub const LOUDNORM: &str = "loudnorm=I=-14:TP=-1.5:LRA=11";

/// Папка по умолчанию: ~/Movies/ViralCut2/<проект> (macOS) или ~/Videos/ViralCut2/<проект> (Windows).
pub fn default_project_dir(project: &str) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| "не удалось определить домашнюю папку".to_string())?;
    let home = PathBuf::from(home);
    let name = sanitize_file_name(project);
    let videos_dir = if cfg!(target_os = "windows") {
        "Videos"
    } else {
        "Movies"
    };
    let preferred = home.join(videos_dir).join("ViralCut2").join(&name);
    if let Some(dir) = crate::ytdlp::ensure_writable(preferred) {
        return Ok(dir);
    }
    if let Some(dir) = crate::ytdlp::ensure_writable(home.join("Downloads").join("ViralCut2").join(&name)) {
        return Ok(dir);
    }
    Ok(std::env::temp_dir().join("ViralCut2").join(name))
}

#[allow(dead_code, clippy::too_many_arguments)]
fn build_args(
    input: &Path,
    media: &MediaInfo,
    format: Format,
    start: f64,
    duration: f64,
    second: Option<&Path>,
    composition: &str,
    banner: Option<&Path>,
    banner_size: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
    encoder: &str,
    output: &Path,
) -> Vec<String> {
    build_args_with_offset(
        input,
        media,
        format,
        start,
        duration,
        second,
        0.0,
        composition,
        banner,
        banner_size,
        banner_x,
        banner_y,
        banner_scale,
        crop_x,
        crop_x_expr,
        subs_filter,
        encoder,
        output,
    )
}

#[allow(dead_code, clippy::too_many_arguments)]
fn build_args_with_offset(
    input: &Path,
    media: &MediaInfo,
    format: Format,
    start: f64,
    duration: f64,
    second: Option<&Path>,
    second_offset: f64,
    composition: &str,
    banner: Option<&Path>,
    banner_size: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
    encoder: &str,
    output: &Path,
) -> Vec<String> {
    build_args_with_offset_crop(
        input,
        media,
        format,
        start,
        duration,
        second,
        second_offset,
        composition,
        banner,
        banner_size,
        banner_x,
        banner_y,
        banner_scale,
        crop_x,
        50.0,
        100.0,
        crop_x_expr,
        subs_filter,
        encoder,
        output,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_args_with_offset_crop(
    input: &Path,
    media: &MediaInfo,
    format: Format,
    start: f64,
    duration: f64,
    second: Option<&Path>,
    second_offset: f64,
    composition: &str,
    banner: Option<&Path>,
    banner_size: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_y: f64,
    crop_zoom: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
    encoder: &str,
    output: &Path,
) -> Vec<String> {
    let is_vulkan = encoder == "h264_vulkan";
    let mut args: Vec<String> = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if is_vulkan {
        for value in ["-init_hw_device", "vulkan=vk:0", "-filter_hw_device", "vk"] {
            args.push(value.into());
        }
    }
    args.push("-ss".into());
    args.push(secs(start));
    args.push("-i".into());
    args.push(input.to_string_lossy().into_owned());

    if let Some(path) = second {
        args.push("-stream_loop".into());
        args.push("-1".into());
        if second_offset > 0.05 {
            args.push("-ss".into());
            args.push(secs(second_offset));
        }
        args.push("-i".into());
        args.push(path.to_string_lossy().into_owned());
    }
    if let Some(path) = banner {
        args.push("-loop".into());
        args.push("1".into());
        args.push("-i".into());
        args.push(path.to_string_lossy().into_owned());
    }

    let mut graph = filter_graph_custom_source_with_crop(
        "0:v",
        format,
        second.is_some(),
        composition,
        banner_size,
        banner_x,
        banner_y,
        banner_scale,
        crop_x,
        crop_y,
        crop_zoom,
        crop_x_expr,
        subs_filter,
    );
    if is_vulkan {
        graph.push_str(";[v]format=nv12,hwupload[vvk]");
    }
    args.push("-filter_complex".into());
    args.push(graph);
    args.push("-map".into());
    args.push(if is_vulkan { "[vvk]".into() } else { "[v]".into() });

    if media.has_audio {
        args.push("-map".into());
        args.push("0:a:0?".into());
        // −14 LUFS — норма площадок: ролик не будет тише или громче соседей в ленте.
        args.push("-af".into());
        args.push(LOUDNORM.into());
        args.push("-c:a".into());
        args.push("aac".into());
        args.push("-b:a".into());
        args.push("192k".into());
        args.push("-ar".into());
        args.push("48000".into());
    } else {
        args.push("-an".into());
    }

    args.push("-c:v".into());
    args.push(encoder.to_string());
    if encoder == "libx264" {
        for value in ["-preset", "veryfast", "-crf", "20"] {
            args.push(value.into());
        }
    } else {
        match encoder {
            "h264_videotoolbox" => {
                for value in ["-allow_sw", "1"] {
                    args.push(value.into());
                }
            }
            "h264_nvenc" => {
                for value in ["-preset", "p4"] {
                    args.push(value.into());
                }
            }
            "h264_amf" => {
                for value in ["-quality", "balanced"] {
                    args.push(value.into());
                }
            }
            "h264_qsv" => {
                for value in ["-preset", "veryfast"] {
                    args.push(value.into());
                }
            }
            _ => {}
        }
        // Аппаратные энкодеры и OpenH264 работают в режиме битрейта.
        for value in ["-b:v", "8M", "-maxrate", "10M", "-bufsize", "16M"] {
            args.push(value.into());
        }
    }
    if !is_vulkan {
        args.push("-pix_fmt".into());
        args.push("yuv420p".into());
    }
    for value in [
        "-r",
        "30",
        "-movflags",
        "+faststart",
        "-t",
        &secs(duration),
        "-progress",
        "pipe:1",
        "-nostats",
    ] {
        args.push(value.into());
    }
    args.push(output.to_string_lossy().into_owned());
    args
}

#[allow(clippy::too_many_arguments)]
fn build_args_advanced(
    input: &Path,
    media: &MediaInfo,
    format: Format,
    start: f64,
    raw_duration: f64,
    out_duration: f64,
    keep_segments: &[(f64, f64)],
    speed: f64,
    second: Option<&Path>,
    second_offset: f64,
    composition: &str,
    banner: Option<&Path>,
    banner_size: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_y: f64,
    crop_zoom: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
    music: Option<&Path>,
    music_volume: f64,
    music_ducking: bool,
    encoder: &str,
    output: &Path,
) -> Vec<String> {
    let is_vulkan = encoder == "h264_vulkan";
    let mut args: Vec<String> = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if is_vulkan {
        for value in ["-init_hw_device", "vulkan=vk:0", "-filter_hw_device", "vk"] {
            args.push(value.into());
        }
    }
    args.push("-ss".into());
    args.push(secs(start));
    args.push("-t".into());
    args.push(secs((raw_duration + 0.35).max(0.4)));
    args.push("-i".into());
    args.push(input.to_string_lossy().into_owned());

    let mut next_input = 1usize;
    let comp_norm = composition.trim().to_ascii_lowercase();
    let use_second = second.is_some() && comp_norm != "blur";
    if use_second {
        if let Some(path) = second {
            args.push("-stream_loop".into());
            args.push("-1".into());
            if second_offset > 0.05 {
                args.push("-ss".into());
                args.push(secs(second_offset));
            }
            args.push("-i".into());
            args.push(path.to_string_lossy().into_owned());
            next_input += 1;
        }
    }
    if let Some(path) = banner {
        args.push("-loop".into());
        args.push("1".into());
        args.push("-i".into());
        args.push(path.to_string_lossy().into_owned());
        next_input += 1;
    }
    let music_idx = if let Some(path) = music {
        let idx = next_input;
        args.push("-stream_loop".into());
        args.push("-1".into());
        args.push("-i".into());
        args.push(path.to_string_lossy().into_owned());
        Some(idx)
    } else {
        None
    };

    let mut graph_parts: Vec<String> = Vec::new();
    let has_cuts = keep_segments.len() > 1;
    let mut v_src = "0:v".to_string();
    let mut a_src = "0:a".to_string();

    if has_cuts {
        let mut v_labels = Vec::with_capacity(keep_segments.len());
        let mut a_labels = Vec::with_capacity(keep_segments.len());
        for (i, &(s, e)) in keep_segments.iter().enumerate() {
            let s_cl = s.max(0.0);
            let e_cl = e.max(s_cl + 0.08);
            graph_parts.push(format!(
                "[0:v]trim=start={s_cl:.3}:end={e_cl:.3},setpts=PTS-STARTPTS[vj{i}]"
            ));
            v_labels.push(format!("[vj{i}]"));
            if media.has_audio {
                graph_parts.push(format!(
                    "[0:a]atrim=start={s_cl:.3}:end={e_cl:.3},asetpts=PTS-STARTPTS[aj{i}]"
                ));
                a_labels.push(format!("[aj{i}]"));
            }
        }
        graph_parts.push(format!(
            "{}concat=n={}:v=1:a=0[vcat]",
            v_labels.join(""),
            keep_segments.len()
        ));
        v_src = "vcat".to_string();
        if media.has_audio {
            graph_parts.push(format!(
                "{}concat=n={}:v=0:a=1[acat]",
                a_labels.join(""),
                keep_segments.len()
            ));
            a_src = "acat".to_string();
        }
    }

    if !has_cuts {
        graph_parts.push(format!(
            "[0:v]trim=start=0:end={raw_duration:.3},setpts=PTS-STARTPTS[vtrim]"
        ));
        v_src = "vtrim".to_string();
        if media.has_audio {
            graph_parts.push(format!(
                "[0:a]atrim=start=0:end={raw_duration:.3},asetpts=PTS-STARTPTS[atrim]"
            ));
            a_src = "atrim".to_string();
        }
    }

    let spd = speed.clamp(0.8, 1.5);
    if (spd - 1.0).abs() >= 0.005 {
        graph_parts.push(format!("[{v_src}]setpts=PTS/{spd:.4},fps=30[vspd]"));
        v_src = "vspd".to_string();
        if media.has_audio {
            graph_parts.push(format!("[{a_src}]atempo={spd:.4}[aspd]"));
            a_src = "aspd".to_string();
        }
    }

    let v_graph = filter_graph_custom_source_with_crop(
        &v_src,
        format,
        use_second,
        composition,
        banner_size,
        banner_x,
        banner_y,
        banner_scale,
        crop_x,
        crop_y,
        crop_zoom,
        crop_x_expr,
        subs_filter,
    );
    graph_parts.push(v_graph);

    let has_audio_out = if let Some(m_idx) = music_idx {
        let vol = (music_volume.clamp(0.0, 100.0) / 100.0).clamp(0.01, 1.0);
        if media.has_audio {
            if music_ducking {
                graph_parts.push(format!(
                    "[{a_src}]aformat=sample_rates=48000:channel_layouts=stereo,asplit=2[voice][sc];\
                     [{m_idx}:a:0]aformat=sample_rates=48000:channel_layouts=stereo,volume={vol:.3}[bgm];\
                     [bgm][sc]sidechaincompress=threshold=0.025:ratio=6:attack=25:release=320[ducked];\
                     [voice][ducked]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,{LOUDNORM}[aout]"
                ));
            } else {
                graph_parts.push(format!(
                    "[{a_src}]aformat=sample_rates=48000:channel_layouts=stereo[voice];\
                     [{m_idx}:a:0]aformat=sample_rates=48000:channel_layouts=stereo,volume={vol:.3}[bgm];\
                     [voice][bgm]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,{LOUDNORM}[aout]"
                ));
            }
        } else {
            graph_parts.push(format!(
                "[{m_idx}:a:0]aformat=sample_rates=48000:channel_layouts=stereo,volume={vol:.3},atrim=0:{:.3},asetpts=PTS-STARTPTS[aout]",
                out_duration.max(0.2)
            ));
        }
        true
    } else if media.has_audio {
        graph_parts.push(format!(
            "[{a_src}]aformat=sample_rates=48000:channel_layouts=stereo,{LOUDNORM}[aout]"
        ));
        true
    } else {
        false
    };

    if is_vulkan {
        graph_parts.push("[v]format=nv12,hwupload[vvk]".to_string());
    }
    args.push("-filter_complex".into());
    args.push(graph_parts.join(";"));
    args.push("-map".into());
    args.push(if is_vulkan { "[vvk]".into() } else { "[v]".into() });

    if has_audio_out {
        args.push("-map".into());
        args.push("[aout]".into());
        args.push("-c:a".into());
        args.push("aac".into());
        args.push("-b:a".into());
        args.push("192k".into());
        args.push("-ar".into());
        args.push("48000".into());
    } else {
        args.push("-an".into());
    }

    args.push("-c:v".into());
    args.push(encoder.to_string());
    if encoder == "libx264" {
        for value in ["-preset", "veryfast", "-crf", "20"] {
            args.push(value.into());
        }
    } else {
        match encoder {
            "h264_videotoolbox" => {
                for value in ["-allow_sw", "1"] {
                    args.push(value.into());
                }
            }
            "h264_nvenc" => {
                for value in ["-preset", "p4"] {
                    args.push(value.into());
                }
            }
            "h264_amf" => {
                for value in ["-quality", "balanced"] {
                    args.push(value.into());
                }
            }
            "h264_qsv" => {
                for value in ["-preset", "veryfast"] {
                    args.push(value.into());
                }
            }
            _ => {}
        }
        for value in ["-b:v", "8M", "-maxrate", "10M", "-bufsize", "16M"] {
            args.push(value.into());
        }
    }
    if !is_vulkan {
        args.push("-pix_fmt".into());
        args.push("yuv420p".into());
    }
    for value in [
        "-r",
        "30",
        "-movflags",
        "+faststart",
        "-t",
        &secs(out_duration.max(0.2)),
        "-progress",
        "pipe:1",
        "-nostats",
    ] {
        args.push(value.into());
    }
    args.push(output.to_string_lossy().into_owned());
    args
}

/// Находит речевые интервалы внутри отрезка клипа (0..duration), вырезая глухие паузы >= 0.6 с.
fn detect_voiced_segments(tc: &Toolchain, input: &Path, start: f64, duration: f64) -> Vec<(f64, f64)> {
    if duration < 2.2 {
        return vec![(0.0, duration)];
    }
    let tmp_wav = std::env::temp_dir().join(format!(
        "vc2-sil-{}-{}.wav",
        std::process::id(),
        (start * 100.0) as u64
    ));
    let mut noop = |_p: f64| {};
    if tc.extract_wav_slice(input, start, duration, &tmp_wav, &mut noop).is_err() {
        let _ = fs::remove_file(&tmp_wav);
        return vec![(0.0, duration)];
    }
    let Ok(bytes) = fs::read(&tmp_wav) else {
        let _ = fs::remove_file(&tmp_wav);
        return vec![(0.0, duration)];
    };
    let _ = fs::remove_file(&tmp_wav);
    if bytes.len() <= 44 + 640 {
        return vec![(0.0, duration)];
    }
    let pcm = &bytes[44..];
    // Окно 20 мс при 16 кГц mono PCM16 = 320 сэмплов = 640 байт.
    const WIN_BYTES: usize = 640;
    let n_wins = pcm.len() / WIN_BYTES;
    if n_wins < 30 {
        return vec![(0.0, duration)];
    }
    let mut rms: Vec<f64> = Vec::with_capacity(n_wins);
    for w in 0..n_wins {
        let chunk = &pcm[w * WIN_BYTES..(w + 1) * WIN_BYTES];
        let mut sq = 0.0_f64;
        for pair in chunk.chunks_exact(2) {
            let s = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
            sq += s * s;
        }
        rms.push((sq / 320.0).sqrt());
    }
    let mut sorted = rms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let floor = sorted[sorted.len() * 15 / 100];
    let peak = sorted.last().copied().unwrap_or(0.0);
    if peak <= 0.005 {
        return vec![(0.0, duration)];
    }
    let thr = (floor * 2.4).max(peak * 0.055).max(0.0035);

    // Мягкий запас 140 мс (7 окон) вокруг речи, чтобы не рубить вдохи и согласные.
    let mut active = vec![false; n_wins];
    for (i, &val) in rms.iter().enumerate() {
        if val >= thr {
            let lo = i.saturating_sub(7);
            let hi = (i + 7).min(n_wins - 1);
            for slot in &mut active[lo..=hi] {
                *slot = true;
            }
        }
    }

    let mut raw_segs: Vec<(f64, f64)> = Vec::new();
    let mut cur_start: Option<usize> = None;
    for (i, &on) in active.iter().enumerate() {
        if on && cur_start.is_none() {
            cur_start = Some(i);
        } else if !on {
            if let Some(s_idx) = cur_start.take() {
                raw_segs.push((s_idx as f64 * 0.02, i as f64 * 0.02));
            }
        }
    }
    if let Some(s_idx) = cur_start {
        raw_segs.push((s_idx as f64 * 0.02, (n_wins as f64 * 0.02).min(duration)));
    }

    // Склеиваем паузы короче 0.56 с (с учётом 0.28 с запаса это реальные паузы >= 0.6–0.8 с).
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (s, e) in raw_segs {
        if let Some(last) = merged.last_mut() {
            if s - last.1 < 0.56 {
                last.1 = e.min(duration);
                continue;
            }
        }
        if e - s >= 0.16 {
            merged.push((s.max(0.0), e.min(duration)));
        }
    }

    let kept: f64 = merged.iter().map(|(a, b)| b - a).sum();
    if merged.len() < 2 || kept < 1.0 || kept > duration - 0.35 || merged.len() > 45 {
        return vec![(0.0, duration)];
    }
    merged
}

/// Извлекает готовую вертикальную JPEG-обложку ролика (и при необходимости накладывает заголовок-хук).
fn generate_cover_jpeg(
    tc: &Toolchain,
    rendered_mp4: &Path,
    out_duration: f64,
    extra_title: Option<&str>,
    format: Format,
    out_jpg: &Path,
) -> Result<(), String> {
    let sample_t = (0.35_f64).min((out_duration * 0.4).max(0.05));
    let mut temp_ass: Option<PathBuf> = None;
    let mut vf_arg: Option<String> = None;
    if let Some(title) = extra_title.map(str::trim).filter(|s| !s.is_empty()) {
        let (w, h) = format.dims();
        let hook = subs::HookOverlay {
            text: title.to_string(),
            duration: 5.0,
            y_percent: 22.0,
        };
        if let Ok(Some(ass_path)) = subs::write_clip_ass_with_hook(
            None,
            0.0,
            5.0,
            &SubtitleStyle::default(),
            Some(&hook),
            w,
            h,
        ) {
            vf_arg = Some(subs::burn_filter(&ass_path));
            temp_ass = Some(ass_path);
        }
    }

    let mut cmd = crate::resources::command(&tc.ffmpeg, tc.limits);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-y",
        "-loglevel",
        "error",
        "-ss",
        &format!("{sample_t:.2}"),
        "-i",
    ])
    .arg(rendered_mp4);
    if let Some(ref vf) = vf_arg {
        cmd.args(["-vf", vf]);
    }
    cmd.args(["-frames:v", "1", "-q:v", "2"]).arg(out_jpg);
    let st = cmd.status().map_err(|e| e.to_string());
    if let Some(ass) = temp_ass {
        let _ = fs::remove_file(ass);
    }
    let st = st?;
    if !st.success() || !out_jpg.is_file() {
        return Err("не удалось сохранить обложку".to_string());
    }
    Ok(())
}

/// Собирает готовое описание и хэштеги для публикации в TikTok / Reels / Shorts.
fn build_clip_description(
    index: usize,
    hook_title: Option<&str>,
    all_cues: Option<&[subs::Cue]>,
    start: f64,
    end: f64,
    project: &str,
) -> String {
    let headline = hook_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} · часть {}", project.trim(), index + 1));

    let mut excerpt_words: Vec<String> = Vec::new();
    let mut tag_candidates: Vec<String> = Vec::new();
    if let Some(cues) = all_cues {
        for cue in cues.iter().filter(|c| c.end > start + 0.1 && c.start < end) {
            if excerpt_words.len() < 22 {
                for w in cue.text.split_whitespace() {
                    excerpt_words.push(w.to_string());
                }
            }
            for w in cue.text.split(|ch: char| !ch.is_alphanumeric()) {
                let low = w.to_lowercase();
                if low.chars().count() >= 5 && tag_candidates.len() < 4 && !tag_candidates.contains(&low) {
                    tag_candidates.push(low);
                }
            }
        }
    }

    let mut hashtags: Vec<String> = tag_candidates.into_iter().map(|t| format!("#{t}")).collect();
    for base in ["#shorts", "#reels", "#tiktok", "#рек"] {
        hashtags.push(base.to_string());
    }

    if excerpt_words.is_empty() {
        format!("{headline}\n\n{}", hashtags.join(" "))
    } else {
        let body: String = excerpt_words.into_iter().take(20).collect::<Vec<_>>().join(" ");
        format!("{headline}\n\n«{body}…»\n\n{}", hashtags.join(" "))
    }
}

/// Читает SRT (вместе с пословными таймкодами `.words.json`), если субтитры включены.
fn prepare_subtitles(options: &SubtitleOptions) -> Result<Option<Vec<subs::Cue>>, String> {
    if !options.enabled {
        return Ok(None);
    }
    let raw = options
        .srt
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "субтитры включены, но текст ещё не распознан: нажмите «Сделать субтитры локально» или повторите экспорт".to_string()
        })?;
    let path = Path::new(raw);
    ensure_file(path)?;
    let cues = subs::load_cues_from_path(path)?;
    if cues.is_empty() {
        return Err("SRT пуст: в нём нет ни одной реплики".to_string());
    }
    Ok(Some(cues))
}

/// Строит filter_complex строку. Отдельная функция — её удобно проверять тестом.
#[allow(dead_code)]
pub fn filter_graph(
    format: Format,
    has_second: bool,
    banner: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
) -> String {
    filter_graph_with(format, has_second, banner, banner_x, banner_y, None)
}

/// То же, но с необязательным фильтром субтитров в конце цепочки.
pub fn filter_graph_with(
    format: Format,
    has_second: bool,
    banner: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    subs_filter: Option<&str>,
) -> String {
    filter_graph_full(format, has_second, banner, banner_x, banner_y, 80.0, 50.0, None, subs_filter)
}

/// Полный граф фильтров: поддерживает ширину баннера (`banner_scale`, %),
/// ручной сдвиг кропа (`crop_x`, 0..100) и динамическую траекторию лица (`crop_x_expr`).
#[allow(clippy::too_many_arguments)]
pub fn filter_graph_full(
    format: Format,
    has_second: bool,
    banner: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
) -> String {
    filter_graph_mode(
        format,
        has_second,
        "",
        banner,
        banner_x,
        banner_y,
        banner_scale,
        crop_x,
        crop_x_expr,
        subs_filter,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn filter_graph_mode(
    format: Format,
    has_second: bool,
    composition: &str,
    banner: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
) -> String {
    filter_graph_custom_source_with_crop(
        "0:v",
        format,
        has_second,
        composition,
        banner,
        banner_x,
        banner_y,
        banner_scale,
        crop_x,
        50.0,
        100.0,
        crop_x_expr,
        subs_filter,
    )
}

#[allow(clippy::too_many_arguments)]
fn filter_graph_custom_source_with_crop(
    v_src: &str,
    format: Format,
    has_second: bool,
    composition: &str,
    banner: Option<(u32, u32)>,
    banner_x: f64,
    banner_y: f64,
    banner_scale: f64,
    crop_x: f64,
    crop_y: f64,
    crop_zoom: f64,
    crop_x_expr: Option<&str>,
    subs_filter: Option<&str>,
) -> String {
    let (width, height) = format.dims();
    let mut parts: Vec<String> = Vec::new();
    let comp = composition.trim().to_ascii_lowercase();
    let is_blur = comp == "blur";
    let use_second = has_second && !is_blur;
    let split = use_second
        && match comp.as_str() {
            "dual" => true,
            "pip" => false,
            _ => format == Format::Vertical,
        };
    let base_h = if split { even(height / 2) } else { height };

    if is_blur {
        parts.push(format!(
            "[{v_src}]fps=30,split=2[bg0][fg0];\
             [bg0]scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height},boxblur=22:2,eq=brightness=-0.15[bg];\
             [fg0]scale={width}:{height}:force_original_aspect_ratio=decrease[fg];\
             [bg][fg]overlay=(W-w)/2:(H-h)/2,setsar=1[base0]"
        ));
    } else {
        let cx = if crop_x.is_finite() { crop_x.clamp(0.0, 100.0) } else { 50.0 };
        let cy = if crop_y.is_finite() { crop_y.clamp(0.0, 100.0) } else { 50.0 };
        let z = if crop_zoom.is_finite() {
            (crop_zoom / 100.0).clamp(1.0, 2.5)
        } else {
            1.0
        };
        let (scale_w, scale_h) = if (z - 1.0).abs() < 0.005 {
            (width, base_h)
        } else {
            (
                even((width as f64 * z).round() as u32),
                even((base_h as f64 * z).round() as u32),
            )
        };
        let y_expr = if (cy - 50.0).abs() < 0.1 {
            format!("(ih-{base_h})/2")
        } else {
            format!("(ih-{base_h})*{:.4}", cy / 100.0)
        };
        let crop_expr = if let Some(expr) = crop_x_expr.filter(|s| !s.trim().is_empty()) {
            format!("crop={width}:{base_h}:'{expr}':{y_expr}")
        } else if (cx - 50.0).abs() < 0.1 && (cy - 50.0).abs() < 0.1 {
            format!("crop={width}:{base_h}")
        } else {
            format!("crop={width}:{base_h}:(iw-{width})*{:.4}:{y_expr}", cx / 100.0)
        };
        parts.push(format!(
            "[{v_src}]scale={scale_w}:{scale_h}:force_original_aspect_ratio=increase,{crop_expr},setsar=1,fps=30[base0]"
        ));
    }

    let mut last = "base0".to_string();
    let mut input_index = 1usize;

    if use_second {
        let (pip_w, pip_h, x, y) = if split {
            let bottom_h = height - base_h;
            (width, even(bottom_h), 0, base_h)
        } else if format == Format::Vertical {
            let size = even(width / 3);
            let pip_h = even(size * 4 / 3);
            (size, pip_h, width - size - 48, height - pip_h - 320)
        } else {
            pip_rect(format)
        };
        parts.push(format!(
            "[{input_index}:v]scale={pip_w}:{pip_h}:force_original_aspect_ratio=increase,crop={pip_w}:{pip_h},setsar=1,fps=30[second]"
        ));
        if split {
            parts.push(format!("[{last}][second]vstack=inputs=2[base1]"));
        } else {
            parts.push(format!("[{last}][second]overlay={x}:{y}:eof_action=repeat[base1]"));
        }
        last = "base1".to_string();
        input_index += 1;
    }

    if let Some((banner_width, banner_height)) = banner {
        let ratio = if banner_scale.is_finite() {
            banner_scale.clamp(10.0, 95.0) / 100.0
        } else {
            0.4
        };
        let mut target_w = even((width as f64 * ratio).round() as u32);
        let mut target_h = even(
            (target_w as f64 * banner_height as f64 / banner_width.max(1) as f64).round() as u32,
        );
        if target_h > height {
            let scale = height as f64 / target_h as f64;
            target_w = even((target_w as f64 * scale).round() as u32);
            target_h = even(height);
        }

        let x = clamp_to(
            (width as f64 * banner_x / 100.0 - target_w as f64 / 2.0).round(),
            width.saturating_sub(target_w),
        );
        let y = clamp_to(
            (height as f64 * banner_y / 100.0 - target_h as f64 / 2.0).round(),
            height.saturating_sub(target_h),
        );

        parts.push(format!(
            "[{input_index}:v]scale={target_w}:{target_h},setsar=1[banner]"
        ));
        parts.push(format!(
            "[{last}][banner]overlay={x}:{y}:format=auto[based]"
        ));
        last = "based".to_string();
    }

    // Субтитры — последним слоем: они должны быть поверх баннера и PiP.
    match subs_filter {
        Some(filter) if !filter.trim().is_empty() => {
            parts.push(format!("[{last}]{filter},format=yuv420p[v]"));
        }
        _ => parts.push(format!("[{last}]format=yuv420p[v]")),
    }

    parts.join(";")
}

fn pip_rect(format: Format) -> (u32, u32, u32, u32) {
    let (width, height) = format.dims();
    const MARGIN: u32 = 48;
    match format {
        Format::Vertical => {
            let half = even(height / 2);
            (width, half, 0, height - half)
        }
        Format::Square
        | Format::Portrait45
        | Format::Classic43
        | Format::Portrait34
        | Format::Portrait23 => {
            let size = even(width / 3);
            (size, size, width - size - MARGIN, height - size - MARGIN)
        }
        Format::Wide | Format::Cinematic219 => {
            let pip_w = even(width / 4);
            let pip_h = even(pip_w * 9 / 16);
            (
                pip_w,
                pip_h,
                width - pip_w - MARGIN,
                height - pip_h - MARGIN,
            )
        }
    }
}

fn even(value: u32) -> u32 {
    (value & !1).max(2)
}

fn clamp_to(value: f64, max: u32) -> u32 {
    (value.round() as i64).clamp(0, max as i64) as u32
}

fn optional_file(raw: Option<&str>, label: &str) -> Result<Option<PathBuf>, String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(path) => {
            let path = crate::media_server::normalize_fs_path(path);
            ensure_file(&path).map_err(|err| format!("{label}: {err}"))?;
            Ok(Some(path))
        }
        None => Ok(None),
    }
}

fn png_size(path: &Path) -> Result<(u32, u32), String> {
    let mut file = File::open(path)
        .map_err(|e| format!("не удалось открыть баннер {}: {e}", path.display()))?;
    let mut header = [0u8; 24];
    file.read_exact(&mut header)
        .map_err(|_| "баннер меньше 24 байт — это не PNG".to_string())?;
    if &header[0..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("баннер должен быть PNG с прозрачностью".to_string());
    }
    let width = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
    let height = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
    if width == 0 || height == 0 {
        return Err("у PNG нулевой размер".to_string());
    }
    Ok((width, height))
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".to_string())
}

fn sanitize_file_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let mapped = if ch.is_alphanumeric() || ch == '-' || ch == '.' {
            Some(ch)
        } else if ch == ' ' || !ch.is_control() {
            Some('_')
        } else {
            None
        };
        if let Some(value) = mapped {
            // Схлопываем повторы: «Мой проект / 1» → «Мой_проект_1».
            if value == '_' && out.ends_with('_') {
                continue;
            }
            out.push(value);
        }
    }
    let trimmed = out.trim_matches(['_', '.']).to_string();
    let limited: String = trimmed.chars().take(60).collect();
    if limited.is_empty() {
        "clip".to_string()
    } else {
        limited
    }
}

fn clock_file(seconds: f64) -> String {
    let total = seconds.max(0.0).floor() as u64;
    format!(
        "{:02}-{:02}-{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}

fn secs(value: f64) -> String {
    format!("{value:.3}")
}

fn round(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_graph_uses_bottom_half_and_banner() {
        let graph = filter_graph(Format::Vertical, true, Some((400, 80)), 50.0, 86.0);
        assert_eq!(graph.matches("scale=1080:960").count(), 2);
        assert!(graph.contains("scale=1080:960"));
        assert!(graph.contains("vstack=inputs=2"));
        assert!(graph.contains("scale=864:172"));
        assert!(graph.contains("format=yuv420p"));
    }

    #[test]
    fn square_graph_uses_pip_corner() {
        let graph = filter_graph(Format::Square, true, None, 50.0, 86.0);
        assert!(graph.contains("scale=1080:1080"));
        assert!(graph.contains("scale=360:360"));
        assert!(graph.contains("overlay=672:672"));
    }

    #[test]
    fn wide_graph_uses_pip_corner() {
        let graph = filter_graph(Format::Wide, true, None, 50.0, 86.0);
        assert!(graph.contains("scale=1920:1080"));
        assert!(graph.contains("scale=480:270"));
        assert!(graph.contains("overlay=1392:762"));
    }

    #[test]
    fn sanitizer_keeps_readable_name() {
        assert_eq!(sanitize_file_name("Мой проект / 1"), "Мой_проект_1");
        assert_eq!(sanitize_file_name(""), "clip");
    }

    #[test]
    fn clock_formats_hours() {
        assert_eq!(clock_file(3725.0), "01-02-05");
    }

    #[test]
    fn clip_bounds_never_panic_near_the_end() {
        // Старт ближе 0,2 с к концу: раньше это был panic в clamp.
        let (start, end, len) = clip_bounds(9.99, 10.0, 10.0).expect("границы должны сжиматься");
        assert!((start - 9.8).abs() < 0.001);
        assert!((end - 10.0).abs() < 0.001);
        assert!((len - 0.2).abs() < 0.001);

        assert!(clip_bounds(0.0, 1.0, 0.1).is_err(), "слишком короткое видео");
        assert!(clip_bounds(f64::NAN, 1.0, 10.0).is_err());

        let (start, end, len) = clip_bounds(-5.0, 1.0, 10.0).expect("отрицательный старт");
        assert_eq!(start, 0.0);
        assert_eq!(end, 1.0);
        assert_eq!(len, 1.0);
    }

    #[test]
    fn default_folder_prefers_movies_but_falls_back() {
        let folder = default_project_dir("Мой проект").expect("папка должна вычисляться");
        // В обычной системе — Movies; в песочнице/без прав — Downloads или temp.
        assert!(
            folder.ends_with(std::path::Path::new("ViralCut2").join("Мой_проект")),
            "{folder:?}"
        );
        assert!(
            folder.to_string_lossy().contains("Movies")
                || folder.to_string_lossy().contains("Videos")
                || folder.to_string_lossy().contains("Downloads")
                || folder.starts_with(std::env::temp_dir()),
            "{folder:?}"
        );
    }

    #[test]
    fn writable_probe_detects_permissions() {
        let dir = std::env::temp_dir().join("vc-writable-test");
        assert!(crate::ytdlp::ensure_writable(dir.clone()).is_some());
        assert!(dir.join(".vc-write-test").exists() == false);
    }

    #[test]
    fn build_args_normalizes_loudness_and_skips_audio_when_absent() {
        let media = MediaInfo {
            path: "/tmp/vc-source.mp4".into(),
            duration: 60.0,
            width: 1920,
            height: 1080,
            fps: 30.0,
            has_audio: true,
            size_bytes: 1,
            video_codec: "h264".into(),
            audio_codec: Some("aac".into()),
            pix_fmt: Some("yuv420p".into()),
        };
        let args = build_args(
            Path::new("/tmp/vc-source.mp4"),
            &media,
            Format::Vertical,
            0.0,
            10.0,
            None,
            "",
            None,
            None,
            50.0,
            86.0,
            40.0,
            50.0,
            None,
            None,
            "libx264",
            Path::new("/tmp/vc-out.mp4"),
        );
        let joined = args.join(" ");
        assert!(joined.contains(LOUDNORM), "в экспорте должна быть нормализация: {joined}");
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("-c:v libx264"));
        assert!(!joined.contains(" -an "));

        let silent = MediaInfo { has_audio: false, audio_codec: None, ..media.clone() };
        let args = build_args(
            Path::new("/tmp/vc-source.mp4"),
            &silent,
            Format::Vertical,
            0.0,
            10.0,
            None,
            "",
            None,
            None,
            50.0,
            86.0,
            40.0,
            50.0,
            None,
            None,
            "libx264",
            Path::new("/tmp/vc-out.mp4"),
        );
        let joined = args.join(" ");
        assert!(!joined.contains("loudnorm"), "у файла без звука фильтра нет: {joined}");
        assert!(joined.contains("-an"));
    }

    #[test]
    fn subtitle_burn_is_last_filter_layer() {
        let filter = crate::subs::burn_filter(Path::new("/tmp/vc-clip.ass"));
        let graph = filter_graph_with(Format::Vertical, false, None, 50.0, 86.0, Some(&filter));
        assert!(graph.contains("subtitles=filename=/tmp/vc-clip.ass"));
        let subs_at = graph.find("subtitles=").expect("фильтр субтитров в графе");
        let format_at = graph.rfind("format=yuv420p").expect("финальный формат");
        assert!(subs_at < format_at, "субтитры должны идти до yuv420p");
        assert!(graph.ends_with("[v]"));
    }

    #[test]
    fn exports_clip_with_burned_subtitles() {
        let _guard = crate::ffmpeg::TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Ok(tc) = Toolchain::discover() else {
            return; // тест окружения: без ffmpeg нечего проверять
        };
        let dir = std::env::temp_dir().join(format!("viralcut2-test-subs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("временная папка");
        let source = dir.join("source.mp4");
        let second = dir.join("second.mp4");
        for (path, color) in [(&source, "red"), (&second, "blue")] {
            let status = std::process::Command::new(&tc.ffmpeg)
                .args(["-loglevel", "error", "-f", "lavfi", "-i",
                    &format!("color={color}:s=128x96:d=1"), "-c:v", "libx264"])
                .arg(path).status().unwrap();
            assert!(status.success());
        }
        let srt = dir.join("clip.srt");
        fs::write(&srt, "1\n00:00:00,200 --> 00:00:02,000\n Тест\n").expect("srt");

        let options = ExportOptions {
            input: source.to_string_lossy().into_owned(),
            project: "test-subs".to_string(),
            format: "9:16".to_string(),
            moments: vec![Moment {
                id: 0,
                start: 0.0,
                end: 1.0,
                duration: 1.0,
                score: 90,
                loudness: -20.0,
                speech_ratio: 1.0,
                basis: "motion".to_string(),
                hook: None,
                reason: None,
            }],
            second_video: Some(second.to_string_lossy().into_owned()),
            composition: "dual".to_string(),
            clip_subs: [(0, SubtitleStyle { x_percent: 75.0, y_percent: 90.0, ..Default::default() })].into(),
            banner: None,
            banner_x: 50.0,
            banner_y: 86.0,
            banner_scale: 40.0,
            output_dir: Some(dir.to_string_lossy().into_owned()),
            subs: SubtitleOptions {
                enabled: true,
                srt: Some(srt.to_string_lossy().into_owned()),
                ..SubtitleOptions::default()
            },
            resource_percent: Some(50),
            encoder: Some("libx264".to_string()),
            crop_track: false,
            crop_x: 50.0,
            crop_y: 50.0,
            crop_zoom: 100.0,
            crop_smooth: 70.0,
            crop_dead_zone: 8.0,
            second_random_offset: false,
            hook_enabled: false,
            hook_duration: 3.0,
            hook_y: 18.0,
            speed: 1.0,
            music_path: None,
            music_volume: 22.0,
            music_ducking: true,
            trim_silence: false,
            named_files: false,
            generate_covers: false,
        };

        let result = export(&tc, &options, &mut |_| {}).expect("экспорт с субтитрами");
        assert_eq!(result.files.len(), 1);
        assert_eq!(result.subtitled_clips, 1);
        assert_eq!(result.srt_path.as_deref(), Some(srt.to_string_lossy().as_ref()));
        let file = &result.files[0];
        let sample = std::process::Command::new(&tc.ffmpeg)
            .args(["-loglevel", "error", "-ss", "0.5", "-i", &file.path, "-frames:v", "1",
                "-vf", "scale=108:192", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"])
            .output().unwrap();
        assert!(sample.status.success());
        let frame = sample.stdout;
        assert_eq!(frame.len(), 108 * 192 * 3);
        let top = &frame[0..3];
        let bottom = &frame[108 * 100 * 3..][..3];
        assert!(top[0] > 200 && top[2] < 20);
        assert!(bottom[2] > 200 && bottom[0] < 20);
        let mut text_pixels = 0;
        for (index, pixel) in frame.chunks_exact(3).enumerate() {
            if pixel.iter().all(|v| *v > 150) {
                let x = index % 108;
                let y = index / 108;
                assert!((65..97).contains(&x) && (165..181).contains(&y),
                    "текст вне заданного места: {x}, {y}");
                text_pixels += 1;
            }
        }
        assert!(text_pixels > 5, "текст отсутствует на кадре");
        let info = media::probe(&tc, Path::new(&file.path)).expect("ffprobe читает результат");
        assert_eq!((info.width, info.height), (1080, 1920));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encoder_names_are_validated() {
        assert_eq!(encoder_name(Some("cpu")).unwrap(), "libx264");
        assert_eq!(encoder_name(Some("videotoolbox")).unwrap(), "h264_videotoolbox");
        assert_eq!(encoder_name(Some("mf")).unwrap(), "h264_mf");
        assert_eq!(encoder_name(Some("nvenc")).unwrap(), "h264_nvenc");
        assert_eq!(encoder_name(Some("amf")).unwrap(), "h264_amf");
        assert_eq!(encoder_name(Some("qsv")).unwrap(), "h264_qsv");
        assert_eq!(encoder_name(Some("vulkan")).unwrap(), "h264_vulkan");
        assert_eq!(encoder_name(Some("openh264")).unwrap(), "libopenh264");
        assert!(encoder_name(Some("no-such")).is_err());
        #[cfg(target_os = "macos")]
        assert_eq!(encoder_name(None).unwrap(), "h264_videotoolbox");
    }

    #[test]
    fn formats_parse() {
        assert_eq!(Format::parse("9:16").unwrap().dims(), (1080, 1920));
        assert_eq!(Format::parse("4:5").unwrap().dims(), (1080, 1350));
        assert_eq!(Format::parse("1:1").unwrap().dims(), (1080, 1080));
        assert_eq!(Format::parse("4:3").unwrap().dims(), (1440, 1080));
        assert_eq!(Format::parse("16:9").unwrap().dims(), (1920, 1080));
        assert_eq!(Format::parse("21:9").unwrap().dims(), (2560, 1080));
        assert_eq!(Format::parse("3:4").unwrap().dims(), (1080, 1440));
        assert_eq!(Format::parse("2:3").unwrap().dims(), (1080, 1620));
        assert!(Format::parse("5:7").is_err());
    }

    #[test]
    fn blur_mode_builds_split_boxblur_overlay_graph() {
        let g = filter_graph_mode(
            Format::Vertical,
            true,
            "blur",
            None,
            50.0,
            86.0,
            40.0,
            50.0,
            None,
            None,
        );
        assert!(g.contains("boxblur=22:2"));
        assert!(g.contains("force_original_aspect_ratio=decrease"));
        assert!(!g.contains("vstack"), "blur не должен включать 50/50 второго видео");
    }

    #[test]
    fn crop_zoom_and_xy_pan_build_exact_ffmpeg_expressions_and_vt_allows_sw() {
        let g = filter_graph_custom_source_with_crop(
            "0:v",
            Format::Vertical,
            false,
            "clean",
            None,
            50.0,
            86.0,
            40.0,
            25.0,
            75.0,
            130.0,
            None,
            None,
        );
        // 1080 * 1.3 = 1404, 1920 * 1.3 = 2496
        assert!(g.contains("scale=1404:2496:force_original_aspect_ratio=increase"), "g={g}");
        assert!(g.contains("crop=1080:1920:(iw-1080)*0.2500:(ih-1920)*0.7500"), "g={g}");

        let media = MediaInfo {
            path: "/tmp/vc-source.mp4".into(),
            duration: 10.0,
            width: 1080,
            height: 1920,
            fps: 30.0,
            has_audio: false,
            size_bytes: 1,
            video_codec: "h264".into(),
            audio_codec: None,
            pix_fmt: Some("yuv420p".into()),
        };
        let vt_args = build_args_with_offset_crop(
            Path::new("/tmp/vc-source.mp4"),
            &media,
            Format::Vertical,
            0.0,
            5.0,
            None,
            0.0,
            "clean",
            None,
            None,
            50.0,
            86.0,
            40.0,
            50.0,
            50.0,
            100.0,
            None,
            None,
            "h264_videotoolbox",
            Path::new("/tmp/vc-out.mp4"),
        );
        let joined = vt_args.join(" ");
        assert!(joined.contains("-c:v h264_videotoolbox -allow_sw 1"), "joined={joined}");
    }

    #[test]
    fn exports_blur_with_music_ducking_speed_cover_and_passport() {
        let _guard = crate::ffmpeg::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(tc) = Toolchain::discover() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("vc2-test-adv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");

        let source = dir.join("wide_talk.mp4");
        let st = std::process::Command::new(&tc.ffmpeg)
            .args([
                "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=1.6",
                "-f", "lavfi", "-i", "sine=frequency=300:duration=1.6",
                "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac",
            ])
            .arg(&source)
            .status()
            .unwrap();
        assert!(st.success());

        let music = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources/music/01-lofi-chill.m4a");
        assert!(music.is_file(), "встроенный трек должен лежать в resources/music");

        let options = ExportOptions {
            input: source.to_string_lossy().into_owned(),
            project: "adv-pack".to_string(),
            format: "9:16".to_string(),
            moments: vec![Moment {
                id: 1,
                start: 0.0,
                end: 1.5,
                duration: 1.5,
                score: 92,
                loudness: -18.0,
                speech_ratio: 0.9,
                basis: "speech".to_string(),
                hook: Some("Главный секрет удержания".to_string()),
                reason: None,
            }],
            second_video: None,
            composition: "blur".to_string(),
            banner: None,
            banner_x: 50.0,
            banner_y: 86.0,
            banner_scale: 40.0,
            output_dir: Some(dir.to_string_lossy().into_owned()),
            subs: SubtitleOptions::default(),
            clip_subs: Default::default(),
            resource_percent: Some(60),
            encoder: Some("libx264".to_string()),
            crop_track: false,
            crop_x: 50.0,
            crop_y: 50.0,
            crop_zoom: 100.0,
            crop_smooth: 70.0,
            crop_dead_zone: 8.0,
            second_random_offset: false,
            hook_enabled: true,
            hook_duration: 2.0,
            hook_y: 18.0,
            speed: 1.15,
            music_path: Some(music.to_string_lossy().into_owned()),
            music_volume: 25.0,
            music_ducking: true,
            trim_silence: false,
            named_files: true,
            generate_covers: true,
        };

        let res = export(&tc, &options, &mut |_| {}).expect("продвинутый экспорт проходит");
        assert_eq!(res.files.len(), 1);
        let f = &res.files[0];
        assert!(f.path.contains("01_Главный_секрет_удержания.mp4"), "имя файла: {}", f.path);
        assert!(f.cover_path.as_deref().map(|p| Path::new(p).is_file()).unwrap_or(false));
        assert!(f.description.as_deref().unwrap_or("").contains("#shorts"));
        assert!(dir.join("ПАСПОРТ_ПАЧКИ.txt").is_file());
        let info = media::probe(&tc, Path::new(&f.path)).unwrap();
        assert_eq!((info.width, info.height), (1080, 1920));
        assert!(info.has_audio);
        let _ = fs::remove_dir_all(&dir);
    }
}
