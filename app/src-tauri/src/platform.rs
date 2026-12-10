//! Платформенные действия: открыть папку или URL в системном приложении.

use std::path::Path;
use std::process::Command;

#[cfg(not(target_os = "android"))]
pub fn open_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("папка не найдена: {}", path.display()));
    }
    let mut command = opener();
    command.arg(path);
    let status = command
        .status()
        .map_err(|e| format!("не удалось открыть папку {}: {e}", path.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("система не открыла папку {}", path.display()))
    }
}

/// Android не открывает произвольные локальные каталоги через стандартный
/// desktop-opener. Экспорт остаётся в приложении; UI получает понятную ошибку.
#[cfg(target_os = "android")]
pub fn open_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("папка не найдена: {}", path.display()));
    }
    Err("Открытие папки системным файловым менеджером пока не поддерживается на Android".to_string())
}

/// Android не предоставляет xdg-open. Для URL запускаем системный Activity
/// через Activity Manager; это не требует root и передаёт управление браузеру.
#[cfg(target_os = "android")]
pub fn open_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("разрешены только http/https ссылки".to_string());
    }
    let status = Command::new("/system/bin/am")
        .args(["start", "-a", "android.intent.action.VIEW", "-d", trimmed])
        .status()
        .map_err(|e| format!("не удалось открыть ссылку {trimmed}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Android не смог открыть ссылку {trimmed}"))
    }
}

#[cfg(not(target_os = "android"))]
pub fn open_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("разрешены только http/https ссылки".to_string());
    }
    #[cfg(target_os = "windows")]
    let status = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", trimmed]);
        cmd.creation_flags(0x0800_0000);
        cmd.status()
            .map_err(|e| format!("не удалось открыть ссылку {trimmed}: {e}"))?
    };

    #[cfg(not(target_os = "windows"))]
    let status = {
        let mut command = opener();
        command.arg(trimmed);
        command
            .status()
            .map_err(|e| format!("не удалось открыть ссылку {trimmed}: {e}"))?
    };

    if status.success() {
        Ok(())
    } else {
        Err(format!("система не открыла ссылку {trimmed}"))
    }
}

#[cfg(target_os = "macos")]
fn opener() -> Command {
    Command::new("open")
}

#[cfg(target_os = "windows")]
fn opener() -> Command {
    Command::new("explorer")
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
fn opener() -> Command {
    Command::new("xdg-open")
}
