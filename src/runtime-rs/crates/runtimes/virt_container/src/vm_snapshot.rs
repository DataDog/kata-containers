// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::Path;
use std::sync::{Arc, Mutex};

use agent::Agent;
use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::Engine;
use common::{
    types::{
        ContainerConfig, ContainerID, ContainerProcess, ExecProcessRequest, KillRequest,
        ProcessExitStatus, ProcessStateInfo, ProcessStatus, ProcessType, ResizePTYRequest,
        ShutdownRequest, StatsInfo, UpdateRequest, PID,
    },
    ContainerManager,
};
use hypervisor::Hypervisor;
use oci_spec::runtime as oci;
use resource::ResourceManager;
use tokio::sync::watch;

use crate::container_manager::{is_termination_signal, VirtContainerManager};

const SIGKILL_EXIT_CODE: i32 = 137;

#[derive(Default)]
pub struct VmRestore {
    state: Mutex<Option<VmRestoreState>>,
}

struct VmRestoreState {
    target: String,
    pending_load: Option<Arc<dyn Hypervisor>>,
    pause_exit: watch::Sender<bool>,
}

impl VmRestore {
    pub(crate) async fn arm(
        &self,
        hypervisor: &Arc<dyn Hypervisor>,
        volume_name: &str,
    ) -> Result<()> {
        let (target, device) = find_snapshot_volume(volume_name)?;
        hypervisor.arm_vm_snapshot(&device).await?;
        *self.state.lock().unwrap() = Some(VmRestoreState {
            target,
            pending_load: Some(hypervisor.clone()),
            pause_exit: watch::channel(false).0,
        });
        Ok(())
    }

    pub(crate) fn is_active(&self) -> bool {
        self.state.lock().unwrap().is_some()
    }

    fn take_pending_load(&self) -> Option<Arc<dyn Hypervisor>> {
        self.state
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|s| s.pending_load.take())
    }

    fn subscribe_pause_exit(&self) -> Option<watch::Receiver<bool>> {
        self.state
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.pause_exit.subscribe())
    }

    fn mark_pause_exit(&self) {
        if let Some(s) = self.state.lock().unwrap().as_ref() {
            s.pause_exit.send_replace(true);
        }
    }

    fn pause_exited(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| *s.pause_exit.borrow())
            .unwrap_or(false)
    }

    fn strip_snapshot_mounts(&self, spec: &mut oci::Spec) {
        let Some(target) = self
            .state
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.target.clone())
        else {
            return;
        };
        if let Some(mounts) = spec.mounts_mut() {
            mounts.retain(|m| m.source().as_deref() != Some(Path::new(&target)));
        }
    }

    pub(crate) async fn prepare_container_restore(
        &self,
        spec: &mut oci::Spec,
        agent: &Arc<dyn Agent>,
        resource_manager: &Arc<ResourceManager>,
    ) -> Result<()> {
        self.strip_snapshot_mounts(spec);
        let Some(hypervisor) = self.take_pending_load() else {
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
        agent
            .start(&address)
            .await
            .context("connect to restored agent")?;
        info!(sl!(), "connected to restored agent");

        resource_manager
            .setup_after_start_vm()
            .await
            .context("setup device after snapshot load")?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("read host time")?;
        agent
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

pub(crate) struct SnapshotContainerManager {
    sid: String,
    inner: VirtContainerManager,
    resource_manager: Arc<ResourceManager>,
    vm_restore: Arc<VmRestore>,
}

impl SnapshotContainerManager {
    pub(crate) fn new(
        sid: &str,
        inner: VirtContainerManager,
        resource_manager: Arc<ResourceManager>,
        vm_restore: Arc<VmRestore>,
    ) -> Self {
        Self {
            sid: sid.to_string(),
            inner,
            resource_manager,
            vm_restore,
        }
    }

    fn is_restored_sandbox(&self, container_id: &str) -> bool {
        container_id == self.sid && self.vm_restore.is_active()
    }

    async fn restored_sandbox_state(&self) -> ProcessStateInfo {
        let stopped = self.vm_restore.pause_exited();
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
            self.vm_restore.mark_pause_exit();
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
            if let Some(mut rx) = self.vm_restore.subscribe_pause_exit() {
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

fn find_snapshot_volume(volume_name: &str) -> Result<(String, String)> {
    let root = kata_types::mount::KATA_DIRECT_VOLUME_ROOT_PATH;
    for entry in std::fs::read_dir(root).with_context(|| format!("read {root:?}"))? {
        let dir = entry.context("read entry")?.path();
        let Ok(info) = std::fs::read_to_string(dir.join("mountInfo.json")) else {
            continue;
        };
        let Ok(info) = serde_json::from_str::<kata_types::mount::DirectVolumeMountInfo>(&info)
        else {
            continue;
        };
        if info.metadata.get("volumeName") != Some(&volume_name.to_string()) {
            continue;
        }
        let device = info.device;
        anyhow::ensure!(!device.is_empty(), "volume {volume_name} has no device");
        let name = dir.file_name().context("volume dir name")?;
        let target = base64::engine::general_purpose::URL_SAFE
            .decode(name.to_string_lossy().as_bytes())
            .context("decode the volume's mount target")?;
        let target = String::from_utf8(target).context("mount target is not utf-8")?;
        return Ok((target, device));
    }
    anyhow::bail!("no published snapshot volume named {volume_name}")
}

#[cfg(test)]
mod tests {
    use super::find_snapshot_volume;
    use kata_types::mount::{
        add_volume_mount_info, DirectVolumeMountInfo, KATA_DIRECT_VOLUME_ROOT_PATH,
    };
    use std::collections::HashMap;

    fn root() -> std::path::PathBuf {
        KATA_DIRECT_VOLUME_ROOT_PATH.into()
    }

    fn publish(target: &str, name: &str, device: &str) {
        let mut metadata = HashMap::new();
        metadata.insert("volumeName".to_string(), name.to_string());
        add_volume_mount_info(
            target,
            &DirectVolumeMountInfo {
                volume_type: "directvol".to_string(),
                device: device.to_string(),
                metadata,
                ..Default::default()
            },
        )
        .expect("publish mount info");
    }

    #[test]
    fn finds_the_named_volume_and_decodes_its_target() {
        std::fs::create_dir_all(root()).expect("create root");
        publish("/tmp/other-target", "rootfs-upper", "/dev/zvol/other");
        publish("/tmp/vm-snap-target", "vm-snap", "/dev/zvol/snap");
        let (target, device) = find_snapshot_volume("vm-snap").expect("find the volume");
        assert_eq!(target, "/tmp/vm-snap-target");
        assert_eq!(device, "/dev/zvol/snap");
        assert!(find_snapshot_volume("absent").is_err());
        std::fs::remove_dir_all(root()).expect("clean up");
    }
}
