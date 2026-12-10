//! ViralCut2 — файл или ссылка → моменты → вертикальные клипы
//! с субтитрами, всё локально.

mod analyze;
mod bench;
mod commands;
mod duration;
mod export;
mod facecrop;
mod ffmpeg;
mod media;
mod media_server;
mod platform;
mod resources;
mod selftest;
mod subs;
mod ytdlp;

use tauri::{Emitter, LogicalSize, Manager};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).col#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(err) = run_app() {
        eprintln!("ViralCut2 не запустился: {err}");
        std::process::exit(1);
    }
}
fn run_app() -> Result<(), String> {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        // Диагностический вход: VIRALCUT2_START="demo=1&view=editor" открывает
        // нужный экран — так снимаются скриншоты шести шагов без кликов.
        .setup(|app| {
            if let Ok(route) = std::env::var("VIRALCUT2_START") {
                let route = route.trim().trim_start_matches('?').to_string();
                if !route.is_empty() {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.eval(&format!(
                            "window.location.replace('/?{}')",
                            route.replace('\'', "")
                        ));
                    }
                }
            }
            /* Живой прогресс: ядро само пушит события, фронт не опрашивает job_status. */
            let job_handle = app.handle().clone();
            std::thread::spawn(move || {
                let mut last: Option<String> = None;
                let mut last_aux: Option<String> = None;
                loop {
                    let snap = commands::job_snapshot();
                    let encoded = snap.as_ref().and_then(|s| serde_json::to_string(s).ok());
                    if encoded != last {
                        if let Some(job) = snap {
                            let _ = job_handle.emit("job:update", job);
                        }
                        last = encoded;
                    }
                    let aux = commands::aux_status();
                    let aux_encoded = serde_json::to_string(&aux).ok();
                    if aux_encoded != last_aux {
                        let _ = job_handle.emit("aux:update", aux);
                        last_aux = aux_encoded;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
            });
            let stats_handle = app.handle().clone();
            std::thread::spawn(move || loop {
                let _ = stats_handle.emit("stats:update", crate::resources::stats());
                std::thread::sleep(std::time::Duration::from_secs(2));
            });
            /* Окно могли свернуть/закрыть в прошлой сессии: показываем и
               возвращаем нормальный размер, иначе macOS восстановит пустую полосу. */
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
            /* macOS восстанавливает старый кадр окна уже после setup:
               через полсекунды возвращаем нормальный размер принудительно. */
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(600));
                if let Some(window) = handle.get_webview_window("main") {
                    let outer = window.outer_size().unwrap_or_default();
                    if outer.height < 400 {
                        let _ = window.set_size(LogicalSize::new(1440_u32, 900_u32));
                    }
                    let _ = window.center();
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::pick_source,
            commands::pick_second,
            commands::pick_seconds,
            commands::pick_banner,
            bench::bench_encoders,
            commands::available_encoders,
            commands::start_analysis,
            commands::start_export,
            commands::cancel_job,
            commands::boot_info,
            commands::media_url,
            commands::subtitle_cues,
            commands::save_srt,
            commands::cached_transcript,
            commands::pick_srt,
            commands::job_status,
            commands::open_folder,
            commands::open_url,
            commands::pick_cookies,
            commands::pick_output_dir,
            commands::audio_waveform,
            commands::start_download,
            commands::start_transcribe,
            commands::system_stats,
            commands::set_resource_limit,
            commands::length_presets,
            commands::preview_frame,
            commands::probe_media,
            commands::path_exists,
            commands::builtin_library,
            commands::builtin_music,
            commands::pick_music,
            commands::cache_info,
            commands::clear_cache,
            commands::whisper_available,
            commands::preview_proxy,
            commands::prepare_preview,
            commands::aux_status,
            commands::analyze_face_crop,
            commands::qa_dump,
        ])
        .build(tauri::generate_context!())
        .map_err(|err| format!("ошибка запуска окна: {err}"))?
        .run(|app_handle, event| {
            /* Клик по иконке в Dock после закрытия окна — снова показываем его.
               Событие Reopen есть только в macOS-сборке Tauri. */
            #[cfg(target_os = "macos")]
            {
                if let tauri::RunEvent::Reopen { .. } = event {
                    if let Some(window) = app_handle.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (app_handle, event);
            }
        });
    Ok(())
}
