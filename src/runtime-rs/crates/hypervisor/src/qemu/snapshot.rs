// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use kata_types::config::hypervisor::VmTemplateInfo;

use super::inner::QemuInner;

pub const VM_STATE_FILE: &str = "vm-state.qemu";
pub(super) const SNAPSHOT_SAVE_TIMEOUT: Duration = Duration::from_secs(300);
const SNAPSHOT_LOAD_TIMEOUT: Duration = Duration::from_secs(300);
pub(super) const MIGRATION_POLL_INTERVAL: Duration = Duration::from_millis(20);

impl QemuInner {
    pub(crate) fn arm_vm_snapshot(&mut self, device_path: &str) {
        self.config.vm_template = VmTemplateInfo {
            boot_to_be_template: false,
            boot_from_template: true,
            memory_path: String::new(),
            device_state_path: device_path.to_string(),
            full_snapshot: true,
        };
        self.defer_snapshot_load = true;
    }

    pub(crate) async fn load_vm_snapshot(&mut self) -> Result<()> {
        self.defer_snapshot_load = false;
        let state_path = self.config.vm_template.device_state_path.clone();

        let qmp = self
            .qmp
            .as_mut()
            .context("failed to get QMP connection to load VM snapshot")?;

        qmp.set_mapped_ram_capability()
            .context("failed to set mapped-ram capability")?;
        qmp.execute_migration_incoming(&format!("file:{}", state_path))
            .context("failed to execute migration incoming")?;

        let deadline = std::time::Instant::now() + SNAPSHOT_LOAD_TIMEOUT;
        while qmp
            .query_status()
            .context("query status during incoming migration")?
            == "inmigrate"
        {
            if std::time::Instant::now() > deadline {
                return Err(anyhow!(
                    "timed out loading the VM snapshot from {}",
                    state_path
                ));
            }
            tokio::time::sleep(MIGRATION_POLL_INTERVAL).await;
        }

        info!(sl!(), "migration complete");
        self.resume_vm().context("resume vm after snapshot load")
    }

    pub(crate) async fn checkpoint_vm(&mut self, path: &str) -> Result<()> {
        let dir = std::path::Path::new(path);
        std::fs::create_dir_all(dir).context("create checkpoint dir")?;
        let state_path = dir.join(VM_STATE_FILE);

        self.config.vm_template.full_snapshot = true;
        self.config.vm_template.boot_from_template = false;
        self.config.vm_template.device_state_path = state_path.to_string_lossy().into_owned();

        self.pause_vm().context("pause vm for checkpoint")?;
        let result = self.save_vm().await.context("save vm state");
        self.resume_vm().context("resume vm after checkpoint")?;

        result
    }
}
