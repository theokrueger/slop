use std::{collections::HashSet, time::Duration};

use futures_util::future::join_all;
use sysinfo::{Disks, System};
use tokio::{process::Command, sync::Semaphore};

use crate::config::{Service, StatusConfig};

#[derive(Debug, Clone, Default)]
pub struct SystemStatus {
    pub storage: Vec<StorageInfo>,
    pub ram: Option<RamInfo>,
    pub uptime: Option<u64>,
    pub services: Vec<ServiceStatus>,
}

#[derive(Debug, Clone)]
pub struct StorageInfo {
    pub mount: String,
    pub fs: String,
    pub total: u64,
    pub used: u64,
}

#[derive(Debug, Clone)]
pub struct RamInfo {
    pub used: u64,
    pub total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
}

#[derive(Debug, Clone)]
pub struct ServiceStatus {
    pub name: String,
    pub user: bool,
    pub state: String,
    pub sub_state: String,
    pub description: String,
    pub error: Option<String>,
}

impl ServiceStatus {
    fn new(service: &Service) -> Self {
        Self {
            name: service.name().to_owned(),
            user: service.user(),
            state: "unknown".into(),
            sub_state: String::new(),
            description: String::new(),
            error: None,
        }
    }
}

pub async fn collect(config: &StatusConfig) -> SystemStatus {
    let uptime = config.uptime.then(System::uptime);
    let ((storage, ram), services) = tokio::join!(
        collect_storage_and_ram(config.storage, config.ram),
        join_all(config.status.iter().map(service_status)),
    );
    SystemStatus {
        storage,
        ram,
        uptime,
        services,
    }
}

async fn collect_storage_and_ram(
    storage_enabled: bool,
    ram_enabled: bool,
) -> (Vec<StorageInfo>, Option<RamInfo>) {
    if !storage_enabled && !ram_enabled {
        return (Vec::new(), None);
    }

    // A slow mounted filesystem must not queue a new blocking probe for
    // every panel request. Running probes keep their permit even if the
    // request that started them is cancelled.
    static PROBE: Semaphore = Semaphore::const_new(1);
    let Ok(permit) = PROBE.try_acquire() else {
        return (Vec::new(), None);
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let storage = if storage_enabled {
            storage()
        } else {
            Vec::new()
        };
        let ram = ram_enabled.then(|| {
            let mut system = System::new();
            system.refresh_memory();
            RamInfo {
                used: system.used_memory(),
                total: system.total_memory(),
                swap_used: system.used_swap(),
                swap_total: system.total_swap(),
            }
        });
        (storage, ram)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "collecting storage and memory status");
        (Vec::new(), None)
    })
}

fn storage() -> Vec<StorageInfo> {
    let disks = Disks::new_with_refreshed_list();
    let mut seen = HashSet::new();
    let mut storage: Vec<_> = disks
        .list()
        .iter()
        .filter(|disk| disk.total_space() > 0)
        .filter(|disk| !is_virtual(disk.file_system().to_string_lossy().as_ref()))
        .filter(|disk| seen.insert(disk.mount_point().to_path_buf()))
        .map(|disk| {
            let total = disk.total_space();
            StorageInfo {
                mount: disk.mount_point().display().to_string(),
                fs: disk.file_system().to_string_lossy().into_owned(),
                total,
                used: total.saturating_sub(disk.available_space()),
            }
        })
        .collect();
    storage.sort_by(|a, b| a.mount.cmp(&b.mount));
    storage
}

fn is_virtual(fs: &str) -> bool {
    matches!(
        fs,
        "proc"
            | "sysfs"
            | "devtmpfs"
            | "devpts"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "securityfs"
            | "debugfs"
            | "tracefs"
            | "configfs"
            | "fusectl"
            | "mqueue"
            | "hugetlbfs"
            | "binfmt_misc"
            | "autofs"
            | "rpc_pipefs"
            | "nsfs"
            | "tmpfs"
    )
}

async fn service_status(service: &Service) -> ServiceStatus {
    let mut status = ServiceStatus::new(service);

    let mut command = Command::new("systemctl");
    if status.user {
        command.arg("--user");
    }
    command
        .args([
            "show",
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
            "-p",
            "SubState",
            "-p",
            "Description",
            "--",
        ])
        .arg(&status.name)
        .kill_on_drop(true);

    match tokio::time::timeout(Duration::from_secs(2), command.output()).await {
        Ok(Ok(output)) => {
            parse_show(&String::from_utf8_lossy(&output.stdout), &mut status);
            if !output.status.success() && status.error.is_none() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stderr = stderr.trim();
                status.error = Some(if stderr.is_empty() {
                    format!("systemctl exited with {}", output.status)
                } else {
                    stderr.to_owned()
                });
            }
        }
        Ok(Err(error)) => status.error = Some(error.to_string()),
        Err(_) => status.error = Some("systemctl timed out".into()),
    }

    status
}

fn parse_show(stdout: &str, status: &mut ServiceStatus) {
    let mut load_state = "";
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "LoadState" => load_state = value,
            "ActiveState" => status.state = if value.is_empty() { "unknown" } else { value }.into(),
            "SubState" => status.sub_state = value.into(),
            "Description" => status.description = value.into(),
            _ => {}
        }
    }

    if !matches!(load_state, "" | "loaded") {
        status.error = Some(format!("systemd load state: {load_state}"));
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    fn parsed_status(stdout: &str) -> ServiceStatus {
        let mut status = ServiceStatus::new(&Service::System("example.service".into()));
        parse_show(stdout, &mut status);
        status
    }

    #[test]
    fn parses_systemctl_output_in_any_order() {
        let status = parsed_status(
            "SubState=running\nActiveState=active\nDescription=My = service\nLoadState=loaded\n",
        );
        assert_eq!(status.state, "active");
        assert_eq!(status.sub_state, "running");
        assert_eq!(status.description, "My = service");
        assert!(status.error.is_none());
    }

    #[test]
    fn reports_missing_unit_as_load_error() {
        let status = parsed_status("LoadState=not-found\nActiveState=inactive\nSubState=dead\n");
        assert_eq!(status.state, "inactive");
        assert_eq!(status.sub_state, "dead");
        assert_eq!(
            status.error.as_deref(),
            Some("systemd load state: not-found")
        );
    }

    #[test]
    fn handles_empty_systemctl_output() {
        let status = parsed_status("");
        assert_eq!(status.state, "unknown");
        assert!(status.sub_state.is_empty());
        assert!(status.description.is_empty());
        assert!(status.error.is_none());
    }

    #[test]
    fn filters_virtual_filesystems() {
        assert!(is_virtual("proc"));
        assert!(is_virtual("tmpfs"));
        assert!(!is_virtual("ext4"));
        assert!(!is_virtual("btrfs"));
    }

    #[test]
    fn disabled_status_collects_nothing() {
        let config = StatusConfig {
            storage: false,
            ram: false,
            uptime: false,
            network: false,
            status: Vec::new(),
        };
        let status = collect(&config)
            .now_or_never()
            .expect("disabled collection should finish without a Tokio runtime");
        assert!(status.storage.is_empty());
        assert!(status.ram.is_none());
        assert!(status.uptime.is_none());
        assert!(status.services.is_empty());
    }

    #[tokio::test]
    async fn collects_ram_when_storage_is_disabled() {
        let config = StatusConfig {
            storage: false,
            ram: true,
            uptime: false,
            network: false,
            status: Vec::new(),
        };
        let status = collect(&config).await;
        assert!(status.storage.is_empty());
        assert!(status.ram.is_some());
    }
}
