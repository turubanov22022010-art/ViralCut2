//! Поиск ffmpeg/ffprobe и запуск процессов.
//!
//! Правило поиска (как в задании):
//! 1. env `VIRALCUT2_FFMPEG` (и `VIRALCUT2_FFPROBE` для пробника);
//! 2. рядом с бинарником в dev-сборке (`target/debug` → корень репозитория);
//! 3. в `ViralCut2.app/Contents/Resources/ffmpeg` (рядом с MacOS/).

use crate::resources::ResourceLimit;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Toolchain {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// Лимит ресурсов: потоки `-threads` и приоритет `nice`.
    pub limits: ResourceLimit,
}

/// Пользователь нажал «Остановить»: текущий ffmpeg убивается, задача
/// завершается ошибкой «остановлено», а следующий запуск начинает с чистого флага.
static CANCEL: AtomicBool = AtomicBool::new(false);

pub fn request_cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

pub fn clear_cancel() {
    CANCEL.store(false, Ordering::SeqCst);
}

pub fn cancel_requested() -> bool {
    CANCEL.load(Ordering::SeqCst)
}

impl Toolchain {
    /// Находит ffmpeg и ffprobe с учётом текущего лимита ресурсов пользователя.
    pub fn discover() -> Result<Toolchain, String> {
        Self::discover_with(crate::resources::active_limit())
    }

    /// То же, но с лимитом ресурсов из настроек.
    pub fn discover_with(limits: ResourceLimit) -> Result<Toolchain, String> {
        let ffmpeg = find_ffmpeg()?;
        let ffprobe = find_ffprobe(&ffmpeg);
        Ok(Toolchain {
            ffmpeg,
            ffprobe,
            limits,
        })
    }

    /// Аргументы потоков для ffmpeg (пусто на 100 %).
    pub fn thread_args(&self) -> Vec<String> {
        self.limits.thread_args()
    }

    /// Накладывает лимит потоков сразу на три узла FFmpeg:
    /// 1) граф фильтров (`-filter_threads N -filter_complex_threads N` — для 50/50 и вжигания субтитров),
    /// 2) каждый входной декодер (`-threads N` перед каждым `-i`),
    /// 3) выходной энкодер (`-threads N` перед выходным файлом).
    pub fn apply_ffmpeg_limits(&self, raw_args: &[String]) -> Vec<String> {
        if self.limits.percent() >= crate::resources::MAX_PERCENT || raw_args.is_empty() {
            return raw_args.to_vec();
        }
        let n = self.limits.threads().to_string();
        let mut out: Vec<String> = Vec::with_capacity(raw_args.len() + 12);
        out.push("-filter_threads".to_string());
        out.push(n.clone());
        out.push("-filter_complex_threads".to_string());
        out.push(n.clone());

        let body_len = raw_args.len().saturating_sub(1);
        for idx in 0..body_len {
            let arg = &raw_args[idx];
            if arg == "-i" {
                let already_capped = out.len() >= 2 && out[out.len() - 2] == "-threads";
                if !already_capped {
                    out.push("-threads".to_string());
                    out.push(n.clone());
                }
            }
            out.push(arg.clone());
        }

        if let Some(last) = raw_args.last() {
            let already_capped = out.len() >= 2 && out[out.len() - 2] == "-threads";
            if !already_capped {
                out.push("-threads".to_string());
                out.push(n);
            }
            out.push(last.clone());
        }
        out
    }

    /// Команда с `nice`, если лимит ниже 100 %.
    fn command(&self) -> std::process::Command {
        crate::resources::command(&self.ffmpeg, self.limits)
    }

