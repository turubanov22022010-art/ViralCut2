//! Лимит ресурсов и реальная нагрузка на машину.
//!
//! Ползунок 20–100 % превращается в число потоков ffmpeg/whisper (`-threads N`)
//! и в `nice` для внешних процессов. Нагрузку в шапке берём из `sysinfo`
//! (без внешних утилит и без парсинга `top`).

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const MIN_PERCENT: u32 = 20;
pub const MAX_PERCENT: u32 = 100;

/// Живой глобальный лимит из ползунка настроек — чтобы фоновые прокси предпросмотра,
/// волна звука и трекинг лица тоже подчинялись регулятору мощности.
static ACTIVE_LIMIT_PERCENT: AtomicU32 = AtomicU32::new(MAX_PERCENT);

pub fn set_active_percent(percent: u32) -> Result<ResourceLimit, String> {
    let limit = ResourceLimit::new(percent)?;
    ACTIVE_LIMIT_PERCENT.store(limit.percent, Ordering::Relaxed);
    Ok(limit)
}

pub fn active_limit() -> ResourceLimit {
    let raw = ACTIVE_LIMIT_PERCENT.load(Ordering::Relaxed).clamp(MIN_PERCENT, MAX_PERCENT);
    ResourceLimit { percent: raw }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimit {
    percent: u32,
}

impl Default for ResourceLimit {
    fn default() -> Self {
        Self {
            percent: MAX_PERCENT,
        }
    }
}

impl ResourceLimit {
    pub fn new(percent: u32) -> Result<Self, String> {
        if !(MIN_PERCENT..=MAX_PERCENT).contains(&percent) {
            return Err(format!(
                "лимит ресурсов должен быть от {MIN_PERCENT} до {MAX_PERCENT} %, получено {percent}"
            ));
        }
        Ok(Self { percent })
    }

    pub fn from_option(percent: Option<u32>) -> Result<Self, String> {
        match percent {
            Some(value) => Self::new(value),
            None => Ok(active_limit()),
        }
    }

    pub fn percent(self) -> u32 {
        self.percent
    }

    /// Сколько потоков отдать ffmpeg. Округляем вниз, чтобы не выйти за лимит;
    /// меньше одного не бывает.
    pub fn threads(self) -> usize {
        let total = cpu_count();
        let wanted = total * self.percent as usize / 100;
        wanted.clamp(1, total.max(1))
    }

    /// Приоритет `nice`: на 100 % не трогаем, на 20 % отдаём процессам 15.
    pub fn nice_level(self) -> u32 {
        let gap = (MAX_PERCENT - self.percent) as f64;
        ((gap / 80.0) * 15.0).round() as u32
    }

    /// Аргументы для ffmpeg. Пустой вектор на 100 %: не мешаем машине.
    pub fn thread_args(self) -> Vec<String> {
        if self.percent >= MAX_PERCENT {
            return Vec::new();
        }
        vec!["-threads".to_string(), self.threads().to_string()]
    }
}

pub fn cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4)
        .max(1)
}

