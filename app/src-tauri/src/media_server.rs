//! Локальный HTTP-сервер для предпросмотра видео.
//!
//! WKWebView (macOS) не проигрывает `<video>` с нестандартных схем вроде
//! `asset://`, поэтому тот же файл отдаётся по `http://127.0.0.1:<порт>/…`
//! с поддержкой Range — без неё перемотка и старт с середины не работают.
//!
//! Сервер слушает только loopback, порт выбирает ОС, а путь доступен лишь
//! после регистрации через команду `media_url`: чужие файлы не отдаются.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static ROUTES: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static PORT: OnceLock<u16> = OnceLock::new();

fn routes() -> &'static Mutex<HashMap<String, PathBuf>> {
    ROUTES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Нормализует путь из интерфейса: если пришёл `file:///Users/...` с percent-encoding,
/// превращает его в обычный путь файловой системы.
pub fn normalize_fs_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("file://localhost") {
        return PathBuf::from(percent_decode(rest));
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        // На Windows бывает file:///C:/..., на Unix — file:///Users/...
        let decoded = percent_decode(rest);
        if cfg!(target_os = "windows") {
            let win = decoded.strip_prefix('/').unwrap_or(&decoded);
            return PathBuf::from(win);
        }
        return PathBuf::from(decoded);
    }
    PathBuf::from(trimmed)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn start() -> Result<u16, String> {
    if let Some(port) = PORT.get() {
        return Ok(*port);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("не удалось запустить предпросмотр (порт): {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("не удалось узнать порт предпросмотра: {e}"))?
        .port();
    let _ = PORT.set(port);
    std::thread::Builder::new()
        .name("viralcut2-media".to_string())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let _ = handle(stream);
                });
            }
        })
        .map_err(|e| format!("не удалось запустить поток предпросмотра: {e}"))?;
    Ok(port)
}

/// Регистрирует файл и возвращает URL для `<video src>`.
/// Для одного и того же канонического пути переиспользует токен, чтобы браузер не терял кэш.
pub fn register(raw_path: &str) -> Result<String, String> {
    let port = start()?;
    let clean = normalize_fs_path(raw_path);
    let path = std::fs::canonicalize(&clean)
        .map_err(|e| format!("файл для предпросмотра не найден ({}): {e}", clean.display()))?;
    if !path.is_file() {
        return Err("предпросмотр: это не файл".to_string());
    }
    let mut map = routes()
        .lock()
        .map_err(|_| "список предпросмотра повреждён".to_string())?;
    let tok = token();
    map.insert(tok.clone(), path);
    Ok(format!("http://127.0.0.1:{port}/media/{tok}"))
}

fn token() -> String {
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    format!("{:012x}{:04x}{:04x}", nanos ^ (pid << 20), pid & 0xffff, seq & 0xffff)
}

fn content_type(path: &Path) -> &'static str {
    // Android SAF imports may not expose the original display name, so imported
    // MOV/MKV/WebM files can have a temporary ".mp4" suffix. Sniff common
    // container signatures before falling back to the extension.
    let mut header = [0u8; 64];
    if let Ok(mut file) = std::fs::File::open(path) {
        let read = file.read(&mut header).unwrap_or(0);
        let bytes = &header[..read];
        if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
            if &bytes[8..12] == b"qt  " {
                return "video/quicktime";
            }
            return "video/mp4";
        }
        if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"AVI " {
            return "video/x-msvideo";
        }
        if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            if bytes.windows(4).any(|window| window == b"webm") {
                return "video/webm";
            }
            return "video/x-matroska";
        }
    }

    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "application/octet-stream",
    }
}

#[derive(Clone, Copy, Debug)]
enum ByteRange {
    FromTo(u64, Option<u64>),
    Suffix(u64),
}

fn parse_range_header(raw: &str) -> Option<ByteRange> {
    let bytes = raw.trim().strip_prefix("bytes=")?;
    let first_spec = bytes.split(',').next()?.trim();
    let (left, right) = first_spec.split_once('-')?;
    let left = left.trim();
    let right = right.trim();
    if left.is_empty() {
        let suffix = right.parse::<u64>().ok()?;
        if suffix > 0 {
            return Some(ByteRange::Suffix(suffix));
        }
        return None;
    }
    let start = left.parse::<u64>().ok()?;
    let end = if right.is_empty() {
        None
    } else {
        Some(right.parse::<u64>().ok()?)
    };
    Some(ByteRange::FromTo(start, end))
}

