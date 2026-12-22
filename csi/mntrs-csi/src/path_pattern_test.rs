//! `pathPattern` expansion tests (issue #742).
//!
//! The `pathPattern` StorageClass parameter was implemented but had
//! **zero** coverage: no unit test, no e2e assertion, and the only
//! mention in the whole repo was a commented-out example. A typo in
//! the placeholder spelling would have gone unnoticed — and the
//! feature would have written keys nobody could find again.
//!
//! These call the production functions (`expand_path_pattern`,
//! `resolve_storage_url`), never a copy of them. A copy would drift
//! from the implementation and stay green while the feature was
//! broken — the failure mode issue #742 was filed about.

use super::{expand_path_pattern, resolve_storage_url, ParamSource};
use std::collections::HashMap;

#[test]
fn combined_placeholder_expands_to_namespace_and_name() {
    assert_eq!(
        expand_path_pattern("${.PVC.namespace}/${.PVC.name}", "my-pvc", "default"),
        "default/my-pvc"
    );
}

#[test]
fn name_placeholder_expands_to_the_pvc_name() {
    assert_eq!(
        expand_path_pattern("${.PVC.name}", "my-pvc", "default"),
        "my-pvc"
    );
}

#[test]
fn namespace_placeholder_expands_to_the_pvc_namespace() {
    assert_eq!(
        expand_path_pattern("${.PVC.namespace}", "my-pvc", "default"),
        "default"
    );
}

#[test]
fn a_pattern_without_placeholders_is_returned_verbatim() {
    assert_eq!(
        expand_path_pattern("data/2026/static", "my-pvc", "default"),
        "data/2026/static"
    );
}

#[test]
fn an_unknown_placeholder_is_left_alone() {
    // Only `${.PVC.namespace}` / `${.PVC.name}` are defined. An
    // unknown one stays in the key path verbatim — visible, not
    // silently dropped.
    assert_eq!(
        expand_path_pattern("${.PVC.somethingElse}", "my-pvc", "default"),
        "${.PVC.somethingElse}"
    );
}

#[test]
fn the_same_placeholder_may_appear_more_than_once() {
    assert_eq!(
        expand_path_pattern("${.PVC.name}-${.PVC.name}", "my-pvc", "default"),
        "my-pvc-my-pvc"
    );
}

/// Resolve a StorageClass parameter set the way `create_volume` does.
fn resolve(params: &[(&str, &str)]) -> Option<String> {
    let mut p = HashMap::new();
    for (k, v) in params {
        p.insert(k.to_string(), v.to_string());
    }
    resolve_storage_url(&p, ParamSource::StorageClass, "my-pvc", "default")
        .expect("resolver must not fail")
}

#[test]
fn the_path_pattern_is_joined_onto_the_backend_url() {
    assert_eq!(
        resolve(&[
            ("storage", "s3://bucket"),
            ("pathPattern", "${.PVC.namespace}/${.PVC.name}"),
        ]),
        Some("s3://bucket/default/my-pvc".to_string())
    );
}

#[test]
fn slashes_around_the_pattern_never_produce_a_double_slash() {
    let url = resolve(&[
        ("storage", "s3://bucket/"),
        ("pathPattern", "/${.PVC.namespace}/${.PVC.name}/"),
    ])
    .expect("storage key present");

    assert_eq!(url, "s3://bucket/default/my-pvc");
    // The scheme keeps its own "//" — look at the path part only.
    let path = &url["s3://".len()..];
    assert!(
        !path.contains("//"),
        "the key path must not contain an empty segment: {url}"
    );
}

#[test]
fn a_placeholder_without_the_pvc_identity_is_rejected() {
    // Guessing the identity would silently write the keys to the
    // wrong place. The resolver refuses instead.
    let mut p = HashMap::new();
    p.insert("storage".to_string(), "s3://bucket".to_string());
    p.insert("pathPattern".to_string(), "${.PVC.name}".to_string());

    let err = resolve_storage_url(&p, ParamSource::StorageClass, "", "")
        .expect_err("a placeholder without a PVC identity must be rejected");
    assert!(
        err.message().contains("csi.storage.k8s.io/pvc/name"),
        "the error must name the missing parameter, got: {err:?}"
    );
}
