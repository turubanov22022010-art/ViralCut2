//! Метаданные файла через ffprobe.

use crate::ffmpeg::Toolchain;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub path: String,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_audio: bool,
    pub size_bytes: u64,
    pub video_codec: String,
    pub audio_codec: Option<String>,
    pub pix_fmt: Option<String>,
}

/// Читает длительность, размер кадра, наличие звука и fps.
pub fn probe(tc: &Toolchain, path: &Path) -> Result<MediaInfo, String> {
    crate::ffmpeg::ensure_file(path)?;

    let output = crate::resources::command(&tc.ffprobe, tc.limits)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("не удалось запустить ffprobe ({}): {e}", tc.ffprobe.display()))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe не прочитал файл {}: {}",
            path.display(),
            err.trim()
        ));
    }

    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("ffprobe вернул некорректный JSON: {e}"))?;

    let streams = json
        .get("streams")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "ffprobe не вернул список потоков".to_string())?;

    let video = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"))
        .ok_or_else(|| "в файле нет видеодорожки".to_string())?;

    let audio = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"));

    let format = json.get("format");
    let duration = format
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<f64>().ok())
        .or_else(|| stream_number(video, "duration"))
        .unwrap_or(0.0);
    if !duration.is_finite() || duration <= 0.0 {
        return Err("не удалось определить длительность файла".to_string());
    }

    let mut width = stream_u32(video, "width").unwrap_or(0);
    let mut height = stream_u32(video, "height").unwrap_or(0);
    if width == 0 || height == 0 {
        return Err("ffprobe не вернул размер кадра".to_string());
    }

    // Телефонные ролики могут иметь поворот в метаданных: ffmpeg вращает кадр
    // автоматически, поэтому для интерфейса показываем уже повёрнутый размер.
    if rotation(video).rem_euclid(180.0) == 90.0 {
        std::mem::swap(&mut width, &mut height);
    }

    let fps = video
        .get("avg_frame_rate")
        .and_then(|v| v.as_str())
        .and_then(parse_rate)
        .or_else(|| {
            video
                .get("r_frame_rate")
                .and_then(|v| v.as_str())
                .and_then(parse_rate)
        })
        .unwrap_or(0.0);

    let size_bytes = format
        .and_then(|f| f.get("size"))
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    Ok(MediaInfo {
        path: path.to_string_lossy().into_owned(),
        duration,
        width,
        height,
        fps,
        has_audio: audio.is_some(),
        size_bytes,
        video_codec: video
            .get("codec_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        pix_fmt: video
            .get("pix_fmt")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        audio_codec: audio
            .and_then(|a| a.get("codec_name"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

fn stream_u32(stream: &serde_json::Value, key: &str) -> Option<u32> {
    stream.get(key).and_then(|v| v.as_u64()).map(|v| v as u32)
}

fn stream_number(stream: &serde_json::Value, key: &str) -> Option<f64> {
    stream
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<f64>().ok())
}

fn rotation(stream: &serde_json::Value) -> f64 {
    if let Some(list) = stream.get("side_data_list").and_then(|v| v.as_array()) {
        for item in list {
            if let Some(rot) = item.get("rotation").and_then(|v| v.as_f64()) {
                return rot;
            }
        }
    }
    stream
        .get("tags")
        .and_then(|t| t.get("rotate"))
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0)
}

fn parse_rate(raw: &str) -> Option<f64> {
    let (num, den) = raw.split_once('/')?;
    let num: f64 = num.parse().ok()?;
    let den: f64 = den.parse().ok()?;
    if den <= 0.0 || num <= 0.0 {
        return None;
    }
    Some(num / den)
}
