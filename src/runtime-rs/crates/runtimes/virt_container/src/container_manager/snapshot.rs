// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use common::{
    types::{
        ContainerConfig, ContainerID, ContainerProcess, ExecProcessRequest, KillRequest,
        ProcessExitStatus, ProcessStateInfo, ProcessStatus, ProcessType, ResizePTYRequest,
        ShutdownRequest, StatsInfo, UpdateRequest, PID,
    },
    ContainerManager,
};
use oci_spec::runtime as oci;
use resource::ResourceManager;

use super::{is_termination_signal, VirtContainerManager};
use crate::snapshot::Snapshot;

const SIGKILL_EXIT_CODE: i32 = 137;

pub struct SnapshotContainerManager {
    sid: String,
    inner: VirtContainerManager,
    resource_manager: Arc<ResourceManager>,
    snapshot: Arc<Snapshot>,
}

impl SnapshotContainerManager {
    pub fn new(
        sid: &str,
        inner: VirtContainerManager,
        resource_manager: Arc<ResourceManager>,
        snapshot: Arc<Snapshot>,
    ) -> Self {
        Self {
            sid: sid.to_string(),
            inner,
            resource_manager,
            snapshot,
        }
    }

    fn is_restored_sandbox(&self, container_id: &str) -> bool {
        container_id == self.sid && self.snapshot.is_active()
    }

    async fn restored_sandbox_state(&self) -> ProcessStateInfo {
        let stopped = self.snapshot.pause_exited();
        let pid = self.inner.pid().await.unwrap_or(PID { pid: 0 });
        ProcessStateInfo {
            container_id: self.sid.clone(),
            exec_id: String::new(),
            pid,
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

#[async_trait]
impl ContainerManager for SnapshotContainerManager {
    async fn create_container(&self, config: ContainerConfig, spec: oci::Spec) -> Result<PID> {
        if self.is_restored_sandbox(&config.container_id) {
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
            if self.resource_manager.has_share_fs().await {
                let _ = self
                    .resource_manager
                    .handler_volumes(&config.container_id, &sp)
                    .await
                    .context("share pause volumes for snapshot restore")?;
                self.snapshot.prepare_shared_rootfs_mountpoints(
                    &self.sid,
                    &config.container_id,
                    &sp,
                );
            }
            info!(
                sl!(),
                "sandbox task create faked: VM snapshot load deferred"
            );
            return self.inner.pid().await;
        }
        self.inner.create_container(config, spec).await
    }

    async fn pause_container(&self, container_id: &ContainerID) -> Result<()> {
        self.inner.pause_container(container_id).await
    }

    async fn resume_container(&self, container_id: &ContainerID) -> Result<()> {
        self.inner.resume_container(container_id).await
    }

    async fn stats_container(&self, container_id: &ContainerID) -> Result<StatsInfo> {
        self.inner.stats_container(container_id).await
    }

    async fn update_container(&self, req: UpdateRequest) -> Result<()> {
        self.inner.update_container(req).await
    }

    async fn connect_container(&self, container_id: &ContainerID) -> Result<PID> {
        self.inner.connect_container(container_id).await
    }

    async fn close_process_io(&self, process_id: &ContainerProcess) -> Result<()> {
        self.inner.close_process_io(process_id).await
    }

    async fn delete_process(&self, process_id: &ContainerProcess) -> Result<ProcessStateInfo> {
        if process_id.process_type == ProcessType::Container
            && self.is_restored_sandbox(&process_id.container_id.container_id)
        {
            return Ok(self.restored_sandbox_state().await);
        }
        self.inner.delete_process(process_id).await
    }

    async fn exec_process(&self, req: ExecProcessRequest) -> Result<()> {
        self.inner.exec_process(req).await
    }

    async fn kill_process(&self, req: &KillRequest) -> Result<()> {
        if is_termination_signal(req.signal)
            && self.is_restored_sandbox(&req.process.container_id.container_id)
        {
            self.snapshot.mark_pause_exit();
            return Ok(());
        }
        self.inner.kill_process(req).await
    }

    async fn resize_process_pty(&self, req: &ResizePTYRequest) -> Result<()> {
        self.inner.resize_process_pty(req).await
    }

    async fn start_process(&self, process_id: &ContainerProcess) -> Result<PID> {
        if self.is_restored_sandbox(&process_id.container_id.container_id) {
            return self.inner.pid().await;
        }
        self.inner.start_process(process_id).await
    }

    async fn state_process(&self, process_id: &ContainerProcess) -> Result<ProcessStateInfo> {
        if self.is_restored_sandbox(&process_id.container_id.container_id) {
            return Ok(self.restored_sandbox_state().await);
        }
        self.inner.state_process(process_id).await
    }

    async fn wait_process(&self, process_id: &ContainerProcess) -> Result<ProcessExitStatus> {
        if process_id.process_type == ProcessType::Container
            && self.is_restored_sandbox(&process_id.container_id.container_id)
        {
            if let Some(mut rx) = self.snapshot.subscribe_pause_exit() {
                let _ = rx.wait_for(|exited| *exited).await;
            }
            let mut status = ProcessExitStatus::new();
            status.update_exit_code(SIGKILL_EXIT_CODE);
            return Ok(status);
        }
        self.inner.wait_process(process_id).await
    }

    async fn pid(&self) -> Result<PID> {
        self.inner.pid().await
    }

    async fn need_shutdown_sandbox(&self, req: &ShutdownRequest) -> bool {
        self.inner.need_shutdown_sandbox(req).await
    }

    async fn is_sandbox_container(&self, process_id: &ContainerProcess) -> bool {
        self.inner.is_sandbox_container(process_id).await
    }

    async fn containers_cgroup_usage(&self) -> Result<(u64, u64)> {
        self.inner.containers_cgroup_usage().await
    }
}