    /// Извлекает моно-WAV 16 кГц PCM16 — вход для RMS-анализа.
    pub fn extract_wav(
        &self,
        input: &Path,
        out: &Path,
        duration: f64,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<(), String> {
        let mut args = vec![
            "-nostdin".into(),
            "-hide_banner".into(),
            "-y".into(),
            "-loglevel".into(),
            "error".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-i".into(),
            input.to_string_lossy().into_owned(),
            "-vn".into(),
            "-af".into(),
            "highpass=f=70,lowpass=f=7900,aresample=async=1:first_pts=0".into(),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "16000".into(),
            "-c:a".into(),
            "pcm_s16le".into(),
        ];
        // `-threads` добавит run_with_progress — не дублируем.
        args.push("-f".into());
        args.push("wav".into());
        args.push(out.to_string_lossy().into_owned());
        self.run_with_progress(&args, duration, on_progress)
    }

    /// Вырезает аудио-отрезок (start..start+duration) в 16 кГц mono PCM16 WAV
    /// с точным сэмпловым позиционированием (`-ss` после `-i`) без сдвига голоса.
    pub fn extract_wav_slice(
        &self,
        input: &Path,
        start: f64,
        duration: f64,
        out: &Path,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<(), String> {
        let safe_start = start.max(0.0);
        let safe_dur = duration.max(0.3);
        let mut args = vec![
            "-nostdin".into(),
            "-hide_banner".into(),
            "-y".into(),
            "-loglevel".into(),
            "error".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-i".into(),
            input.to_string_lossy().into_owned(),
            "-ss".into(),
            format!("{safe_start:.3}"),
            "-t".into(),
            format!("{safe_dur:.3}"),
            "-vn".into(),
            "-af".into(),
            "highpass=f=70,lowpass=f=7900,aresample=async=1:first_pts=0".into(),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "16000".into(),
            "-c:a".into(),
            "pcm_s16le".into(),
            "-f".into(),
            "wav".into(),
            out.to_string_lossy().into_owned(),
        ];
        self.run_with_progress(&mut args, safe_dur, on_progress)
    }

    /// Пиксельная «энергия» для исходников без звука.
    ///
    /// Кадр 64×64 в градациях серого при 10 fps; на окно 0,5 с берётся
    /// средняя абсолютная разница соседних кадров (0..100). Это не нейросеть
    /// и не анализ сцен — только движение, честная замена RMS для немого видео.
    pub fn motion_levels(
        &self,
        input: &Path,
        duration: f64,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<Vec<f64>, String> {
        const SIZE: usize = 64;
        const FPS: usize = 10;
        const FRAME: usize = SIZE * SIZE;

        let mut args: Vec<String> = vec![
            "-nostdin".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-i".into(),
            input.to_string_lossy().into_owned(),
            "-an".into(),
            "-vf".into(),
            format!("fps={FPS},scale={SIZE}:{SIZE}:flags=fast_bilinear,format=gray"),
        ];
        args.push("-f".into());
        args.push("rawvideo".into());
        args.push("-pix_fmt".into());
        args.push("gray".into());
        args.push("-".into());
        let args = self.apply_ffmpeg_limits(&args);

        let mut child: Child = self
            .command()
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "не удалось запустить ffmpeg ({}): {e}",
                    self.ffmpeg.display()
                )
            })?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "ffmpeg не отдал поток ошибок".to_string())?;
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut buf);
            buf
        });

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ffmpeg не отдал видеопоток".to_string())?;
        let mut reader = BufReader::new(stdout);
        let mut buf = vec![0u8; FRAME];
        let mut prev = vec![0u8; FRAME];
        let mut have_prev = false;
        let mut levels: Vec<f64> = Vec::new();
        let mut window_sum = 0.0f64;
        let mut window_n = 0usize;
        let frames_per_window = FPS / 2;
        let mut frames_read: u64 = 0;
        let mut last_emit: Option<Instant> = None;

        loop {
            match read_full_frame(&mut reader, &mut buf)? {
                false => break,
                true => {}
            }
            let activity = if have_prev {
                let mut sum = 0u64;
                for i in 0..FRAME {
                    sum += (buf[i] as i32 - prev[i] as i32).unsigned_abs() as u64;
                }
                (sum as f64 / FRAME as f64) / 255.0 * 100.0
            } else {
                0.0
            };
            prev.copy_from_slice(&buf);
            have_prev = true;
            window_sum += activity;
            window_n += 1;
            if window_n >= frames_per_window {
                levels.push(window_sum / window_n as f64);
                window_sum = 0.0;
                window_n = 0;
            }
            frames_read += 1;
            if duration > 0.0 {
                let elapsed = frames_read as f64 / (duration * FPS as f64);
                if last_emit.map_or(true, |t| t.elapsed() >= Duration::from_millis(120)) {
                    last_emit = Some(Instant::now());
                    on_progress((elapsed * 100.0).clamp(0.0, 99.0));
                }
            }
        }
        if window_n > 0 {
            levels.push(window_sum / window_n as f64);
        }

        let status = child
            .wait()
            .map_err(|e| format!("не удалось дождаться ffmpeg: {e}"))?;
        let err = stderr_reader.join().unwrap_or_default();
        if !status.success() {
            return Err(format!(
                "ffmpeg не смог разобрать кадры: {}",
                tail_text(&err)
            ));
        }
        if levels.is_empty() {
            return Err("ffmpeg не вернул ни одного кадра для анализа".to_string());
        }
        on_progress(100.0);
        Ok(levels)
    }

    /// Экспорт с разбором `-progress pipe:1`, чтобы UI видел проценты внутри клипа.
    pub fn run_with_progress(
        &self,
        args: &[String],
        duration: f64,
        on_progress: &mut dyn FnMut(f64),
    ) -> Result<(), String> {
        if args.is_empty() {
            return Err("ffmpeg: пустой список аргументов".to_string());
        }
        let args = self.apply_ffmpeg_limits(args);

        let mut child = self
            .command()
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "не удалось запустить ffmpeg ({}): {e}",
                    self.ffmpeg.display()
                )
            })?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "ffmpeg не отдал поток ошибок".to_string())?;
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut buf);
            buf
        });

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ffmpeg не отдал поток прогресса".to_string())?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut last_emit: Option<Instant> = None;

        loop {
            if cancel_requested() {
                let _ = child.kill();
                let _ = child.wait();
                return Err("остановлено пользователем".to_string());
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => return Err(format!("ошибка чтения прогресса ffmpeg: {e}")),
            }
            if let Some(value) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = value.trim().parse::<f64>() {
                    if duration > 0.0
                        && last_emit.map_or(true, |t| t.elapsed() >= Duration::from_millis(150))
                    {
                        last_emit = Some(Instant::now());
                        let pct = (us / 1_000_000.0 / duration * 100.0).clamp(0.0, 99.0);
                        on_progress(pct);
                    }
                }
            }
        }

        let status = child
            .wait()
            .map_err(|e| format!("не удалось дождаться ffmpeg: {e}"))?;
        let err = stderr_reader.join().unwrap_or_default();
        if !status.success() {
            return Err(format!("ffmpeg завершился с ошибкой: {}", tail_text(&err)));
        }
        on_progress(100.0);
        Ok(())
    }
}

