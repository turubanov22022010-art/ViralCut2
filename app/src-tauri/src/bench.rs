use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::ffmpeg::Toolchain;

/// Результат быстрого замера: один и тот же тестовый кадр кодируется
/// аппаратным и программным путём. Нужен для выбора «Авто» и для экрана
/// «Производительность»: цифра должна быть снята на этой машине, а не
/// взята из документации.
#[derive(Serialize, Clone)]
pub struct BenchResult {
    pub cpu_ms: u64,
    pub gpu_ms: u64,
    pub ratio: f64,
    pub cpu_encoder: String,
    pub gpu_encoder: String,
}

fn list_encoders(ffmpeg: &PathBuf) -> Result<String, String> {
    let output = crate::resources::command(ffmpeg, crate::resources::ResourceLimit::default())
        .args(["-hide_banner", "-encoders"])
        .output()
        .map_err(|e| format!("ffmpeg не запустился: {e}"))?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn pick(available: &str, candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .find(|name| available.contains(&format!(" {name} ")))
        .map(|name| name.to_string())
}

enum Input {
    Test,
    File(PathBuf, f64),
}

fn encode_once(ffmpeg: &PathBuf, encoder: &str, out: &PathBuf, input: &Input) -> Result<u64, String> {
    let start = Instant::now();
    let is_vulkan = encoder == "h264_vulkan";
    let mut cmd = crate::resources::command(ffmpeg, crate::resources::ResourceLimit::default());
    cmd.args(["-y", "-v", "error"]);
    if is_vulkan {
        cmd.args(["-init_hw_device", "vulkan=vk:0", "-filter_hw_device", "vk"]);
    }
    match input {
        Input::Test => {
            cmd.args(["-f", "lavfi", "-i", "testsrc2=size=1080x1920:rate=30"]);
        }
        Input::File(path, at) => {
            cmd.args(["-ss", &format!("{at:.2}"), "-i"]).arg(path);
        }
    }
    if is_vulkan {
        cmd.args(["-vf", "format=nv12,hwupload"]);
    }
    cmd.args(["-t", "5", "-c:v", encoder, "-b:v", "8M", "-an"]).arg(out);
    let status = cmd
        .status()
        .map_err(|e| format!("ffmpeg не запустился: {e}"))?;
    if !status.success() {
        return Err(format!("энкодер {encoder} завершился с ошибкой"));
    }
    Ok(start.elapsed().as_millis() as u64)
}

/// Быстрый тест: 5 секунд 1080×1920 на CPU и на GPU. Если передан реальный
/// файл проекта, кодируем кусок из него — на настоящем материале разница
/// честнее, чем на синтетическом кадре.
#[tauri::command]
pub async fn bench_encoders(path: Option<String>, start: Option<f64>) -> Result<BenchResult, String> {
    tauri::async_runtime::spawn_blocking(move || bench_blocking(path, start.unwrap_or(0.0)))
        .await
        .map_err(|e| format!("тест упал: {e}"))?
}

fn bench_blocking(path: Option<String>, start_at: f64) -> Result<BenchResult, String> {
    let input = match path {
        Some(ref p) if std::path::Path::new(p).is_file() => Input::File(PathBuf::from(p), start_at.max(0.0)),
        _ => Input::Test,
    };
    let tc = Toolchain::discover()?;
    let available = list_encoders(&tc.ffmpeg)?;

    let gpu = [
        "h264_videotoolbox",
        "h264_nvenc",
        "h264_amf",
        "h264_qsv",
        "h264_vulkan",
        "h264_mf",
    ]
    .iter()
    .find(|&&name| {
        available.contains(&format!(" {name} "))
            && crate::export::smoke_test_encoder(&tc.ffmpeg, name)
    })
    .map(|&name| name.to_string())
    .ok_or_else(|| "на этой машине нет аппаратного H.264-энкодера".to_string())?;
    let cpu = pick(&available, &["libx264", "libopenh264"])
        .ok_or_else(|| "в сборке ffmpeg нет программного H.264-энкодера".to_string())?;

    let dir = std::env::temp_dir();
    let cpu_out = dir.join("viralcut2-bench-cpu.mp4");
    let gpu_out = dir.join("viralcut2-bench-gpu.mp4");

    // Разогрев: первый запуск включает контекст кодера.
    let _ = encode_once(&tc.ffmpeg, &gpu, &gpu_out, &input);
    let cpu_ms = encode_once(&tc.ffmpeg, &cpu, &cpu_out, &input)?;
    let gpu_ms = encode_once(&tc.ffmpeg, &gpu, &gpu_out, &input)?;

    let _ = std::fs::remove_file(&cpu_out);
    let _ = std::fs::remove_file(&gpu_out);

    let ratio = if gpu_ms == 0 {
        0.0
    } else {
        (cpu_ms as f64 / gpu_ms as f64 * 10.0).round() / 10.0
    };

    Ok(BenchResult {
        cpu_ms,
        gpu_ms,
        ratio,
        cpu_encoder: cpu,
        gpu_encoder: gpu,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_real_file_smoke() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../refs/video/influencer-9x16.mp4");
        if !path.is_file() {
            eprintln!("нет тестового файла, пропускаю");
            return;
        }
        let result = bench_blocking(Some(path.to_string_lossy().into_owned()), 5.0)
            .expect("замер проходит");
        assert!(result.cpu_ms > 0 && result.gpu_ms > 0);
        println!(
            "cpu {} мс ({}), gpu {} мс ({}), ускорение {}×",
            result.cpu_ms, result.cpu_encoder, result.gpu_ms, result.gpu_encoder, result.ratio
        );
    }
}
