use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use doso_core::{JointVec16, NUM_JOINTS, WHEEL_START_INDEX};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Wheel motion threshold (rad) matching Dart `GestureDefinition.wheelEpsilon`.
pub const WHEEL_EPSILON: f64 = 0.01;

/// Stand-up library clips that must never replace official `StandUp` / `RobotRecovery`.
pub const LIBRARY_STAND_CLIP_NAMES: [&str; 2] = ["wake_stand", "stand_up"];

/// Canonical on-dog gesture library directory under `/opt/doso`.
pub const DEFAULT_GESTURES_DIR: &str = "/opt/doso/data/gestures";

/// Legacy Dart on-dog gesture library directory kept as automatic fallback.
pub const LEGACY_GESTURES_DIR: &str = "/home/sunrise/gesture-library/gestures";

/// Pose a clip expects at the start or leaves the robot in at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GesturePose {
    #[default]
    Standing,
    Sitting,
    Lying,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GestureKeyframe {
    #[serde(alias = "targetPose")]
    pub target_pose: [f64; NUM_JOINTS],
    pub counts: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GestureClip {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, alias = "keepsWheels", alias = "uses_wheels")]
    pub keeps_wheels: bool,
    #[serde(default)]
    pub start_pose: GesturePose,
    #[serde(default)]
    pub end_pose: GesturePose,
    #[serde(default)]
    pub duration_ms: Option<i32>,
    pub keyframes: Vec<GestureKeyframe>,
}

impl GestureClip {
    /// Returns true if any wheel target (`12..16`) exceeds `WHEEL_EPSILON`.
    pub fn wheels_move(keyframes: &[GestureKeyframe]) -> bool {
        keyframes.iter().any(|kf| {
            kf.target_pose[WHEEL_START_INDEX..NUM_JOINTS]
                .iter()
                .any(|v| v.abs() > WHEEL_EPSILON)
        })
    }

    /// Total 50Hz ticks (`counts == 0` consumes 1 snap tick, matching Dart `GestureDefinition.tickCount`).
    pub fn tick_count(&self) -> usize {
        self.keyframes
            .iter()
            .map(|k| if k.counts == 0 { 1 } else { k.counts })
            .sum()
    }

    /// Catalog duration in milliseconds when provided, otherwise `tick_count() * 20`.
    pub fn duration_ms(&self) -> i32 {
        self.duration_ms
            .unwrap_or_else(|| (self.tick_count() * 20) as i32)
    }

    /// Validates clip name, non-empty keyframes, and finite joint targets.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() || self.keyframes.is_empty() {
            bail!("Invalid gesture clip '{}'", self.name);
        }
        for (idx, kf) in self.keyframes.iter().enumerate() {
            if !kf.target_pose.iter().all(|v| v.is_finite()) {
                bail!(
                    "Gesture clip '{}' keyframe {} contains non-finite target",
                    self.name,
                    idx
                );
            }
        }
        Ok(())
    }

    /// Returns true if `name` is a stand-up utility clip that must not replace `StandUp`.
    pub fn is_library_stand_clip(name: &str) -> bool {
        LIBRARY_STAND_CLIP_NAMES.contains(&name)
    }
}

#[derive(Debug, Deserialize)]
struct RawGestureClip {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, alias = "keepsWheels")]
    keeps_wheels: Option<bool>,
    #[serde(default)]
    uses_wheels: Option<bool>,
    #[serde(default)]
    playback: Option<String>,
    #[serde(default)]
    start_pose: Option<GesturePose>,
    #[serde(default)]
    end_pose: Option<GesturePose>,
    #[serde(default)]
    duration_ms: Option<f64>,
    #[serde(default)]
    duration_s: Option<f64>,
    keyframes: Vec<GestureKeyframe>,
}

#[derive(Debug, Deserialize)]
struct RawGestureIndex {
    gestures: Vec<RawGestureIndexEntry>,
}

