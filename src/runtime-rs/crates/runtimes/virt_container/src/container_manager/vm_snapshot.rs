// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{Context, Result};
use common::types::{ContainerConfig, ProcessExitStatus, ProcessStateInfo, ProcessStatus, PID};
use oci_spec::runtime as oci;

use super::{Container, VirtContainerManager};

const SIGKILL_EXIT_CODE: i32 = 137;

impl Container {
    pub(super) async fn load_deferred_vm_snapshot(&self) -> Result<()> {
        let Some(hypervisor) = self.resource_manager.take_pending_load().await else {
            return Ok(());
        };

        info!(sl!(), "loading deferred VM snapshot after rootfs attach");
        hypervisor
            .load_vm_snapshot()
            .await
            .context("load vm snapshot")?;

        let address = hypervisor
            .get_agent_socket()
            .await
            .context("get agent socket after snapshot load")?;
        self.agent
            .start(&address)
            .await
            .context("connect to restored agent")?;
        info!(sl!(), "connected to restored agent");

        self.resource_manager
            .setup_after_start_vm()
            .await
            .context("setup device after snapshot load")?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("read host time")?;
        self.agent
            .set_guest_date_time(agent::SetGuestDateTimeRequest {
                sec: now.as_secs() as i64,
                usec: now.subsec_micros() as i64,
            })
            .await
            .context("sync guest time")?;
        info!(sl!(), "restored guest network and clock re-synced");

        Ok(())
    }
}

impl VirtContainerManager {
    pub(super) async fn is_restored_sandbox(&self, container_id: &str) -> bool {
        container_id == self.sid && self.resource_manager.is_restoring().await
    }

    pub(super) async fn create_restored_sandbox(
        &self,
        config: &ContainerConfig,
        spec: &oci::Spec,
        vmm_master_tid: u32,
    ) -> Result<PID> {
        let mut sp = spec.clone();
        let annos = sp.annotations().clone().unwrap_or_default();
        if let Some(root) = sp.root_mut() {
            let _ = self
                .resource_manager
                .handler_rootfs(
                    &config.container_id,
                    root,
                    &config.bundle,
                    &config.rootfs_mounts,
                    &annos,
                )
                .await
                .context("attach pause rootfs for snapshot device parity")?;
        }
        info!(
            sl!(),
            "sandbox task create faked: VM snapshot load deferred"
        );
        Ok(PID {
            pid: vmm_master_tid,
        })
    }

    pub(super) async fn wait_restored_sandbox(&self) -> ProcessExitStatus {
        self.resource_manager.wait_pause_exit().await;
        let mut status = ProcessExitStatus::new();
        status.update_exit_code(SIGKILL_EXIT_CODE);
        status
    }

    pub(super) async fn restored_sandbox_state(&self) -> ProcessStateInfo {
        let stopped = self.resource_manager.pause_exited().await;
        let vmm_pid = self.get_vmm_master_tid().await.unwrap_or_default();
        ProcessStateInfo {
            container_id: self.sid.clone(),
            exec_id: String::new(),
            pid: PID { pid: vmm_pid },
            bundle: String::new(),
            stdin: None,
            stdout: None,
            stderr: None,
            terminal: false,
            status: if stopped {
                ProcessStatus::Stopped
            } else {
                ProcessStatus::Running
            },
            exit_status: if stopped { SIGKILL_EXIT_CODE } else { 0 },
            exited_at: None,
        }
    }
}
