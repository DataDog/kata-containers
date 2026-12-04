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

impl ShareManifestEntry {
    /// Resolve the entry's source for the restoring pod: kubelet-mounted
    /// volumes move with the pod, so a recorded source under the captured
    /// pod's UID directory is rewritten to `new_pod_uid`. Anything else
    /// (a hostPath) must exist as recorded.
    pub fn resolve_source(&self, new_pod_uid: &str) -> Result<String> {
        if new_pod_uid.is_empty() {
            bail!("the restoring pod has no pod UID annotation");
        }
        if let Some(rest) = self.source.strip_prefix(KUBELET_PODS_PREFIX) {
            let after_uid = rest.split_once('/').map(|(_, r)| r);
            match after_uid {
                // "volumes/...", "etc-hosts", ... below the pod directory.
                Some(rest) => {
                    return Ok(format!("{KUBELET_PODS_PREFIX}{new_pod_uid}/{rest}"));
                }
                None => bail!("source {} has no path under the pod UID", self.source),
            }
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
            e.resolve_source("11111111-2222").unwrap(),
            "/var/lib/kubelet/pods/11111111-2222/volumes/kubernetes.io~configmap/cm"
        );
    }

    #[test]
    fn resolve_source_keeps_other_paths() {
        let e = entry("/etc/some-hostpath");
        assert_eq!(e.resolve_source("uid").unwrap(), "/etc/some-hostpath");
    }

    #[test]
    fn resolve_source_needs_a_pod_uid() {
        let e = entry("/var/lib/kubelet/pods/uid/volumes/x");
        assert!(e.resolve_source("").is_err());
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
}