#[derive(Debug, Deserialize)]
struct RawGestureIndexEntry {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    title_zh: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    duration_ms: Option<f64>,
    #[serde(default)]
    duration_s: Option<f64>,
    #[serde(default)]
    start_pose: Option<GesturePose>,
    #[serde(default)]
    end_pose: Option<GesturePose>,
    #[serde(default)]
    playback: Option<String>,
    #[serde(default)]
    uses_wheels: Option<bool>,
    #[serde(default, alias = "keepsWheels")]
    keeps_wheels: Option<bool>,
}

fn parse_optional_keeps_wheels(
    playback: Option<&str>,
    uses_wheels: Option<bool>,
    keeps_wheels: Option<bool>,
) -> Option<bool> {
    match playback {
        Some("joint_lerp_keep_wheels") => Some(true),
        Some("joint_lerp") => Some(false),
        _ => keeps_wheels.or(uses_wheels),
    }
}

fn parse_optional_duration_ms(duration_ms: Option<f64>, duration_s: Option<f64>) -> Option<i32> {
    if let Some(ms) = duration_ms.filter(|v| v.is_finite() && *v > 0.0) {
        return Some(ms.round() as i32);
    }
    if let Some(s) = duration_s.filter(|v| v.is_finite() && *v > 0.0) {
        return Some((s * 1000.0).round() as i32);
    }
    None
}

fn resolve_catalog_description(entry: &RawGestureIndexEntry) -> Option<String> {
    [&entry.description, &entry.title_zh, &entry.title]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .cloned()
}

fn build_builtin_clips(standing: &[f64; NUM_JOINTS]) -> Vec<GestureClip> {
    let off = |deltas12: [f64; 12]| -> [f64; NUM_JOINTS] {
        let mut p = *standing;
        for (dst, &d) in p[..12].iter_mut().zip(deltas12.iter()) {
            *dst += d;
        }
        p[12..16].fill(0.0);
        p
    };
    let stand = {
        let mut p = *standing;
        p[12..16].fill(0.0);
        p
    };

    // Thunder V4 `SetZero` calibrates 0.0 rad at the fully crouched / lying pose, and standing up
    // moves legs away from 0 to FR(-0.93, +1.96), FL(+0.93, -1.96), RR(+0.93, -1.96), RL(-0.93, +1.96).
    // Therefore lowering / crouching a leg MUST move thigh & calf TOWARD 0.0 (reducing |angle|),
    // while raising / extending moves AWAY from 0.0 (increasing |angle|).
    let bow_down = off([
        0.0, 0.35, -0.55, 0.0, -0.35, 0.55, 0.0, 0.05, -0.10, 0.0, -0.05, 0.10,
    ]);
    let nod_down = off([
        0.0, 0.20, -0.30, 0.0, -0.20, 0.30, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
    ]);
    let wiggle_l = off([
        0.22, 0.0, 0.0, 0.22, 0.0, 0.0, -0.22, 0.0, 0.0, -0.22, 0.0, 0.0,
    ]);
    let wiggle_r = off([
        -0.22, 0.0, 0.0, -0.22, 0.0, 0.0, 0.22, 0.0, 0.0, 0.22, 0.0, 0.0,
    ]);
    let stretch_front = off([
        0.0, 0.35, -0.55, 0.0, -0.35, 0.55, 0.0, 0.10, -0.15, 0.0, -0.10, 0.15,
    ]);
    let dance_crouch = off([
        0.0, 0.35, -0.55, 0.0, -0.35, 0.55, 0.0, -0.35, 0.55, 0.0, 0.35, -0.55,
    ]);

    vec![
        GestureClip {
            name: "bow".into(),
            description: "鞠躬".into(),
            keeps_wheels: false,
            start_pose: GesturePose::Standing,
            end_pose: GesturePose::Standing,
            duration_ms: None,
            keyframes: vec![
                GestureKeyframe {
                    target_pose: bow_down,
                    counts: 35,
                },
                GestureKeyframe {
                    target_pose: bow_down,
                    counts: 25,
                },
                GestureKeyframe {
                    target_pose: stand,
                    counts: 35,
                },
            ],
        },
        GestureClip {
            name: "nod".into(),
            description: "点头".into(),
            keeps_wheels: false,
            start_pose: GesturePose::Standing,
            end_pose: GesturePose::Standing,
            duration_ms: None,
            keyframes: vec![
                GestureKeyframe {
                    target_pose: nod_down,
                    counts: 15,
                },
                GestureKeyframe {
                    target_pose: stand,
                    counts: 15,
                },
                GestureKeyframe {
                    target_pose: nod_down,
                    counts: 15,
                },
                GestureKeyframe {
                    target_pose: stand,
                    counts: 15,
                },
            ],
        },
        GestureClip {
            name: "wiggle".into(),
            description: "摇摆".into(),
            keeps_wheels: false,
            start_pose: GesturePose::Standing,
            end_pose: GesturePose::Standing,
            duration_ms: None,
            keyframes: vec![
                GestureKeyframe {
                    target_pose: wiggle_l,
                    counts: 15,
                },
                GestureKeyframe {
                    target_pose: wiggle_r,
                    counts: 20,
                },
                GestureKeyframe {
                    target_pose: wiggle_l,
                    counts: 20,
                },
                GestureKeyframe {
                    target_pose: stand,
                    counts: 15,
                },
            ],
        },
        GestureClip {
            name: "stretch".into(),
            description: "伸展".into(),
            keeps_wheels: false,
            start_pose: GesturePose::Standing,
            end_pose: GesturePose::Standing,
            duration_ms: None,
            keyframes: vec![
                GestureKeyframe {
                    target_pose: stretch_front,
                    counts: 45,
                },
                GestureKeyframe {
                    target_pose: stretch_front,
                    counts: 25,
                },
                GestureKeyframe {
                    target_pose: stand,
                    counts: 35,
                },
            ],
        },
        GestureClip {
            name: "dance".into(),
            description: "跳舞".into(),
            keeps_wheels: false,
            start_pose: GesturePose::Standing,
            end_pose: GesturePose::Standing,
            duration_ms: None,
            keyframes: vec![
                GestureKeyframe {
                    target_pose: dance_crouch,
                    counts: 12,
                },
                GestureKeyframe {
                    target_pose: wiggle_l,
                    counts: 15,
                },
                GestureKeyframe {
                    target_pose: wiggle_r,
                    counts: 15,
                },
                GestureKeyframe {
                    target_pose: stand,
                    counts: 25,
                },
            ],
        },
    ]
}