fn nice_path() -> Option<PathBuf> {
    if cfg!(target_os = "windows") {
        return None;
    }
    for candidate in ["/usr/bin/nice", "/bin/nice"] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Готовая команда с понижением приоритета (`nice` на macOS/Linux, `BELOW_NORMAL`/`IDLE` на Windows)
/// и жёстким лимитом пулов потоков (`OMP/MKL/OPENBLAS/VECLIB/ORT`), если ползунок ниже 100 %.
pub fn command(program: &Path, limit: ResourceLimit) -> Command {
    #[cfg(target_os = "android")]
    let mut cmd = {
        // Android mounts app-native libraries from a no-exec directory. Run the
        // packaged PIE binary through the system linker instead of execve().
        let mut command = Command::new("/system/bin/linker64");
        command.arg(program);
        if let Some(parent) = program.parent() {
            let mut paths = vec![parent.to_path_buf()];
            if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                command.env("LD_LIBRARY_PATH", joined);
            }
        }
        command
    };

    #[cfg(not(target_os = "android"))]
    let mut cmd = if let (Some(nice), level) = (nice_path(), limit.nice_level()) {
        if level > 0 {
            let mut c = Command::new(nice);
            c.arg("-n").arg(level.to_string()).arg(program);
            c
        } else {
            Command::new(program)
        }
    } else {
        Command::new(program)
    };

    if limit.percent() < MAX_PERCENT {
        let threads = limit.threads().to_string();
        for env_name in [
            "OMP_NUM_THREADS",
            "MKL_NUM_THREADS",
            "OPENBLAS_NUM_THREADS",
            "VECLIB_MAXIMUM_THREADS",
            "RAYON_NUM_THREADS",
            "ORT_INTRA_OP_NUM_THREADS",
        ] {
            cmd.env(env_name, &threads);
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let priority = if limit.percent() >= MAX_PERCENT {
            0
        } else if limit.percent() <= 40 {
            0x0000_0040
        } else {
            0x0000_4000
        };
        cmd.creation_flags(CREATE_NO_WINDOW | priority);
    }
    cmd
}

#[derive(Debug, Clone, Copy, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SystemStats {
    /// Загрузка всех ядер, 0–100.
    pub cpu_percent: f64,
    pub ram_percent: f64,
    pub ram_used_mb: u64,
    pub ram_total_mb: u64,
    pub cpu_count: usize,
    /// Свободно на системном диске, ГБ.
    pub disk_free_gb: f64,
    /// Объём системного диска, ГБ — чтобы полоска «Свободно» имела смысл.
    pub disk_total_gb: f64,
    /// Загрузка GPU: macOS — из `ioreg` (`Device Utilization %`); на Windows
    /// и Linux ядро пока не измеряет, там честный None.
    pub gpu_percent: Option<f64>,
}

static STATS: OnceLock<Mutex<SystemStats>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();

fn slot() -> &'static Mutex<SystemStats> {
    STATS.get_or_init(|| Mutex::new(SystemStats::default()))
}

/// Последний снимок нагрузки. Первый вызов запускает фоновый сэмплер.
pub fn stats() -> SystemStats {
    start_sampler();
    slot()
        .lock()
        .map(|value| *value)
        .unwrap_or_default()
}

fn start_sampler() {
    STARTED.get_or_init(|| {
        // Число ядер нужно сразу, не дожидаясь первого замера.
        if let Ok(mut value) = slot().lock() {
            value.cpu_count = cpu_count();
        }
        let spawn = std::thread::Builder::new()
            .name("viralcut2-sysstats".to_string())
            .spawn(sample_loop);
        if spawn.is_err() {
            // Не смогли — шапка покажет нули, работа программы не страдает.
            if let Ok(mut value) = slot().lock() {
                value.cpu_count = cpu_count();
            }
        }
    });
}