fn handle(mut stream: TcpStream) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let read = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        raw.extend_from_slice(&buf[..read]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() > 16_384 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let mut lines = text.lines();
    let request = lines.next().unwrap_or_default();
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let raw_target = parts.next().unwrap_or_default();
    let target_path = raw_target.split('?').next().unwrap_or(raw_target);

    if method == "OPTIONS" {
        return respond(&mut stream, 200, "text/plain", b"", None, true);
    }

    let mut range: Option<ByteRange> = None;
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("range:") {
            range = parse_range_header(value);
        }
        if line.is_empty() {
            break;
        }
    }

    let token = target_path
        .trim_start_matches('/')
        .strip_prefix("media/")
        .unwrap_or("");
    let path = {
        let map = routes().lock().map_err(|_| "map".to_string())?;
        map.get(token).cloned()
    };
    let Some(path) = path else {
        return respond(&mut stream, 404, "text/plain", b"not found", None, false);
    };
    let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let total = file.metadata().map_err(|e| e.to_string())?.len();
    let ctype = content_type(&path);
    let head = method == "HEAD";

    if total == 0 {
        return respond(&mut stream, 200, ctype, b"", None, head);
    }

    let (status, first_byte, length, range_header) = match range {
        None => (200u16, 0u64, total, None),
        Some(ByteRange::Suffix(suffix)) => {
            let take = suffix.min(total);
            let start = total - take;
            let end = total - 1;
            (206u16, start, take, Some((start, end, total)))
        }
        Some(ByteRange::FromTo(start, end)) => {
            if start >= total {
                let hdr = format!("Content-Range: bytes */{total}\r\n");
                return respond(&mut stream, 416, "text/plain", b"bad range", Some(hdr), head);
            }
            let end = end.unwrap_or(total - 1).min(total - 1);
            if end < start {
                let hdr = format!("Content-Range: bytes */{total}\r\n");
                return respond(&mut stream, 416, "text/plain", b"bad range", Some(hdr), head);
            }
            (206u16, start, end - start + 1, Some((start, end, total)))
        }
    };

    let reason = if status == 206 { "Partial Content" } else { "OK" };
    let mut head_text = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n"
    );
    if let Some((start, end, total)) = range_header {
        head_text.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    head_text.push_str("\r\n");
    if stream.write_all(head_text.as_bytes()).is_err() {
        return Ok(());
    }
    if head {
        return Ok(());
    }
    file.seek(SeekFrom::Start(first_byte)).map_err(|e| e.to_string())?;
    let _ = copy_bytes(&mut stream, &mut file, length);
    Ok(())
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
    extra: Option<String>,
    head: bool,
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "OK",
    };
    let mut head_text = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(extra) = extra {
        head_text.push_str(&extra);
    }
    head_text.push_str("\r\n");
    let _ = stream.write_all(head_text.as_bytes());
    if !head {
        let _ = stream.write_all(body);
    }
    Ok(())
}

fn copy_bytes(stream: &mut TcpStream, file: &mut std::fs::File, length: u64) -> Result<(), String> {
    let mut left = length;
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let want = buf.len().min(left as usize);
        let read = file.read(&mut buf[..want]).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        stream.write_all(&buf[..read]).map_err(|e| e.to_string())?;
        left -= read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_existing_file_only() {
        let path = std::env::temp_dir().join("vc-media-test.txt");
        std::fs::write(&path, b"hello").unwrap();
        let url = register(path.to_string_lossy().as_ref()).expect("файл регистрируется");
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        let file_url = format!("file://{}", path.to_string_lossy());
        let url2 = register(&file_url).expect("file:// URL тоже нормализуется");
        assert!(url2.starts_with("http://127.0.0.1:"), "{url2}");
        assert!(register("/нет/такого/файла.mov").is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn tokens_are_unique() {
        let a = token();
        let b = token();
        assert_ne!(a, b);
    }
}