fn read_full_frame(reader: &mut BufReader<ChildStdout>, buf: &mut [u8]) -> Result<bool, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e) => return Err(format!("ошибка чтения кадров ffmpeg: {e}")),
        }
    }
    Ok(true)
}

fn bin_name(base: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{base}.exe")
    } else if cfg!(target_os = "android") {
        format!("lib{base}_exec.so")
    } else {
        base.to_string()
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_ffmpeg() -> Result<PathBuf, String> {
    let mut tried: Vec<PathBuf> = Vec::new();

    if let Some(raw) = env::var_os("VIRALCUT2_FFMPEG") {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "VIRALCUT2_FFMPEG указывает на несуществующий файл: {}",
            path.display()
        ));
    }

    let name = bin_name("ffmpeg");
    for candidate in candidates_for(&name, &mut tried) {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(found) = find_in_path(&name) {
        return Ok(found);
    }

    Err(format!(
        "ffmpeg не найден. Задайте VIRALCUT2_FFMPEG или положите бинарник в tools/bin.\nПроверены пути:\n{}",
        tried
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

fn find_ffprobe(ffmpeg: &Path) -> PathBuf {
    if let Some(raw) = env::var_os("VIRALCUT2_FFPROBE") {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return path;
        }
    }
    let name = bin_name("ffprobe");
    let sibling = ffmpeg.with_file_name(&name);
    if sibling.is_file() {
        return sibling;
    }
    let mut tried = Vec::new();
    for candidate in candidates_for(&name, &mut tried) {
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(found) = find_in_path(&name) {
        return found;
    }
    // Вернём соседний путь: ошибка запуска будет понятной и с именем файла.
    sibling
}

/// Кандидаты в порядке приоритета. `tried` пополняется для текста ошибки.
fn candidates_for(name: &str, tried: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p.clone());
            tried.push(p);
        }
    };

    #[cfg(target_os = "android")]
    if let Some(native_paths) = env::var_os("LD_LIBRARY_PATH") {
        for dir in env::split_paths(&native_paths) {
            push(dir.join(name));
        }
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Бандл: macOS .app/Contents/Resources, Windows рядом с .exe или в Resources/.
            push(dir.join("../Resources").join(name));
            push(dir.join("Resources").join(name));
            push(dir.join(name));

            // Dev-сборка: ../../tools/bin и app/src-tauri/resources от бинарника.
            for rel in [
                "../../tools/bin",
                "../../../tools/bin",
                "../../../../tools/bin",
            ] {
                push(dir.join(rel).join(name));
            }

            // Идём вверх по дереву и ищем resources/ и tools/bin/.
            let mut cur = Some(dir);
            for _ in 0..12 {
                if let Some(d) = cur {
                    push(d.join("app/src-tauri/resources").join(name));
                    push(d.join("resources").join(name));
                    push(d.join("tools/bin").join(name));
                    cur = d.parent();
                } else {
                    break;
                }
            }
        }
    }

    if let Ok(cwd) = env::current_dir() {
        push(cwd.join("app/src-tauri/resources").join(name));
        push(cwd.join("resources").join(name));
        push(cwd.join("tools/bin").join(name));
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

/// Общий помощник: файл существует и не пустой.
pub fn ensure_file(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("файл не найден: {}", path.display()));
    }
    match File::open(path) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("файл недоступен ({}): {e}", path.display())),
    }
}

