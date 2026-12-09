// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::Path;
use std::sync::{Arc, Mutex};

use agent::Agent;
use anyhow::{Context, Result};
use base64::Engine;
use hypervisor::Hypervisor;
use oci_spec::runtime as oci;
use resource::ResourceManager;
use tokio::sync::watch;

#[derive(Default)]
pub struct Snapshot {
    state: Mutex<Option<SnapshotState>>,
}

struct SnapshotState {
    target: String,
    pending_load: Option<Arc<dyn Hypervisor>>,
    pause_exit: watch::Sender<bool>,
}

impl Snapshot {
    pub(crate) async fn arm(
        &self,
        hypervisor: &Arc<dyn Hypervisor>,
        volume_name: &str,
    ) -> Result<()> {
        let (target, device) = find_snapshot_volume(volume_name)?;
        hypervisor.arm_vm_snapshot(&device).await?;
        *self.state.lock().unwrap() = Some(SnapshotState {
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

    pub(crate) fn subscribe_pause_exit(&self) -> Option<watch::Receiver<bool>> {
        self.state
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.pause_exit.subscribe())
    }

    pub(crate) fn mark_pause_exit(&self) {
        if let Some(s) = self.state.lock().unwrap().as_ref() {
            s.pause_exit.send_replace(true);
        }
    }

    pub(crate) fn pause_exited(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| *s.pause_exit.borrow())
            .unwrap_or(false)
    }

    pub(crate) fn strip_snapshot_mounts(&self, spec: &mut oci::Spec) {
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

    pub(crate) fn prepare_shared_rootfs_mountpoints(&self, sid: &str, cid: &str, spec: &oci::Spec) {
        if !self.is_active() {
            return;
        }
        use resource::share_fs;
        if cid == sid {
            let _ = std::fs::create_dir_all(
                share_fs::get_host_rw_shared_path(sid).join("passthrough/watchable"),
            );
            let rootfs = share_fs::do_get_host_path("rootfs", sid, "sandbox", false, false);
            let share_root = Path::new(&rootfs);
            if !share_root.is_dir() {
                return;
            }
            for dir in ["proc", "dev", "sys", "etc"] {
                let _ = std::fs::create_dir(share_root.join(dir));
            }
            let resolv = share_root.join("etc/resolv.conf");
            if !resolv.exists() {
                let _ = std::fs::File::create(&resolv);
            }
            return;
        }
        let cname = kata_types::k8s::container_name(spec).replace('/', "_");
        let share_cid = if cname.is_empty() { cid } else { &cname };
        let rootfs = share_fs::do_get_host_path("rootfs", sid, share_cid, false, false);
        let share_root = Path::new(&rootfs);
        if !share_root.is_dir() {
            return;
        }
        for m in spec.mounts().as_deref().unwrap_or_default() {
            let Some(src) = m.source() else { continue };
            let Ok(meta) = std::fs::metadata(src) else {
                continue;
            };
            let dest = m.destination().to_string_lossy();
            let rel = dest.trim_start_matches('/');
            if rel.is_empty() || rel.split('/').any(|c| c == "..") {
                continue;
            }
            let rel = rel
                .strip_prefix("var/run/")
                .map(|r| format!("run/{r}"))
                .unwrap_or_else(|| rel.to_string());
            let target = share_root.join(rel);
            if target.symlink_metadata().is_ok() {
                continue;
            }
            if meta.is_dir() {
                let _ = std::fs::create_dir_all(&target);
            } else {
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::File::create(&target);
            }
        }
    }

    pub(crate) async fn prepare_container_restore(
        &self,
        cid: &str,
        spec: &mut oci::Spec,
        agent: &Arc<dyn Agent>,
        resource_manager: &Arc<ResourceManager>,
    ) -> Result<()> {
        self.strip_snapshot_mounts(spec);
        let Some(hypervisor) = self.take_pending_load() else {
            return Ok(());
        };

        if resource_manager.has_share_fs().await {
            let sid = resource_manager.sid().await;
            self.prepare_shared_rootfs_mountpoints(&sid, cid, spec);
        }

        info!(sl!(), "loading deferred VM snapshot after rootfs attach");
        resource_manager.set_use_stable_share_names(false).await;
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