fn sample_loop() {
    let mut system = sysinfo::System::new();
    loop {
        system.refresh_cpu_usage();
        system.refresh_memory();
        let total = system.total_memory();
        let used = system.used_memory();
        let (disk_free_gb, disk_total_gb) = disk_space();
        let snapshot = SystemStats {
            cpu_percent: round(system.global_cpu_usage() as f64, 1),
            ram_percent: if total > 0 {
                round(used as f64 / total as f64 * 100.0, 1)
            } else {
                0.0
            },
            ram_used_mb: used / (1024 * 1024),
            ram_total_mb: total / (1024 * 1024),
            cpu_count: cpu_count(),
            disk_free_gb,
            disk_total_gb,
            gpu_percent: gpu_sample(),
        };
        if let Ok(mut value) = slot().lock() {
            *value = snapshot;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Первый замер решает, есть ли датчик вообще: если ОС его не отдаёт,
/// больше не запускаем `ioreg` каждые 2 секунды.
static GPU_ENABLED: OnceLock<bool> = OnceLock::new();

fn gpu_sample() -> Option<f64> {
    if !*GPU_ENABLED.get_or_init(|| gpu_percent().is_some()) {
        return None;
    }
    gpu_percent()
}

#[cfg(target_os = "macos")]
fn gpu_percent() -> Option<f64> {
    let output = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-r", "-d", "1", "-c", "IOAccelerator", "-w0"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_gpu_utilization(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(not(target_os = "macos"))]
fn gpu_percent() -> Option<f64> {
    // Windows/Linux: достоверного источника без прав администратора нет —
    // лучше прочерк, чем выдуманное число.
    None
}

/// Достаёт `"Device Utilization %"=36` из вывода `ioreg`; берёт максимум
/// по устройствам, при отсутствии — `"Renderer Utilization %"`.
fn parse_gpu_utilization(raw: &str) -> Option<f64> {
    let mut best: Option<f64> = None;
    for key in ["\"Device Utilization %\"", "\"Renderer Utilization %\""] {
        for (index, _) in raw.match_indices(key) {
            let tail = &raw[index + key.len()..];
            let tail = tail.trim_start_matches(|c: char| c == '=' || c == ' ' || c == '"');
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(value) = digits.parse::<f64>() {
                if value.is_finite() && (0.0..=100.0).contains(&value) {
                    best = Some(best.map_or(value, |current: f64| current.max(value)));
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best.map(|value| round(value, 1))
}

fn disk_space() -> (f64, f64) {
    use sysinfo::Disks;
    let disks = Disks::new_with_refreshed_list();
    // На macOS корень — `/`, на Windows — системный диск (`SystemDrive`).
    // Раньше поиск только по `/` давал на Windows 0/0.
    let preferred = if cfg!(windows) {
        std::env::var("SystemDrive")
            .ok()
            .map(|drive| PathBuf::from(format!("{drive}\\")))
    } else {
        Some(PathBuf::from("/"))
    };
    let disk = preferred
        .as_deref()
        .and_then(|mount| disks.iter().find(|d| d.mount_point() == mount))
        .or_else(|| disks.iter().max_by_key(|d| d.total_space()));
    disk.map(|d| {
        (
            round(d.available_space() as f64 / 1_073_741_824.0, 1),
            round(d.total_space() as f64 / 1_073_741_824.0, 1),
        )
    })
    .unwrap_or((0.0, 0.0))
}

fn round(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn rejects_out_of_range() {
        assert!(ResourceLimit::new(10).is_err());
        assert!(ResourceLimit::new(101).is_err());
        assert!(ResourceLimit::new(20).is_ok());
        assert!(ResourceLimit::new(100).is_ok());
        assert_eq!(ResourceLimit::from_option(None).unwrap().percent(), 100);
    }

    #[test]
    fn threads_and_nice_follow_percent() {
        let cores = cpu_count();
        let full = ResourceLimit::new(100).unwrap();
        assert_eq!(full.threads(), cores);
        assert_eq!(full.nice_level(), 0);
        assert!(full.thread_args().is_empty());

        let half = ResourceLimit::new(56).unwrap();
        assert_eq!(half.threads(), (cores * 56 / 100).clamp(1, cores));
        assert!(half.thread_args().contains(&"-threads".to_string()));

        let low = ResourceLimit::new(20).unwrap();
        assert_eq!(low.threads(), (cores * 20 / 100).clamp(1, cores));
        assert_eq!(low.nice_level(), 15);
        assert_eq!(low.thread_args(), vec!["-threads".to_string(), "1".to_string()]);
    }

    #[test]
    fn stats_report_machine() {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let snapshot = stats();
            if snapshot.ram_total_mb > 0 {
                assert!(snapshot.cpu_count >= 1);
                assert!(snapshot.ram_percent <= 100.0);
                assert!(snapshot.cpu_percent <= 100.0 + 0.1);
                assert!(snapshot.disk_total_gb >= snapshot.disk_free_gb);
                return;
            }
            if Instant::now() > deadline {
                panic!("sysinfo не отдал объём памяти");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn parses_gpu_utilization_from_ioreg() {
        let sample = r#"+-o AGXAcceleratorG13  <class AGXAcceleratorG13>
        {
          "PerformanceStatistics" = {"Tiler Utilization %"=41,"Renderer Utilization %"=34,"Device Utilization %"=36}
        }"#;
        assert_eq!(parse_gpu_utilization(sample), Some(36.0));
        // Несколько GPU — берём самый нагруженный.
        let two = r#""Device Utilization %"=12 "Device Utilization %"=58"#;
        assert_eq!(parse_gpu_utilization(two), Some(58.0));
        // Только Renderer — используем его как запасной вариант.
        assert_eq!(parse_gpu_utilization(r#""Renderer Utilization %"=7"#), Some(7.0));
        assert_eq!(parse_gpu_utilization("нет данных"), None);
        assert_eq!(parse_gpu_utilization(r#""Device Utilization %"=x"#), None);
    }
}
