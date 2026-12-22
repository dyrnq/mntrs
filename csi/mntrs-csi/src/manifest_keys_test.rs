//! Manifest ↔ driver key-set drift guard (issue #743).
//!
//! The example manifests used option names the driver never reads
//! (`s3-endpoint`, `s3-access-key-id`, …), so a copied example mounted
//! the wrong endpoint with the wrong credentials — or, with no `storage`
//! parameter at all, silently mounted an in-memory volume. The
//! manifests are the only place a user learns the parameter names, so
//! they have to be checked against the driver.
//!
//! Kept in its own file so it does not collide with the tests in
//! `mod tests`.

/// Parameter keys the CSI driver consumes itself — provisioning
/// and layout parameters, not mount options.
const DRIVER_OWN_KEYS: &[&str] = &[
    "storage",
    "storageUrl",
    "storage-url",
    "readOnly",
    "prefix",
    "path",
    "pathPattern",
    // Injected by the external-provisioner (--extra-create-metadata).
    "csi.storage.k8s.io/pvc/name",
    "csi.storage.k8s.io/pvc/namespace",
];

/// Option-name prefixes that reach the backend verbatim.
/// hdfs-native takes the whole option map (`builder.options(opts)`),
/// so its `dfs.*` / `hadoop.*` keys are not read by name.
const PASSTHROUGH_PREFIXES: &[&str] = &["dfs.", "hadoop."];

/// Repo root, derived from this crate's manifest directory.
fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

/// The mount-option names the driver actually reads, scraped from
/// `src/cmd/mount.rs` (`opts.get("…")`).
fn driver_opt_keys() -> std::collections::HashSet<String> {
    let src = std::fs::read_to_string(repo_root().join("src/cmd/mount.rs"))
        .expect("src/cmd/mount.rs not found");
    let mut keys = std::collections::HashSet::new();
    for line in src.lines() {
        let Some(rest) = line.split_once("opts.get(\"").map(|(_, r)| r) else {
            continue;
        };
        if let Some((key, _)) = rest.split_once('"') {
            keys.insert(key.to_string());
        }
    }
    assert!(
        keys.contains("endpoint") && keys.contains("secret-key"),
        "scraped only {} option keys — the scrape is broken",
        keys.len()
    );
    keys
}

/// Collect the keys under every `parameters:` / `volumeAttributes:`
/// block. Works on plain YAML and on YAML embedded in a shell
/// heredoc (the e2e scripts build their StorageClass inline).
fn manifest_param_keys(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    // Indentation of the block header we are inside, if any.
    let mut block_indent: Option<usize> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if let Some(bi) = block_indent {
            if indent <= bi {
                block_indent = None;
            }
        }
        if block_indent.is_none() {
            let header = trimmed.trim_end();
            if header == "parameters:" || header == "volumeAttributes:" {
                block_indent = Some(indent);
                continue;
            }
        }
        if block_indent.is_some() {
            if let Some((key, _)) = trimmed.split_once(':') {
                let key = key.trim();
                if !key.is_empty()
                    && !key.starts_with('-')
                    && key
                        .chars()
                        .all(|c| c.is_alphanumeric() || "._-/".contains(c))
                {
                    keys.push(key.to_string());
                }
            }
        }
    }
    keys
}

/// Files that carry a StorageClass or a PV's volume attributes.
const MANIFEST_FILES: &[&str] = &[
    "csi/deploy/kubernetes/1.20/06-storageclass.yaml",
    "csi/example/kubernetes/storageclass-example.yaml",
    "csi/example/kubernetes/nginx-example.yaml",
    "tests/e2e/csi/s3.sh",
    "tests/e2e/csi/hdfs.sh",
    "tests/e2e/csi/hdfs-kerberos.sh",
];

#[test]
fn manifest_parameter_keys_are_known_to_the_driver() {
    let opt_keys = driver_opt_keys();
    for file in MANIFEST_FILES {
        let text = std::fs::read_to_string(repo_root().join(file))
            .unwrap_or_else(|e| panic!("{file}: {e}"));
        for key in manifest_param_keys(&text) {
            let known = DRIVER_OWN_KEYS.contains(&key.as_str())
                || opt_keys.contains(&key)
                || PASSTHROUGH_PREFIXES.iter().any(|p| key.starts_with(p));
            assert!(
                known,
                "{file}: parameter '{key}' is not a name the driver knows. \
                 The driver reads: {opt_keys:?} (plus {DRIVER_OWN_KEYS:?} and the \
                 pass-through prefixes {PASSTHROUGH_PREFIXES:?}). A manifest that \
                 names an option the driver ignores configures nothing."
            );
        }
    }
}

#[test]
fn shipped_storageclass_has_a_storage_parameter() {
    // Issue #743: the shipped StorageClass had no `parameters` at
    // all, so every PVC provisioned from it fell back to
    // `memory://<pvc-name>` — an ephemeral volume that provisions,
    // mounts and reads fine and loses every byte on pod restart.
    let text = std::fs::read_to_string(
        repo_root().join("csi/deploy/kubernetes/1.20/06-storageclass.yaml"),
    )
    .expect("06-storageclass.yaml not found");
    let keys = manifest_param_keys(&text);
    assert!(
        keys.iter().any(|k| k == "storage"),
        "the shipped StorageClass must carry a 'storage' parameter, got {keys:?}"
    );
}
