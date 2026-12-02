// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

//! Tracks the snapshot volume armed for a sandbox (see
//! virt_container::sandbox SNAPSHOT_VOLUME_ANNOTATION) and strips its mount
//! from container specs so the generic volume handlers never hand the raw
//! snapshot device to the guest: the shim consumes it as the QEMU migration
//! source when booting the VM.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use kata_types::mount::get_volume_mount_info;
use oci_spec::runtime as oci;

static ARMED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Record that `sid` boots from the full VM snapshot stored on `device`.
pub fn arm(sid: &str, device: &str) {
    let mut guard = ARMED.lock().unwrap();
    guard
        .get_or_insert_with(HashMap::new)
        .insert(sid.to_string(), device.to_string());
}

/// Forget the arming (sandbox teardown).
pub fn disarm(sid: &str) {
    if let Some(map) = ARMED.lock().unwrap().as_mut() {
        map.remove(sid);
    }
}

/// The device armed for `sid`, if any.
pub fn armed_device(sid: &str) -> Option<String> {
    ARMED
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(sid).cloned())
}

use std::sync::Arc;

use hypervisor::Hypervisor;

struct PendingLoad {
    hypervisor: Arc<dyn Hypervisor>,
}

static LOAD_PENDING: Mutex<Option<PendingLoad>> = Mutex::new(None);
static DEFERRED_SID: Mutex<Option<String>> = Mutex::new(None);

/// Mark that `sid`'s snapshot load is deferred: the VM stays paused with the
/// incoming migration held until the first workload container's rootfs disk
/// is attached (device parity with the captured VM), then the load resumes
/// it before the container's volumes need the restored agent.
pub fn defer_load(sid: &str, hypervisor: Arc<dyn Hypervisor>) {
    *DEFERRED_SID.lock().unwrap() = Some(sid.to_string());
    *LOAD_PENDING.lock().unwrap() = Some(PendingLoad { hypervisor });
}

/// Take the pending load: the hypervisor to run it on, for the first
/// container whose create reaches the point between its rootfs attach and
/// its volume handling.
pub fn take_pending_load() -> Option<Arc<dyn Hypervisor>> {
    LOAD_PENDING.lock().unwrap().take().map(|p| p.hypervisor)
}

/// True when `sid`'s sandbox task create/start must be faked: the VM is
/// paused waiting for its deferred snapshot load, and the captured sandbox
/// task already exists in the guest.
pub fn start_deferred(sid: &str) -> bool {
    DEFERRED_SID
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s == sid)
        .unwrap_or(false)
}

static PAUSE_EXIT: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();

fn pause_exit() -> &'static tokio::sync::watch::Sender<bool> {
    PAUSE_EXIT.get_or_init(|| tokio::sync::watch::channel(false).0)
}

/// Wait until the faked (snapshot-restored) sandbox task is killed: it is
/// not in the container map, so its exit is signalled here, letting
/// StopPodSandbox observe the task exit and proceed with the VM teardown.
pub async fn wait_pause_exit() {
    let mut rx = pause_exit().subscribe();
    let _ = rx.wait_for(|exited| *exited).await;
}

/// Mark the faked sandbox task as exited, releasing `wait_pause_exit`.
pub fn mark_pause_exited() {
    pause_exit().send_replace(true);
}

/// True once the faked sandbox task has been killed, so its synthetic state
/// reports the task as stopped instead of running forever.
pub fn pause_exited() -> bool {
    *pause_exit().borrow()
}

/// Remove the snapshot volume's mounts from the container spec, so the guest
/// never sees the raw snapshot device.
pub fn strip_mounts(sid: &str, spec: &mut oci::Spec) {
    let Some(device) = armed_device(sid) else {
        return;
    };
    if let Some(mounts) = spec.mounts() {
        let kept: Vec<_> = mounts
            .iter()
            .filter(|m| {
                match get_volume_mount_info(
                    m.source()
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                        .as_str(),
                ) {
                    Ok(info) => info.device != device,
                    Err(_) => true,
                }
            })
            .cloned()
            .collect();
        spec.set_mounts(Some(kept));
    }
}
