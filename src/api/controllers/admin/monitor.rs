//! Admin resource monitor.
//!
//! Returns one point-in-time snapshot of what Keystone and its host are using:
//! process CPU/RSS/threads/file descriptors, host CPU/memory/load, disk usage of
//! the storage root, PostgreSQL size/connections and the application-side pool.
//!
//! The endpoint is deliberately cheap enough for a few-second poll from the
//! admin UI: process/host metrics come from one shared `sysinfo::System`, the
//! database query is the same one the sidebar uses, and the content counters
//! are simple indexed `COUNT`/`SUM` queries.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::Json;
use chrono::Utc;
use sysinfo::{Disks, ProcessRefreshKind, System};

use crate::api::controllers::health::database_stats;
use crate::api::extractors::AuthUser;
use crate::db::repos::{
    BucketRepository, GroupRepository, UserFileRepository, UserRepository,
};
use crate::dto::*;
use crate::error::{AppError, AppResult};
use crate::AppState;

/// Shared sampler so CPU usage is measured against the previous poll rather
/// than from a fresh `System` (which would always report 0%).
static MONITOR_SYSTEM: OnceLock<Mutex<System>> = OnceLock::new();

fn monitor_system() -> &'static Mutex<System> {
    MONITOR_SYSTEM.get_or_init(|| {
        let mut system = System::new();
        system.refresh_memory();
        system.refresh_cpu_usage();
        if let Ok(pid) = sysinfo::get_current_pid() {
            system.refresh_pids_specifics(
                &[pid],
                ProcessRefreshKind::new().with_memory().with_cpu(),
            );
        }
        Mutex::new(system)
    })
}

/// Prime the CPU samples at startup so the first monitor request is meaningful.
pub fn initialize_monitor_metrics() {
    let _ = monitor_system();
}

pub async fn get_monitor(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> AppResult<(HeaderMap, Json<MonitorSnapshotDto>)> {
    // Admin-only and session-only: API keys must not reach operational metrics.
    auth.require_ui_session()?;
    auth.require_admin()?;

    let pid = sysinfo::get_current_pid().map_err(|error| {
        AppError::Internal(format!("failed to read Keystone process id: {error}"))
    })?;
    let (app, host) = sample_system(pid)?;

    let storage_root = state
        .config
        .storage
        .local_paths
        .first()
        .cloned()
        .unwrap_or_default();
    let storage = storage_metrics(&storage_root);

    let database = match tokio::time::timeout(
        Duration::from_secs(2),
        database_stats(state.db.pool()),
    )
    .await
    {
        Ok(Ok(stats)) => Some(stats),
        Ok(Err(error)) => {
            tracing::warn!(%error, "failed to collect database statistics");
            None
        }
        Err(_) => {
            tracing::warn!("database statistics request timed out");
            None
        }
    };

    let pool = state.db.pool();
    let data = MonitorDataDto {
        users: UserRepository::count(pool).await.unwrap_or(0),
        buckets: BucketRepository::list(pool)
            .await
            .map(|b| b.len() as i64)
            .unwrap_or(0),
        groups: GroupRepository::list(pool)
            .await
            .map(|g| g.len() as i64)
            .unwrap_or(0),
        active_files: UserFileRepository::count_active(pool).await.unwrap_or(0),
        active_bytes: UserFileRepository::size_active(pool).await.unwrap_or(0),
    };

    let snapshot = MonitorSnapshotDto {
        version: env!("CARGO_PKG_VERSION").to_string(),
        collected_at: Utc::now(),
        app,
        host,
        storage,
        database,
        pool: MonitorPoolDto {
            size: pool.size(),
            idle: u32::try_from(pool.num_idle()).unwrap_or(u32::MAX),
        },
        data,
    };

    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    Ok((headers, Json(snapshot)))
}

/// Refresh the shared sampler and build both the process and host sections.
fn sample_system(pid: sysinfo::Pid) -> AppResult<(MonitorAppDto, MonitorHostDto)> {
    let mut system = monitor_system()
        .lock()
        .map_err(|_| AppError::Internal("system metrics lock poisoned".into()))?;

    system.refresh_memory();
    system.refresh_cpu_usage();
    system.refresh_pids_specifics(
        &[pid],
        ProcessRefreshKind::new().with_memory().with_cpu(),
    );

    let process = system
        .process(pid)
        .ok_or_else(|| AppError::Internal("Keystone app process not found".into()))?;

    let app = MonitorAppDto {
        pid: pid.as_u32(),
        cpu_usage_percent: round_percent(process.cpu_usage()),
        memory_used_bytes: process.memory(),
        virtual_memory_used_bytes: process.virtual_memory(),
        threads: linux_thread_count(),
        open_files: linux_open_files(),
        uptime_secs: process.run_time(),
    };

    let load = System::load_average();
    let host = MonitorHostDto {
        cpu_usage_percent: round_percent(system.global_cpu_info().cpu_usage()),
        cpu_cores: system.cpus().len(),
        memory_total_bytes: system.total_memory(),
        memory_used_bytes: system.used_memory(),
        swap_total_bytes: system.total_swap(),
        swap_used_bytes: system.used_swap(),
        load_one: round_load(load.one),
        load_five: round_load(load.five),
        load_fifteen: round_load(load.fifteen),
        uptime_secs: System::uptime(),
    };

    Ok((app, host))
}

/// Resolve `path` to the disk that backs it and report usage for that mount.
///
/// The longest matching mount point wins so a bind mount (e.g. the Docker data
/// volume) is preferred over its parent filesystem.
fn storage_metrics(path: &str) -> Option<MonitorStorageDto> {
    if path.is_empty() {
        return None;
    }
    let base = std::path::Path::new(path);
    let disks = Disks::new_with_refreshed_list();
    let disk = disks
        .list()
        .iter()
        .filter(|disk| base.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())?;

    let total = disk.total_space();
    let available = disk.available_space();
    Some(MonitorStorageDto {
        path: path.to_string(),
        filesystem: disk.file_system().to_string_lossy().into_owned(),
        mount_point: disk.mount_point().to_string_lossy().into_owned(),
        total_bytes: total,
        used_bytes: total.saturating_sub(available),
        available_bytes: available,
    })
}

fn round_percent(value: f32) -> f64 {
    (f64::from(value.max(0.0)) * 10.0).round() / 10.0
}

fn round_load(value: f64) -> f64 {
    if value.is_finite() {
        (value * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// Thread count from `/proc/self/status` (not exposed by sysinfo).
#[cfg(target_os = "linux")]
fn linux_thread_count() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("Threads:")
            .and_then(|value| value.trim().parse().ok())
    })
}

#[cfg(not(target_os = "linux"))]
fn linux_thread_count() -> Option<u64> {
    None
}

/// Open file descriptors, counted from `/proc/self/fd`.
#[cfg(target_os = "linux")]
fn linux_open_files() -> Option<u64> {
    std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|entries| entries.count() as u64)
}

#[cfg(not(target_os = "linux"))]
fn linux_open_files() -> Option<u64> {
    None
}