#[derive(Debug, Clone, Default)]
pub struct GestureCatalog {
    clips: Vec<GestureClip>,
    external_names: HashSet<String>,
    catalog_names: Option<Vec<String>>,
}

impl GestureCatalog {
    /// Installs the 5 built-in Thunder gestures (`bow`, `nod`, `wiggle`, `stretch`, `dance`)
    /// anchored around `standing_pose`, matching `installOnboardGestures` in `gesture.dart`.
    pub fn with_builtins(standing: &[f64; NUM_JOINTS]) -> Self {
        Self {
            clips: build_builtin_clips(standing),
            external_names: HashSet::new(),
            catalog_names: None,
        }
    }

    /// Re-anchors only non-overridden built-in clips around a new profile's `standing_pose`,
    /// preserving any externally loaded gesture library and catalog ordering across profile switches.
    pub fn reanchor_builtins(&mut self, standing: &[f64; NUM_JOINTS]) {
        for builtin in build_builtin_clips(standing) {
            if self.external_names.contains(&builtin.name) {
                continue;
            }
            if let Some(existing) = self.clips.iter_mut().find(|c| c.name == builtin.name) {
                *existing = builtin;
            } else {
                self.clips.push(builtin);
            }
        }
    }

    /// True once an external library or catalog has been loaded.
    pub fn has_external_catalog(&self) -> bool {
        self.catalog_names.is_some()
    }

