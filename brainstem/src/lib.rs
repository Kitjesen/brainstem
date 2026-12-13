pub mod brainstem_grpc;
pub mod fatal_cleanup;
pub mod hot_deploy;
pub mod watchdog;
pub mod zenoh_telemetry;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use doso_brain::{BrainEngine, GestureCatalog, DEFAULT_GESTURES_DIR, LEGACY_GESTURES_DIR};
use doso_policy::LoadedPolicyPackage;
use tracing::{info, warn};

use crate::hot_deploy::{PersistedSlotBindings, SLOT_BINDINGS_FILE};

/// Preloads the 10 active Thunder policy packages (`flat`, `stairs`, `platform`, `handstand`,
/// `broadjump`, `elbow`, `height`, `backflip`, `posture`, `recovery`), persisted slot-referenced
/// hot-deploy packages found in `packages_dir`, and restores persisted slot bindings (if `.doso_slots.json` is present).
///
/// Note: `runjump` (`thunder_runjump_v0_0_19`) was removed due to post-jump lock-in runaway
/// (see `docs/failure_pool/FC-2026-12-13-001_thunder_runjump_v0_0_19_post_jump_lockin.md`)
/// and will be re-bound once `v0.0.20` passes the closed-loop regression gate.
pub fn preload_packages(engine: &mut BrainEngine, packages_dir: &Path) -> Result<()> {
    let slots_file = packages_dir.join(SLOT_BINDINGS_FILE);
    let saved_bindings: Option<PersistedSlotBindings> = if slots_file.is_file() {
        match std::fs::read_to_string(&slots_file)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedSlotBindings>(&raw).ok())
        {
            Some(saved) => Some(saved),
            None => {
                warn!(path = %slots_file.display(), "ignored unreadable persisted slot bindings file");
                None
            }
        }
    } else {
        None
    };

    let mut referenced_names: HashSet<String> = HashSet::new();
    if let Some(ref saved) = saved_bindings {
        referenced_names.extend(saved.slots.values().cloned());
        referenced_names.extend(saved.previous_slots.values().cloned());
        if let Some(ref active) = saved.active_profile {
            if !active.is_empty() {
                referenced_names.insert(active.clone());
            }
        }
    }

    let slot_defaults = [
        ("thunder_flat_v1_0_0", Some("flat")),
        ("thunder_stairs_v0_0_13", Some("stairs")),
        ("thunder_platform_v2_8_0", Some("platform")),
        ("thunder_handstand_v3_0_0", Some("handstand")),
        ("thunder_broadjump_v0_0_19", Some("broadjump")),
        ("thunder_elbow_v0_6_5", Some("elbow")),
        ("thunder_height_v1_0_0", Some("height")),
        ("thunder_backflip_v5_1_0", Some("backflip")),
        ("thunder_posture_v1_0_0", Some("posture")),
        ("thunder_recovery_v0_0_13", Some("recovery")),
    ];
    let legacy_compat_dirs = [("stairs_cts_v39", "stairs"), ("recovery_v89", "recovery")];
    let mut baseline_loaded = 0usize;
    for (dir_name, slot) in slot_defaults {
        let pkg_path = packages_dir.join(dir_name);
        if pkg_path.join("policy.yaml").is_file() {
            let pkg = LoadedPolicyPackage::load_from_dir(&pkg_path).with_context(|| {
                format!("failed loading baseline package {}", pkg_path.display())
            })?;
            let r = engine.register_policy(pkg, slot)?;
            baseline_loaded += 1;
            info!(
                policy = %r.name,
                slot = ?slot,
                warmup_us = r.warmup_last_us,
                golden_steps = r.golden_steps_checked,
                golden_max_err = %format!("{:.2e}", r.golden_max_abs_err),
                "preloaded & Golden-verified policy package"
            );
        }
    }
    for (dir_name, slot) in legacy_compat_dirs {
        if engine.policies.slots().contains_key(slot) {
            continue;
        }
        let pkg_path = packages_dir.join(dir_name);
        if pkg_path.join("policy.yaml").is_file() {
            let pkg = LoadedPolicyPackage::load_from_dir(&pkg_path).with_context(|| {
                format!("failed loading fallback package {}", pkg_path.display())
            })?;
            let r = engine.register_policy(pkg, Some(slot))?;
            baseline_loaded += 1;
            info!(
                policy = %r.name,
                slot = slot,
                warmup_us = r.warmup_last_us,
                golden_steps = r.golden_steps_checked,
                golden_max_err = %format!("{:.2e}", r.golden_max_abs_err),
                "preloaded fallback compatibility policy package"
            );
        }
    }
    let bound_recovery = engine.policies.slots().get("recovery").cloned();
    if let Ok(entries) = std::fs::read_dir(packages_dir) {
        let mut extra_dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    return false;
                };
                // Skip hidden staging/backup dirs (e.g. `.foo.prev`, `.foo.tmp.*`),
                // canonical 10 baseline dirs, and legacy compatibility fixture dirs.
                let is_non_baseline = !fname.starts_with('.')
                    && !slot_defaults.iter().any(|(d, _)| *d == fname)
                    && !legacy_compat_dirs.iter().any(|(d, _)| *d == fname)
                    && p.join("policy.yaml").is_file();
                if !is_non_baseline {
                    return false;
                }
                // Avoid mlockall-ing stale historical directories when baseline packages are loaded;
                // only load extras referenced by `.doso_slots.json`.
                baseline_loaded == 0 || referenced_names.contains(fname)
            })
            .collect();
        extra_dirs.sort();
        for p in extra_dirs {
            match LoadedPolicyPackage::load_from_dir(&p) {
                Ok(pkg) => {
                    let (r, prev) = engine.register_package_only(pkg);
                    drop(prev);
                    info!(policy = %r.name, warmup_us = r.warmup_last_us, "loaded extra policy package");
                }
                Err(e) => {
                    warn!(dir = %p.display(), error = %e, "skipped invalid extra policy package")
                }
            }
        }
    }
    if let Some(rec_policy) = bound_recovery {
        engine.recovery.set_policy(rec_policy, true);
    }

    // Restore persisted hot-deploy slot bindings & active profile across restarts.
    if let Some(saved) = saved_bindings {
        for (slot, target) in saved.slots {
            match engine.policies.bind_slot(&slot, &target) {
                Ok(()) => {
                    if slot == "recovery" {
                        engine.recovery.set_policy(target.clone(), true);
                    }
                }
                Err(err) => {
                    warn!(slot = %slot, target = %target, error = %err, "skipped stale persisted slot binding");
                }
            }
        }
        if !saved.previous_slots.is_empty() {
            engine.policies.restore_previous_slots(saved.previous_slots);
        }
        if let Some(active) = saved.active_profile {
            if engine.switch_profile(&active).is_ok() {
                return Ok(());
            }
        }
    }

    if engine.policies.slots().contains_key("stairs") {
        let _ = engine.switch_profile("stairs");
    } else if engine.policies.slots().contains_key("flat") {
        let _ = engine.switch_profile("flat");
    }
    Ok(())
}

