// Copyright (c) 2026 Datadog, Inc.
//
// SPDX-License-Identifier: Apache-2.0

//! The share manifest: what a snapshotted sandbox shared over virtio-fs.
//!
//! A restored VM keeps its virtio-fs device, whose virtiofsd re-opens every
//! shared path by name (`--migration-mode=find-paths`). The share names are
//! deterministic (see `share_fs_volume::stable_mount_name`), but the paths
//! must also *exist* at migration-incoming time — before the container
//! creates that normally share them. The manifest records what the source
//! sandbox shared, so the restore can pre-stage the same entries from the
//! new pod's kubelet volume directories.
//!
//! At checkpoint it is written next to `vm-state.qemu`; the checkpointer
//! publishes it with the snapshot, and hands it back in the snapshot
//! volume's direct-volume metadata, from where `arm_vm_restore` reads it.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// File name of the manifest inside a checkpoint directory.
pub const SHARE_MANIFEST_FILE: &str = "share-manifest.json";

/// Direct-volume metadata key carrying the manifest on the snapshot volume.
pub const SHARE_MANIFEST_METADATA_KEY: &str = "shareManifest";

/// Only this manifest version is understood.
pub const SHARE_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareManifest {
    pub version: u32,
    pub entries: Vec<ShareManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareManifestEntry {
    /// Stable share name (the entry under `passthrough/`).
    pub name: String,
    /// Owning container name, "sandbox" for the pause container.
    pub cname: String,
    /// Mount destination inside the container.
    pub destination: String,
    /// Host source at capture time (a kubelet volume directory or file).
    pub source: String,
    /// Whether the share was read-only.
    pub readonly: bool,
}

/// Kubelet's per-pod volume root, e.g.
/// `/var/lib/kubelet/pods/<uid>/volumes/kubernetes.io~configmap/<name>`.
const KUBELET_PODS_PREFIX: &str = "/var/lib/kubelet/pods/";

/// Marker of containerd's per-sandbox CRI files (resolv.conf, hostname),
/// e.g. `/var/lib/containerd/io.containerd.grpc.v1.cri/sandboxes/<id>/...`.
const CONTAINERD_SANDBOXES_MARKER: &str = "/sandboxes/";

impl ShareManifestEntry {
    /// Resolve the entry's source for the restoring pod. Sources move with
    /// the pod: kubelet volume files live under the (new) pod UID, and the
    /// CRI's sandbox files (resolv.conf, hostname) under the new sandbox
    /// ID. Anything else (a hostPath) must exist as recorded.
    pub fn resolve_source(&self, new_pod_uid: &str, new_sandbox_id: &str) -> Result<String> {
        if let Some(rest) = self.source.strip_prefix(KUBELET_PODS_PREFIX) {
            if new_pod_uid.is_empty() {
                bail!("the restoring pod has no pod UID annotation");
            }
            let after_uid = rest.split_once('/').map(|(_, r)| r);
            let Some(rest) = after_uid else {
                bail!("source {} has no path under the pod UID", self.source);
            };
            let mut resolved = format!("{KUBELET_PODS_PREFIX}{new_pod_uid}/{rest}");
            // Kubelet regenerates per-container hash directories
            // (`.../containers/<name>/<hash>`) and projected serviceaccount
            // suffixes (`.../kubernetes.io~projected/kube-api-access-<rand>`)
            // on every pod/restart. When only that last component is stale,
            // match the single corresponding entry the new pod created.
            if !Path::new(&resolved).exists() {
                if let Some((dir, leaf)) = resolved.rsplit_once('/') {
                    let prefix = if dir.contains("/containers/") {
                        Some("")
                    } else if dir.ends_with("/kubernetes.io~projected")
                        && leaf.starts_with("kube-api-access-")
                    {
                        Some("kube-api-access-")
                    } else {
                        None
                    };
                    if let Some(prefix) = prefix {
                        if let Ok(rd) = std::fs::read_dir(dir) {
                            let mut entries: Vec<String> = rd
                                .filter_map(|e| e.ok())
                                .map(|e| e.file_name().to_string_lossy().into_owned())
                                .filter(|name| name.starts_with(prefix))
                                .collect();
                            entries.sort();
                            if entries.len() == 1 {
                                resolved = format!("{dir}/{}", entries[0]);
                            }
                        }
                    }
                }
            }
            return Ok(resolved);
        }
        if let Some(idx) = self.source.find(CONTAINERD_SANDBOXES_MARKER) {
            if new_sandbox_id.is_empty() {
                bail!("the restoring sandbox has no ID");
            }
            let after_marker = &self.source[idx + CONTAINERD_SANDBOXES_MARKER.len()..];
            let rest = after_marker.split_once('/').map(|(_, r)| r);
            let Some(rest) = rest else {
                bail!("source {} has no path under the sandbox ID", self.source);
            };
            let prefix = &self.source[..idx + CONTAINERD_SANDBOXES_MARKER.len()];
            return Ok(format!("{prefix}{new_sandbox_id}/{rest}"));
        }
        Ok(self.source.clone())
    }

    /// A share name must be a single safe path component: it comes back from
    /// published metadata and ends up inside the sandbox share root.
    pub fn name_is_safe(&self) -> bool {
        !self.name.is_empty()
            && !self.name.contains('/')
            && !self.name.contains('\\')
            && self.name != "."
            && self.name != ".."
    }
}

impl ShareManifest {
    /// Parse the manifest published with a snapshot volume.
    pub fn parse(raw: &str) -> Result<ShareManifest> {
        let manifest: ShareManifest =
            serde_json::from_str(raw).context("parse the share manifest")?;
        if manifest.version != SHARE_MANIFEST_VERSION {
            bail!(
                "share manifest version {} is not supported (expected {})",
                manifest.version,
                SHARE_MANIFEST_VERSION
            );
        }
        for entry in &manifest.entries {
            if !entry.name_is_safe() {
                bail!("share manifest entry {:?} has an unsafe name", entry.name);
            }
        }
        Ok(manifest)
    }
}

/// Recreate a container mountpoint inside a host-shared rootfs so virtiofsd
/// find-paths can re-open it. Rejects `..` and maps `var/run/` to `run/` so
/// an absolute `var/run -> /run` symlink cannot escape onto the host.
pub fn ensure_rootfs_mountpoint(share_root: &Path, destination: &str, is_dir: bool) -> Result<()> {
    let rel = destination.trim_start_matches('/');
    if !share_root.is_dir() || rel.is_empty() || rel.split('/').any(|c| c == "..") {
        return Ok(());
    }
    let rel = rel
        .strip_prefix("var/run/")
        .map(|r| format!("run/{r}"))
        .unwrap_or_else(|| rel.to_string());
    let target = share_root.join(rel);
    if target.symlink_metadata().is_ok() {
        return Ok(());
    }
    if is_dir {
        std::fs::create_dir_all(&target)?;
    } else {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::File::create(&target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(source: &str) -> ShareManifestEntry {
        ShareManifestEntry {
            name: "main_etc_cm".to_string(),
            cname: "main".to_string(),
            destination: "/etc/cm".to_string(),
            source: source.to_string(),
            readonly: true,
        }
    }

    #[test]
    fn resolve_source_rewrites_the_pod_uid() {
        let e = entry("/var/lib/kubelet/pods/aaaaaaaa-bbbb/volumes/kubernetes.io~configmap/cm");
        assert_eq!(
            e.resolve_source("11111111-2222", "sid").unwrap(),
            "/var/lib/kubelet/pods/11111111-2222/volumes/kubernetes.io~configmap/cm"
        );
    }

    #[test]
    fn resolve_source_rewrites_the_sandbox_id() {
        let e = entry(
            "/var/lib/containerd/io.containerd.grpc.v1.cri/sandboxes/0449a9eea192/resolv.conf",
        );
        assert_eq!(
            e.resolve_source("uid", "newsid").unwrap(),
            "/var/lib/containerd/io.containerd.grpc.v1.cri/sandboxes/newsid/resolv.conf"
        );
    }

    #[test]
    fn resolve_source_keeps_other_paths() {
        let e = entry("/etc/some-hostpath");
        assert_eq!(
            e.resolve_source("uid", "sid").unwrap(),
            "/etc/some-hostpath"
        );
    }

    #[test]
    fn resolve_source_needs_a_pod_uid() {
        let e = entry("/var/lib/kubelet/pods/uid/volumes/x");
        assert!(e.resolve_source("", "sid").is_err());
    }

    #[test]
    fn manifest_round_trip_and_version_check() {
        let manifest = ShareManifest {
            version: SHARE_MANIFEST_VERSION,
            entries: vec![entry("/var/lib/kubelet/pods/uid/etc-hosts")],
        };
        let raw = serde_json::to_string(&manifest).unwrap();
        assert_eq!(ShareManifest::parse(&raw).unwrap(), manifest);
        let old = raw.replace("\"version\":1", "\"version\":0");
        assert!(ShareManifest::parse(&old).is_err());
    }

    #[test]
    fn manifest_rejects_unsafe_names() {
        let mut manifest = ShareManifest {
            version: SHARE_MANIFEST_VERSION,
            entries: vec![entry("/x")],
        };
        manifest.entries[0].name = "../escape".to_string();
        let raw = serde_json::to_string(&manifest).unwrap();
        assert!(ShareManifest::parse(&raw).is_err());
    }

    #[test]
    fn ensure_rootfs_mountpoint_resolves_var_run_symlink_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("var")).unwrap();
        std::fs::create_dir_all(root.join("run")).unwrap();
        std::os::unix::fs::symlink("/run", root.join("var/run")).unwrap();

        ensure_rootfs_mountpoint(root, "/var/run/secrets/kubernetes.io/serviceaccount", true)
            .unwrap();
        assert!(root
            .join("run/secrets/kubernetes.io/serviceaccount")
            .is_dir());

        ensure_rootfs_mountpoint(root, "/etc/hosts", false).unwrap();
        assert!(root.join("etc/hosts").is_file());
    }
}