    /// Clips exposed by `ListGestures` in canonical catalog order.
    ///
    /// When an external catalog/library is loaded, its ordered entries are returned while
    /// non-overridden built-ins (e.g. `bow`, `nod`) remain playable via `get()`.
    pub fn listed_clips(&self) -> Vec<&GestureClip> {
        if let Some(catalog) = &self.catalog_names {
            catalog.iter().filter_map(|name| self.get(name)).collect()
        } else {
            self.clips.iter().collect()
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.listed_clips()
            .into_iter()
            .map(|c| c.name.clone())
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&GestureClip> {
        self.clips.iter().find(|c| c.name == name)
    }

    pub fn upsert(&mut self, clip: GestureClip) -> Result<()> {
        clip.validate()?;
        if let Some(existing) = self.clips.iter_mut().find(|c| c.name == clip.name) {
            *existing = clip;
        } else {
            self.clips.push(clip);
        }
        Ok(())
    }

    /// Parses and atomically installs clips from a `library.json` JSON array.
    pub fn load_from_json(&mut self, library_json: &str) -> Result<usize> {
        let raw_clips: Vec<RawGestureClip> =
            serde_json::from_str(library_json).context("failed parsing gesture library JSON")?;
        if raw_clips.is_empty() {
            bail!("gesture library JSON contains no clips");
        }
        let mut parsed = Vec::with_capacity(raw_clips.len());
        let mut seen = HashSet::with_capacity(raw_clips.len());
        for raw in raw_clips {
            let keeps_wheels = parse_optional_keeps_wheels(
                raw.playback.as_deref(),
                raw.uses_wheels,
                raw.keeps_wheels,
            )
            .unwrap_or_else(|| GestureClip::wheels_move(&raw.keyframes));
            let clip = GestureClip {
                name: raw.name,
                description: raw.description.unwrap_or_default(),
                keeps_wheels,
                start_pose: raw.start_pose.unwrap_or_default(),
                end_pose: raw.end_pose.unwrap_or_default(),
                duration_ms: parse_optional_duration_ms(raw.duration_ms, raw.duration_s),
                keyframes: raw.keyframes,
            };
            clip.validate()?;
            if seen.insert(clip.name.clone()) {
                parsed.push(clip);
            } else if let Some(slot) = parsed.iter_mut().find(|c| c.name == clip.name) {
                *slot = clip;
            }
        }

        let mut loaded_names = Vec::with_capacity(parsed.len());
        for clip in parsed {
            loaded_names.push(clip.name.clone());
            self.external_names.insert(clip.name.clone());
            self.upsert(clip)?;
        }
        let count = loaded_names.len();
        self.catalog_names = Some(loaded_names);
        Ok(count)
    }

    /// Applies metadata and display ordering from a `gestures/index.json` catalog.
    pub fn apply_index_json(&mut self, index_json: &str) -> Result<usize> {
        struct IndexClipUpdate {
            name: String,
            description: Option<String>,
            duration_ms: Option<i32>,
            start_pose: Option<GesturePose>,
            end_pose: Option<GesturePose>,
            keeps_wheels: Option<bool>,
        }

        let index: RawGestureIndex =
            serde_json::from_str(index_json).context("failed parsing gesture index JSON")?;

        let mut updates = Vec::with_capacity(index.gestures.len());
        let mut listed = Vec::with_capacity(index.gestures.len());
        let mut seen = HashSet::with_capacity(index.gestures.len());

        for entry in &index.gestures {
            if entry.name.trim().is_empty() {
                bail!("gesture index entry has empty name");
            }
            if self.get(&entry.name).is_none() {
                warn!(gesture = %entry.name, "Catalog gesture is not present in loaded library; skipping");
                continue;
            }
            if !seen.insert(entry.name.clone()) {
                continue;
            }
            updates.push(IndexClipUpdate {
                name: entry.name.clone(),
                description: resolve_catalog_description(entry),
                duration_ms: parse_optional_duration_ms(entry.duration_ms, entry.duration_s),
                start_pose: entry.start_pose,
                end_pose: entry.end_pose,
                keeps_wheels: parse_optional_keeps_wheels(
                    entry.playback.as_deref(),
                    entry.uses_wheels,
                    entry.keeps_wheels,
                ),
            });
            listed.push(entry.name.clone());
        }

        if listed.is_empty() {
            bail!("gesture index matched zero loaded clips");
        }

        for upd in updates {
            if let Some(clip) = self.clips.iter_mut().find(|c| c.name == upd.name) {
                if let Some(d) = upd.description {
                    clip.description = d;
                }
                if let Some(ms) = upd.duration_ms {
                    clip.duration_ms = Some(ms);
                }
                if let Some(sp) = upd.start_pose {
                    clip.start_pose = sp;
                }
                if let Some(ep) = upd.end_pose {
                    clip.end_pose = ep;
                }
                if let Some(kw) = upd.keeps_wheels {
                    clip.keeps_wheels = kw;
                }
            }
        }
        let count = listed.len();
        self.catalog_names = Some(listed);
        Ok(count)
    }

    /// Loads `library_path` (and optional `catalog_path`) atomically, rolling back on error.
    pub fn load_from_paths(
        &mut self,
        library_path: &Path,
        catalog_path: Option<&Path>,
    ) -> Result<usize> {
        let library_text = std::fs::read_to_string(library_path).with_context(|| {
            format!("failed reading gesture library {}", library_path.display())
        })?;
        let catalog_text = match catalog_path {
            Some(p) if p.is_file() => Some(
                std::fs::read_to_string(p)
                    .with_context(|| format!("failed reading gesture index {}", p.display()))?,
            ),
            _ => None,
        };

        let mut staged = self.clone();
        let loaded = staged.load_from_json(&library_text)?;
        let count = if let Some(index_text) = catalog_text {
            staged.apply_index_json(&index_text)?
        } else {
            loaded
        };
        *self = staged;
        Ok(count)
    }

    /// Resolves `(library.json, optional index.json)` inside `dir` or `dir/gestures`.
    pub fn resolve_dir_paths(dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
        for base in [dir.to_path_buf(), dir.join("gestures")] {
            let lib = base.join("library.json");
            if lib.is_file() {
                let idx = base.join("index.json");
                return Some((lib, idx.is_file().then_some(idx)));
            }
        }
        None
    }

    /// Loads `library.json` (and optional `index.json`) from `dir` or `dir/gestures`.
    pub fn load_from_dir(&mut self, dir: &Path) -> Result<usize> {
        let Some((lib, idx)) = Self::resolve_dir_paths(dir) else {
            bail!(
                "no gesture library.json found under '{}' or '{}/gestures'",
                dir.display(),
                dir.display()
            );
        };
        self.load_from_paths(&lib, idx.as_deref())
    }
}

/// Active keyframe player matching `Gesture.doing` in `behaviour.dart`.
pub struct GesturePlayer {
    clip: GestureClip,
    kf_idx: usize,
    tick_in_kf: usize,
    segment_start: JointVec16,
}

impl GesturePlayer {
    pub fn start(clip: GestureClip, entry_pose: JointVec16) -> Self {
        let first_tick = if clip.keyframes.first().is_some_and(|k| k.counts > 0) {
            1
        } else {
            0
        };
        Self {
            clip,
            kf_idx: 0,
            tick_in_kf: first_tick,
            segment_start: entry_pose,
        }
    }

    pub fn name(&self) -> &str {
        &self.clip.name
    }

    pub fn end_pose(&self) -> GesturePose {
        self.clip.end_pose
    }

    pub fn keeps_wheels(&self) -> bool {
        self.clip.keeps_wheels
    }

    /// Returns `(pose, finished)`.
    pub fn step(&mut self) -> (JointVec16, bool) {
        if self.kf_idx >= self.clip.keyframes.len() {
            return (self.segment_start, true);
        }
        let kf = &self.clip.keyframes[self.kf_idx];
        let target = JointVec16(kf.target_pose);
        let t = if kf.counts == 0 {
            1.0
        } else {
            (self.tick_in_kf as f64 / kf.counts as f64).clamp(0.0, 1.0)
        };
        let mut blended = JointVec16::lerp(&self.segment_start, &target, t);
        if !self.clip.keeps_wheels {
            blended = blended.discard_wheels();
        }
        if self.tick_in_kf >= kf.counts {
            self.segment_start = target;
            self.kf_idx += 1;
            self.tick_in_kf = if self
                .clip
                .keyframes
                .get(self.kf_idx)
                .is_some_and(|next_kf| next_kf.counts > 0)
            {
                1
            } else {
                0
            };
            let done = self.kf_idx >= self.clip.keyframes.len();
            (blended, done)
        } else {
            self.tick_in_kf += 1;
            (blended, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STANDING: [f64; NUM_JOINTS] = [
        -0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0,
        0.0, 0.0,
    ];

    fn bundled_gestures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("data")
            .join("gestures")
    }

    #[test]
    fn loads_bundled_35_thunder_gestures_with_index_metadata() {
        let mut catalog = GestureCatalog::with_builtins(&STANDING);
        let count = catalog
            .load_from_dir(&bundled_gestures_dir())
            .expect("bundled 35-gesture library must load cleanly");
        assert_eq!(count, 35);
        assert!(catalog.has_external_catalog());
        assert_eq!(catalog.listed_clips().len(), 35);

        // Verify key clips, overridden durations, wheel flags, and end poses.
        let stand_idle = catalog.get("stand_idle").expect("stand_idle");
        assert_eq!(stand_idle.duration_ms(), 4020);
        assert!(!stand_idle.keeps_wheels);
        assert_eq!(stand_idle.end_pose, GesturePose::Standing);

        let play_bow = catalog.get("play_bow").expect("play_bow");
        assert_eq!(play_bow.description, "玩耍鞠躬");
        assert_eq!(play_bow.duration_ms(), 3220);

        // Builtin names overridden by full library clips.
        assert_eq!(catalog.get("wiggle").unwrap().duration_ms(), 4620);
        assert_eq!(catalog.get("stretch").unwrap().duration_ms(), 4820);
        assert_eq!(catalog.get("dance").unwrap().duration_ms(), 26740);

        // Legacy builtins `bow`/`nod` remain playable via get(), but are not listed beside catalog.
        assert!(catalog.get("bow").is_some());
        assert!(catalog.get("nod").is_some());
        let listed_names = catalog.names();
        assert!(!listed_names.contains(&"bow".to_string()));
        assert!(!listed_names.contains(&"nod".to_string()));
        assert!(!listed_names.contains(&"stand_up".to_string()));
        assert!(!listed_names.contains(&"wake_stand".to_string()));

        // Verify wheel-keeping clips and sitting/lying end poses.
        let wheel_clips: HashSet<&str> = ["sit", "lie_down", "sit_wait", "sit_greet", "step_back"]
            .into_iter()
            .collect();
        let grounded_end_clips: HashSet<&str> = ["sit", "lie_down", "sit_wait", "sit_greet"]
            .into_iter()
            .collect();

        for clip in catalog.listed_clips() {
            assert_eq!(clip.start_pose, GesturePose::Standing, "{}", clip.name);
            assert_eq!(
                clip.keeps_wheels,
                wheel_clips.contains(clip.name.as_str()),
                "keeps_wheels mismatch for {}",
                clip.name
            );
            let expected_grounded = grounded_end_clips.contains(clip.name.as_str());
            assert_eq!(
                clip.end_pose != GesturePose::Standing,
                expected_grounded,
                "end_pose mismatch for {}",
                clip.name
            );
            // Every leg joint across all 35 clips must stay within hardware limit (3.14 rad).
            for kf in &clip.keyframes {
                for &q in &kf.target_pose[..WHEEL_START_INDEX] {
                    assert!(
                        q.is_finite() && q.abs() <= doso_safety::DEFAULT_MAX_LEG_JOINT_RAD,
                        "clip '{}' leg joint {} exceeds limit",
                        clip.name,
                        q
                    );
                }
            }
        }
    }

    #[test]
    fn reanchor_builtins_preserves_external_library_across_profile_switches() {
        let mut catalog = GestureCatalog::with_builtins(&STANDING);
        catalog.load_from_dir(&bundled_gestures_dir()).unwrap();

        let shifted = [
            -0.10, -0.85, 1.85, 0.10, 0.85, -1.85, 0.10, 0.85, -1.85, -0.10, -0.85, 1.85, 0.0, 0.0,
            0.0, 0.0,
        ];
        catalog.reanchor_builtins(&shifted);

        assert_eq!(catalog.listed_clips().len(), 35);
        assert_eq!(catalog.get("dance").unwrap().duration_ms(), 26740);
        // Non-overridden builtin `bow` gets re-anchored to the new standing pose.
        let bow = catalog.get("bow").unwrap();
        assert!((bow.keyframes.last().unwrap().target_pose[1] - (-0.85)).abs() < 1e-9);
    }

    #[test]
    fn corrupt_library_json_rolls_back_atomically() {
        let mut catalog = GestureCatalog::with_builtins(&STANDING);
        let err = catalog.load_from_json("{not valid json").unwrap_err();
        assert!(err.to_string().contains("failed parsing"));
        assert_eq!(catalog.listed_clips().len(), 5);
        assert!(!catalog.has_external_catalog());
    }

    #[test]
    fn gesture_player_respects_keeps_wheels_and_zero_count_first_keyframe() {
        let mut catalog = GestureCatalog::with_builtins(&STANDING);
        catalog.load_from_dir(&bundled_gestures_dir()).unwrap();

        let step_back = catalog.get("step_back").unwrap().clone();
        assert!(step_back.keeps_wheels);
        let mut player = GesturePlayer::start(step_back.clone(), JointVec16(STANDING));
        let mut ticks = 0usize;
        let mut saw_wheel_motion = false;
        loop {
            let (pose, done) = player.step();
            ticks += 1;
            if pose.0[12..16].iter().any(|v| v.abs() > 0.5) {
                saw_wheel_motion = true;
            }
            if done {
                break;
            }
            assert!(ticks < 5000, "player must terminate");
        }
        assert_eq!(ticks, step_back.tick_count());
        assert!(saw_wheel_motion, "step_back must preserve wheel targets");
    }

    #[test]
    fn builtin_fallback_gestures_match_thunder_zero_at_crouch_polarity() {
        let catalog = GestureCatalog::with_builtins(&STANDING);
        // On Thunder V4 (0 rad = crouched/lying), bowing / nodding / crouching must move
        // thigh & calf closer to 0 (smaller |angle| than STANDING), never raising up.
        for name in ["bow", "nod", "stretch"] {
            let kf0 = &catalog.get(name).unwrap().keyframes[0].target_pose;
            for idx in [1usize, 2, 4, 5] {
                assert!(
                    kf0[idx].abs() < STANDING[idx].abs(),
                    "builtin '{name}' front joint {idx} moved away from 0 ({} vs standing {})",
                    kf0[idx],
                    STANDING[idx]
                );
            }
        }
        let dance_kf0 = &catalog.get("dance").unwrap().keyframes[0].target_pose;
        for idx in [1usize, 2, 4, 5, 7, 8, 10, 11] {
            assert!(
                dance_kf0[idx].abs() < STANDING[idx].abs(),
                "builtin 'dance' crouch joint {idx} must move toward 0 ({} vs standing {})",
                dance_kf0[idx],
                STANDING[idx]
            );
        }
        for clip in catalog.listed_clips() {
            for kf in &clip.keyframes {
                for &q in &kf.target_pose[..WHEEL_START_INDEX] {
                    assert!(
                        q.is_finite() && q.abs() <= doso_safety::DEFAULT_MAX_LEG_JOINT_RAD,
                        "builtin '{}' joint {} out of range",
                        clip.name,
                        q
                    );
                }
            }
        }
    }
}
