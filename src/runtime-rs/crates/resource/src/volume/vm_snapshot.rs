// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

//! State of the one sandbox this shim restores from a full VM snapshot (see
//! virt_container::sandbox SNAPSHOT_VOLUME_ANNOTATION).
//!
//! A shim process owns exactly one sandbox, so the restore is tracked in one
//! process-global slot, reached from the places that have to behave
//! differently while restoring: the snapshot volume's mounts are stripped
//! from container specs so the generic volume handlers never hand the raw
//! migration-stream device to the guest, the load is held until a container
//! create has attached its rootfs disk, and the captured sandbox (pause)
//! task - which already exists inside the snapshot - is answered for
//! locally instead of being created in the guest.

use std::sync::{Arc, Mutex};

use hypervisor::Hypervisor;
use kata_types::mount::get_volume_mount_info;
use oci_spec::runtime as oci;
use tokio::sync::watch;

struct Restore {
    /// Sandbox booting from the snapshot.
    sid: String,
    /// Block device holding the QEMU migration stream.
    device: String,
    /// The VM waiting with its incoming migration deferred, taken by the
    /// container create that performs the load.
    pending_load: Option<Arc<dyn Hypervisor>>,
    /// Exit of the faked sandbox task, which no container map holds.
    pause_exit: watch::Sender<bool>,
}

static RESTORE: Mutex<Option<Restore>> = Mutex::new(None);

/// Record that `sid` boots from the full VM snapshot on `device`, with its
/// incoming migration deferred on `hypervisor`: the VM stays paused until
/// the first workload container's rootfs disk is attached (device parity
/// with the captured VM), so the load can resume it just before that
/// container's volumes need the restored agent.
pub fn arm(sid: &str, device: &str, hypervisor: Arc<dyn Hypervisor>) {
    *RESTORE.lock().unwrap() = Some(Restore {
        sid: sid.to_string(),
        device: device.to_string(),
        pending_load: Some(hypervisor),
        pause_exit: watch::channel(false).0,
    });
}

/// True while `sid` is being restored from a snapshot, so its sandbox task
/// create/start/kill/wait are answered without the guest.
pub fn is_restoring(sid: &str) -> bool {
    with_restore(sid, |_| ()).is_some()
}

/// Take the deferred load: the hypervisor to load the snapshot on, for the
/// first container create that reaches the point between its rootfs attach
/// and its volume handling.
pub fn take_pending_load() -> Option<Arc<dyn Hypervisor>> {
    RESTORE
        .lock()
        .unwrap()
        .as_mut()
        .and_then(|r| r.pending_load.take())
}

/// Wait until the faked sandbox task is killed: it is not in the container
/// map, so its exit is signalled here, letting StopPodSandbox observe the
/// task exit and proceed with the VM teardown.
pub async fn wait_pause_exit() {
    let Some(mut rx) = RESTORE
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| r.pause_exit.subscribe())
    else {
        return;
    };
    let _ = rx.wait_for(|exited| *exited).await;
}

/// Mark the faked sandbox task as exited, releasing `wait_pause_exit`.
pub fn mark_pause_exited() {
    if let Some(r) = RESTORE.lock().unwrap().as_ref() {
        r.pause_exit.send_replace(true);
    }
}

/// True once the faked sandbox task has been killed, so its synthetic state
/// reports the task as stopped instead of running forever.
pub fn pause_exited() -> bool {
    RESTORE
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| *r.pause_exit.borrow())
        .unwrap_or(false)
}

/// Remove the snapshot volume's mounts from the container spec, so the guest
/// never sees the device holding the migration stream.
pub fn strip_mounts(sid: &str, spec: &mut oci::Spec) {
    let Some(device) = with_restore(sid, |r| r.device.clone()) else {
        return;
    };
    let Some(mounts) = spec.mounts() else {
        return;
    };
    let kept: Vec<_> = mounts
        .iter()
        .filter(|m| !is_mount_of_device(m, &device))
        .cloned()
        .collect();
    spec.set_mounts(Some(kept));
}

/// True when the mount's source is the direct volume published as `device`.
/// A source without mount info is some other kind of mount, hence kept.
fn is_mount_of_device(mount: &oci::Mount, device: &str) -> bool {
    let Some(source) = mount.source().as_ref() else {
        return false;
    };
    match get_volume_mount_info(&source.to_string_lossy()) {
        Ok(info) => info.device == device,
        Err(_) => false,
    }
}

fn with_restore<T>(sid: &str, f: impl FnOnce(&Restore) -> T) -> Option<T> {
    RESTORE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|r| r.sid == sid)
        .map(f)
}