#[cfg(test)]
/// Отмена идёт через глобальный флаг, поэтому тесты, запускающие ffmpeg,
/// не должны работать одновременно: иначе один тест гасит чужой рендер.
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// Реальная отмена: ffmpeg с `-re` идёт в темпе реального времени,
    /// через 400 мс просим остановку — процесс должен умереть, а не доделать клип.
    #[test]
    fn cancel_kills_running_ffmpeg() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(tc) = Toolchain::discover() else {
            return; // без ffmpeg проверять нечего
        };
        clear_cancel();
        let out = std::env::temp_dir().join(format!("vc-cancel-{}.mp4", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let args: Vec<String> = vec![
            "-re".into(),
            "-f".into(), "lavfi".into(),
            "-i".into(), "testsrc=size=1920x1080:rate=30:duration=60".into(),
            "-c:v".into(), "libx264".into(),
            "-preset".into(), "ultrafast".into(),
            "-progress".into(), "pipe:1".into(),
            "-nostats".into(),
            "-y".into(),
            out.to_string_lossy().into_owned(),
        ];
        let worker = std::thread::spawn({
            let tc = tc.clone();
            move || tc.run_with_progress(&args, 60.0, &mut |_| {})
        });
        std::thread::sleep(Duration::from_millis(400));
        request_cancel();
        let result = worker.join().expect("поток ffmpeg не упал");
        clear_cancel();
        let _ = std::fs::remove_file(&out);
        let err = result.expect_err("отменённый ffmpeg обязан вернуть ошибку");
        assert!(err.contains("остановлено"), "неожиданная ошибка: {err}");
    }

    #[test]
    fn apply_ffmpeg_limits_caps_filters_decoders_and_encoder() {
        let tc = Toolchain {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            limits: ResourceLimit::new(30).unwrap(),
        };
        let n = tc.limits.threads().to_string();
        let raw = vec![
            "-nostdin".to_string(),
            "-ss".to_string(),
            "10.0".to_string(),
            "-i".to_string(),
            "a.mp4".to_string(),
            "-stream_loop".to_string(),
            "-1".to_string(),
            "-i".to_string(),
            "b.mp4".to_string(),
            "-filter_complex".to_string(),
            "[0:v][1:v]vstack[v]".to_string(),
            "-c:v".to_string(),
            "h264_videotoolbox".to_string(),
            "out.mp4".to_string(),
        ];
        let capped = tc.apply_ffmpeg_limits(&raw);
        assert_eq!(&capped[0..4], ["-filter_threads", &n, "-filter_complex_threads", &n]);
        // Оба входа и выход получили -threads N: всего 3 вхождения "-threads"
        let thread_flags = capped.iter().filter(|s| s.as_str() == "-threads").count();
        assert_eq!(thread_flags, 3);
        assert_eq!(capped.last().unwrap(), "out.mp4");
    }
}
