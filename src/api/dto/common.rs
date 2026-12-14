use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct MessageResponse {
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ProcessMetricsDto {
    pub cpu_usage_percent: f64,
    pub memory_used_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct DatabaseStatsDto {
    pub size_bytes: u64,
    pub active_connections: u64,
    pub total_connections: u64,
    pub cache_hit_percent: f64,
}

#[derive(Debug, Serialize)]
pub struct SystemStatsDto {
    pub app: ProcessMetricsDto,
    pub database: Option<DatabaseStatsDto>,
}

/// Resource monitor: one snapshot of what the Keystone process and its host are
/// consuming. Every field is a point-in-time sample; the UI keeps the history.
#[derive(Debug, Serialize)]
pub struct MonitorSnapshotDto {
    pub version: String,
    pub collected_at: DateTime<Utc>,
    pub app: MonitorAppDto,
    pub host: MonitorHostDto,
    pub storage: Option<MonitorStorageDto>,
    pub database: Option<DatabaseStatsDto>,
    pub pool: MonitorPoolDto,
    pub data: MonitorDataDto,
}

/// Metrics for the Keystone process itself (`/proc/self` on Linux).
#[derive(Debug, Serialize)]
pub struct MonitorAppDto {
    pub pid: u32,
    /// Percent of a single CPU core, so a busy multi-threaded process can exceed 100.
    pub cpu_usage_percent: f64,
    pub memory_used_bytes: u64,
    pub virtual_memory_used_bytes: u64,
    pub threads: Option<u64>,
    pub open_files: Option<u64>,
    pub uptime_secs: u64,
}

/// Host-wide metrics (inside the container, so memory is the container's limit
/// when one is set; disk usage is the backing filesystem).
#[derive(Debug, Serialize)]
pub struct MonitorHostDto {
    pub cpu_usage_percent: f64,
    pub cpu_cores: usize,
    pub memory_total_bytes: u64,
    pub memory_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub load_one: f64,
    pub load_five: f64,
    pub load_fifteen: f64,
    pub uptime_secs: u64,
}

/// Disk usage for the configured storage root, resolved to its backing mount.
#[derive(Debug, Serialize)]
pub struct MonitorStorageDto {
    pub path: String,
    pub filesystem: String,
    pub mount_point: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

/// Application-side SQL connection pool counters.
#[derive(Debug, Serialize)]
pub struct MonitorPoolDto {
    pub size: u32,
    pub idle: u32,
}

/// Lightweight content counters, kept cheap enough to poll with the snapshot.
#[derive(Debug, Serialize)]
pub struct MonitorDataDto {
    pub users: i64,
    pub buckets: i64,
    pub groups: i64,
    pub active_files: i64,
    pub active_bytes: i64,
}