/// Preloads external sparse-keyframe gestures (`library.json` + optional `index.json`).
///
/// Resolution order:
/// 1. Explicit `library_override` (`THUNDER_GESTURE_LIBRARY`) + optional `catalog_override` (`THUNDER_GESTURE_CATALOG`)
/// 2. Explicit `gestures_dir` (`--gestures-dir` / `DOSO_GESTURES_DIR`)
/// 3. Release-bundled gestures next to the running binary (`<release_root>/data/gestures`, e.g. `/opt/doso/current/data/gestures`)
/// 4. Auto-detected default directories: `/opt/doso/data/gestures`, `./data/gestures`, `/home/sunrise/gesture-library/gestures`
///
/// Missing or corrupt gesture files never block locomotion startup: built-in clips stay active and a warning is logged.
fn release_bundled_gestures_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin_dir = exe.parent()?;
    let release_root = bin_dir.parent()?;
    Some(release_root.join("data").join("gestures"))
}

pub fn preload_gestures(
    engine: &mut BrainEngine,
    gestures_dir: Option<&Path>,
    library_override: Option<&Path>,
    catalog_override: Option<&Path>,
) -> usize {
    if let Some(lib_path) = library_override {
        let sibling_index = lib_path
            .parent()
            .map(|p| p.join("index.json"))
            .filter(|p| p.is_file());
        let catalog_path = catalog_override.or(sibling_index.as_deref());
        match engine.gestures.load_from_paths(lib_path, catalog_path) {
            Ok(count) => {
                info!(
                    count,
                    library = %lib_path.display(),
                    catalog = ?catalog_path.map(|p| p.display().to_string()),
                    "preloaded external gesture library"
                );
                return count;
            }
            Err(err) => {
                warn!(
                    library = %lib_path.display(),
                    error = %err,
                    "failed loading explicit gesture library; keeping built-in gestures"
                );
                return engine.gestures.listed_clips().len();
            }
        }
    }

    if let Some(dir) = gestures_dir {
        match engine.gestures.load_from_dir(dir) {
            Ok(count) => {
                info!(
                    count,
                    dir = %dir.display(),
                    "preloaded external gesture library"
                );
                return count;
            }
            Err(err) => {
                warn!(
                    dir = %dir.display(),
                    error = %err,
                    "failed loading DOSO_GESTURES_DIR; falling back to auto-detected gesture directories"
                );
            }
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::with_capacity(4);
    if let Some(bundled) = release_bundled_gestures_dir() {
        candidates.push(bundled);
    }
    candidates.push(PathBuf::from(DEFAULT_GESTURES_DIR));
    candidates.push(PathBuf::from("data/gestures"));
    candidates.push(PathBuf::from(LEGACY_GESTURES_DIR));

    for candidate in &candidates {
        if gestures_dir.is_some_and(|tried| tried == candidate.as_path()) {
            continue;
        }
        if GestureCatalog::resolve_dir_paths(candidate).is_some() {
            match engine.gestures.load_from_dir(candidate) {
                Ok(count) => {
                    info!(
                        count,
                        dir = %candidate.display(),
                        "preloaded external gesture library (auto-detected)"
                    );
                    return count;
                }
                Err(err) => {
                    warn!(
                        dir = %candidate.display(),
                        error = %err,
                        "failed loading auto-detected gesture library; trying next candidate"
                    );
                }
            }
        }
    }

    info!(
        count = engine.gestures.listed_clips().len(),
        "no external gesture library found; using built-in gestures"
    );
    engine.gestures.listed_clips().len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use doso_hal::BenchNullHal;
    use doso_safety::SafetyConfig;

    #[test]
    fn preload_packages_binds_all_ten_slots_and_defaults_to_stairs() {
        let packages_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("models")
            .join("packages");
        let mut engine =
            BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
        preload_packages(&mut engine, &packages_dir).expect("preload_packages must succeed");

        let expected_slots = [
            ("flat", "thunder_flat_v1_0_0"),
            ("stairs", "thunder_stairs_v0_0_13"),
            ("platform", "thunder_platform_v2_8_0"),
            ("handstand", "thunder_handstand_v3_0_0"),
            ("broadjump", "thunder_broadjump_v0_0_19"),
            ("elbow", "thunder_elbow_v0_6_5"),
            ("height", "thunder_height_v1_0_0"),
            ("backflip", "thunder_backflip_v5_1_0"),
            ("posture", "thunder_posture_v1_0_0"),
            ("recovery", "thunder_recovery_v0_0_13"),
        ];
        for (slot, expected_name) in expected_slots {
            assert_eq!(
                engine.policies.slots().get(slot).map(String::as_str),
                Some(expected_name),
                "slot '{slot}' mismatch"
            );
        }
        assert_eq!(engine.policies.active_name(), "thunder_stairs_v0_0_13");
        assert_eq!(
            engine.recovery.policy_name(),
            Some("thunder_recovery_v0_0_13")
        );
        assert!(
            !engine
                .policies
                .locomotion_names()
                .iter()
                .any(|n| n == "single_frame_height_v2"),
            "legacy single_frame_height_v2 must be removed"
        );
        assert!(
            !engine
                .policies
                .locomotion_names()
                .iter()
                .any(|n| n == "cts_v39_model61128_inherited_pd_20261023"),
            "legacy stairs_cts_v39 fixture must be excluded when stairs policy is present"
        );

        engine.switch_profile("height").expect("switch to height");
        assert_eq!(engine.policies.active_name(), "thunder_height_v1_0_0");
        engine
            .set_body_height(0.15)
            .expect("0.15m floor must be accepted");
        engine
            .set_body_height(0.44057)
            .expect("0.44057m ceiling must be accepted");
        assert!(
            engine.set_body_height(0.10).is_err(),
            "0.10m must be rejected under conservative 0.15m floor"
        );
        assert!(
            engine.set_body_height(0.50).is_err(),
            "0.50m must be rejected above 0.44057m ceiling"
        );
    }
}
