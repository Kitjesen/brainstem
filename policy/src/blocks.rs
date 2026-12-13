use std::collections::BTreeMap;
use std::fmt;

use anyhow::{bail, Context, Result};
use doso_core::{NUM_JOINTS, WHEEL_START_INDEX};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

pub const THUNDER_V4_STANDING_POSE: [f64; NUM_JOINTS] = [
    -0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0,
    0.0,
];

pub const THUNDER_V4_LOWER_LIMITS: [f64; NUM_JOINTS] = [
    -0.39, -3.12, 0.02, -0.39, 0.02, -3.12, -0.39, 0.02, -3.12, -0.39, -3.12, -3.12, -35.0, -35.0,
    -35.0, -35.0,
];

pub const THUNDER_V4_UPPER_LIMITS: [f64; NUM_JOINTS] = [
    0.39, -0.02, 3.12, 0.39, 3.12, -0.02, 0.39, 3.12, 3.12, 0.39, -0.02, 3.12, 35.0, 35.0, 35.0,
    35.0,
];

pub const CANONICAL_JOINT_NAMES: [&str; NUM_JOINTS] = [
    "FR_hip", "FR_thigh", "FR_calf", "FL_hip", "FL_thigh", "FL_calf", "RR_hip", "RR_thigh",
    "RR_calf", "RL_hip", "RL_thigh", "RL_calf", "FR_foot", "FL_foot", "RR_foot", "RL_foot",
];

pub const JOINT_ORDER_THUNDER_LEG_MAJOR: [usize; NUM_JOINTS] =
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

pub const JOINT_ORDER_ISAACLAB_JOINT_MAJOR: [usize; NUM_JOINTS] =
    [0, 3, 6, 9, 1, 4, 7, 10, 2, 5, 8, 11, 12, 13, 14, 15];

pub const JOINT_ORDER_ISAACLAB_FL_FIRST: [usize; NUM_JOINTS] =
    [3, 0, 9, 6, 4, 1, 10, 7, 5, 2, 11, 8, 13, 12, 15, 14];

pub const JOINT_ORDER_GO2_FL_FIRST_LEG_MAJOR: [usize; NUM_JOINTS] =
    [3, 4, 5, 0, 1, 2, 9, 10, 11, 6, 7, 8, 13, 12, 15, 14];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    #[default]
    Locomotion,
    Recovery,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RobotPreset {
    #[default]
    #[serde(alias = "thunder")]
    ThunderV4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JointOrderPreset {
    #[default]
    ThunderLegMajor,
    IsaaclabJointMajor,
    IsaaclabFlFirst,
    Go2FlFirstLegMajor,
}

impl JointOrderPreset {
    pub const fn to_joint_map(self) -> [usize; NUM_JOINTS] {
        match self {
            Self::ThunderLegMajor => JOINT_ORDER_THUNDER_LEG_MAJOR,
            Self::IsaaclabJointMajor => JOINT_ORDER_ISAACLAB_JOINT_MAJOR,
            Self::IsaaclabFlFirst => JOINT_ORDER_ISAACLAB_FL_FIRST,
            Self::Go2FlFirstLegMajor => JOINT_ORDER_GO2_FL_FIRST_LEG_MAJOR,
        }
    }

    pub fn from_name(name: &str) -> Result<Self> {
        match name.trim() {
            "thunder_leg_major" => Ok(Self::ThunderLegMajor),
            "isaaclab_joint_major" => Ok(Self::IsaaclabJointMajor),
            "isaaclab_fl_first" => Ok(Self::IsaaclabFlFirst),
            "go2_fl_first_leg_major" => Ok(Self::Go2FlFirstLegMajor),
            other => bail!(
                "unknown joint_order preset '{other}' (expected thunder_leg_major, isaaclab_joint_major, isaaclab_fl_first, go2_fl_first_leg_major, [usize; 16], or 16 joint names)"
            ),
        }
    }
}

pub fn canonical_joint_index(raw: &str) -> Result<usize> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let stem = lower.strip_suffix("_joint").unwrap_or(&lower);
    match stem {
        "fr_hip" => Ok(0),
        "fr_thigh" => Ok(1),
        "fr_calf" => Ok(2),
        "fl_hip" => Ok(3),
        "fl_thigh" => Ok(4),
        "fl_calf" => Ok(5),
        "rr_hip" | "hr_hip" => Ok(6),
        "rr_thigh" | "hr_thigh" => Ok(7),
        "rr_calf" | "hr_calf" => Ok(8),
        "rl_hip" | "hl_hip" => Ok(9),
        "rl_thigh" | "hl_thigh" => Ok(10),
        "rl_calf" | "hl_calf" => Ok(11),
        "fr_foot" | "fr_wheel" => Ok(12),
        "fl_foot" | "fl_wheel" => Ok(13),
        "rr_foot" | "rr_wheel" | "hr_foot" | "hr_wheel" => Ok(14),
        "rl_foot" | "rl_wheel" | "hl_foot" | "hl_wheel" => Ok(15),
        _ => bail!(
            "unknown canonical joint name '{trimmed}' (expected one of {CANONICAL_JOINT_NAMES:?})"
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JointOrderSpec {
    Preset(JointOrderPreset),
    Indices([usize; NUM_JOINTS]),
    Names(Box<[String; NUM_JOINTS]>),
}

impl JointOrderSpec {
    pub fn to_joint_map(&self) -> Result<[usize; NUM_JOINTS]> {
        let map = match self {
            Self::Preset(p) => p.to_joint_map(),
            Self::Indices(arr) => *arr,
            Self::Names(names) => {
                let mut out = [0usize; NUM_JOINTS];
                for (i, n) in names.iter().enumerate() {
                    out[i] = canonical_joint_index(n)?;
                }
                out
            }
        };
        validate_joint_permutation(&map)?;
        Ok(map)
    }
}

impl<'de> Deserialize<'de> for JointOrderSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct JointOrderVisitor;

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Elem {
            Idx(usize),
            Name(String),
        }

        impl<'de> Visitor<'de> for JointOrderVisitor {
            type Value = JointOrderSpec;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(
                    "a joint_order preset string, a 16-element index array, or 16 canonical joint names",
                )
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                JointOrderPreset::from_name(v)
                    .map(JointOrderSpec::Preset)
                    .map_err(E::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut elems = Vec::with_capacity(NUM_JOINTS);
                while let Some(item) = seq.next_element::<Elem>()? {
                    elems.push(item);
                }
                if elems.len() != NUM_JOINTS {
                    return Err(de::Error::custom(format!(
                        "joint_order sequence must have {NUM_JOINTS} entries, got {}",
                        elems.len()
                    )));
                }
                if elems.iter().all(|e| matches!(e, Elem::Idx(_))) {
                    let mut arr = [0usize; NUM_JOINTS];
                    for (i, e) in elems.into_iter().enumerate() {
                        if let Elem::Idx(v) = e {
                            arr[i] = v;
                        }
                    }
                    Ok(JointOrderSpec::Indices(arr))
                } else if elems.iter().all(|e| matches!(e, Elem::Name(_))) {
                    let names: [String; NUM_JOINTS] = elems
                        .into_iter()
                        .map(|e| match e {
                            Elem::Name(s) => s,
                            Elem::Idx(_) => unreachable!(),
                        })
                        .collect::<Vec<_>>()
                        .try_into()
                        .unwrap();
                    Ok(JointOrderSpec::Names(Box::new(names)))
                } else {
                    Err(de::Error::custom(
                        "joint_order array must contain either 16 integers or 16 joint name strings, not a mix",
                    ))
                }
            }
        }

        deserializer.deserialize_any(JointOrderVisitor)
    }
}

fn validate_joint_permutation(map: &[usize; NUM_JOINTS]) -> Result<()> {
    let mut seen = [false; NUM_JOINTS];
    for &hw in map {
        if hw >= NUM_JOINTS || seen[hw] {
            bail!("joint_order / kinematics.joint_map must be a permutation of 0..16, got {map:?}");
        }
        seen[hw] = true;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryLayout {
    FrameMajor,
    TermMajor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOrder {
    OldestFirst,
    NewestFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryPadding {
    RepeatFirst,
    Zero,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistorySpec {
    pub length: usize,
    pub layout: HistoryLayout,
    pub order: HistoryOrder,
    pub padding: HistoryPadding,
}

impl Default for HistorySpec {
    fn default() -> Self {
        Self {
            length: 1,
            layout: HistoryLayout::FrameMajor,
            order: HistoryOrder::OldestFirst,
            padding: HistoryPadding::RepeatFirst,
        }
    }
}

impl<'de> Deserialize<'de> for HistorySpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawHistorySpec {
            #[serde(default = "default_one")]
            length: usize,
            #[serde(default = "default_frame_major")]
            layout: HistoryLayout,
            #[serde(default = "default_oldest_first")]
            order: HistoryOrder,
            #[serde(default = "default_repeat_first")]
            padding: HistoryPadding,
        }

        struct HistoryVisitor;

        impl<'de> Visitor<'de> for HistoryVisitor {
            type Value = HistorySpec;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a history length integer or a { length, layout, order, padding } map")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(HistorySpec {
                    length: v as usize,
                    ..HistorySpec::default()
                })
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let raw = RawHistorySpec::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(HistorySpec {
                    length: raw.length,
                    layout: raw.layout,
                    order: raw.order,
                    padding: raw.padding,
                })
            }
        }

        deserializer.deserialize_any(HistoryVisitor)
    }
}

fn default_schema_v2() -> u32 {
    2
}
fn default_one() -> usize {
    1
}
fn default_ten() -> usize {
    10
}
fn default_frame_major() -> HistoryLayout {
    HistoryLayout::FrameMajor
}
fn default_oldest_first() -> HistoryOrder {
    HistoryOrder::OldestFirst
}
fn default_repeat_first() -> HistoryPadding {
    HistoryPadding::RepeatFirst
}
fn default_f64_one() -> f64 {
    1.0
}
fn default_accel_scale() -> f64 {
    0.1
}
fn default_tau_scale() -> f64 {
    0.05
}
fn default_vel_scales() -> [f64; 4] {
    [0.05, 0.05, 0.05, 0.05]
}
fn default_at_zero() -> String {
    "@0".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JointPosSubset {
    Legs12,
    All16ZeroWheels,
    All16,
}

/// Consolidated observation block table supporting both 1-word string shorthands
/// (`ang_vel`, `gravity`, `dof_pos_12`, `"zeros(3)"`, `"phase_clock(1.2)"`, ...)
/// and explicit `{ source: ... }` YAML maps.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ObsTerm {
    GyroRadS {
        scale: f64,
        pre_clip: Option<[f64; 2]>,
    },
    AccelMS2 {
        scale: f64,
        pre_clip: Option<[f64; 2]>,
    },
    ProjectedGravity {
        pre_clip: Option<[f64; 2]>,
    },
    GyroGravity {
        pre_clip: Option<[f64; 2]>,
    },
    QuatWxyz {
        pre_clip: Option<[f64; 2]>,
    },
    RpyRad {
        scale: f64,
        pre_clip: Option<[f64; 2]>,
    },
    VelocityCmd {
        scale: f64,
        #[serde(default)]
        scale_per_axis: Option<[f64; 3]>,
        pre_clip: Option<[f64; 2]>,
    },
    BodyHeightCmd,
    HandstandCmd,
    JoystickJumpCmd,
    JointPosRel {
        subset: JointPosSubset,
        pre_clip: Option<[f64; 2]>,
        scale: f64,
    },
    JointPosAbs {
        subset: JointPosSubset,
        pre_clip: Option<[f64; 2]>,
        scale: f64,
    },
    JointVel {
        scale_per_group: [f64; 4],
        pre_clip: Option<[f64; 2]>,
        #[serde(default)]
        legs_only: bool,
    },
    JointTau {
        scale: f64,
        pre_clip: Option<[f64; 2]>,
        #[serde(default)]
        legs_only: bool,
    },
    LastActionRaw {
        pre_clip: Option<[f64; 2]>,
        #[serde(default)]
        legs_only: bool,
    },
    Zeros {
        len: usize,
    },
    Constant {
        value: f64,
    },
    PhaseSinCos {
        period_s: f64,
    },
    MotionGoalWindow {
        num_frames: usize,
    },
    MotionAnchorOriB {
        num_frames: usize,
    },
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum MapObsTerm {
    GyroRadS {
        #[serde(default = "default_f64_one")]
        scale: f64,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    #[serde(alias = "lin_acc")]
    AccelMS2 {
        #[serde(default = "default_accel_scale")]
        scale: f64,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    ProjectedGravity {
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    GyroGravity {
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    #[serde(alias = "quat")]
    QuatWxyz {
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    #[serde(alias = "rpy")]
    RpyRad {
        #[serde(default = "default_f64_one")]
        scale: f64,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    VelocityCmd {
        #[serde(default = "default_f64_one")]
        scale: f64,
        #[serde(default)]
        scale_per_axis: Option<[f64; 3]>,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
    },
    BodyHeightCmd,
    HandstandCmd,
    JoystickJumpCmd,
    JointPosRel {
        subset: JointPosSubset,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
        #[serde(default = "default_f64_one")]
        scale: f64,
    },
    JointPosAbs {
        subset: JointPosSubset,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
        #[serde(default = "default_f64_one")]
        scale: f64,
    },
    JointVel {
        #[serde(default = "default_vel_scales")]
        scale_per_group: [f64; 4],
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
        #[serde(default)]
        legs_only: bool,
    },
    JointTau {
        #[serde(default = "default_tau_scale")]
        scale: f64,
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
        #[serde(default)]
        legs_only: bool,
    },
    LastActionRaw {
        #[serde(default)]
        pre_clip: Option<[f64; 2]>,
        #[serde(default)]
        legs_only: bool,
    },
    Zeros {
        len: usize,
    },
    Constant {
        value: f64,
    },
    PhaseSinCos {
        period_s: f64,
    },
    MotionGoalWindow {
        #[serde(default = "default_ten")]
        num_frames: usize,
    },
    MotionAnchorOriB {
        #[serde(default = "default_ten")]
        num_frames: usize,
    },
}

impl From<MapObsTerm> for ObsTerm {
    fn from(m: MapObsTerm) -> Self {
        match m {
            MapObsTerm::GyroRadS { scale, pre_clip } => Self::GyroRadS { scale, pre_clip },
            MapObsTerm::AccelMS2 { scale, pre_clip } => Self::AccelMS2 { scale, pre_clip },
            MapObsTerm::ProjectedGravity { pre_clip } => Self::ProjectedGravity { pre_clip },
            MapObsTerm::GyroGravity { pre_clip } => Self::GyroGravity { pre_clip },
            MapObsTerm::QuatWxyz { pre_clip } => Self::QuatWxyz { pre_clip },
            MapObsTerm::RpyRad { scale, pre_clip } => Self::RpyRad { scale, pre_clip },
            MapObsTerm::VelocityCmd {
                scale,
                scale_per_axis,
                pre_clip,
            } => Self::VelocityCmd {
                scale,
                scale_per_axis,
                pre_clip,
            },
            MapObsTerm::BodyHeightCmd => Self::BodyHeightCmd,
            MapObsTerm::HandstandCmd => Self::HandstandCmd,
            MapObsTerm::JoystickJumpCmd => Self::JoystickJumpCmd,
            MapObsTerm::JointPosRel {
                subset,
                pre_clip,
                scale,
            } => Self::JointPosRel {
                subset,
                pre_clip,
                scale,
            },
            MapObsTerm::JointPosAbs {
                subset,
                pre_clip,
                scale,
            } => Self::JointPosAbs {
                subset,
                pre_clip,
                scale,
            },
            MapObsTerm::JointVel {
                scale_per_group,
                pre_clip,
                legs_only,
            } => Self::JointVel {
                scale_per_group,
                pre_clip,
                legs_only,
            },
            MapObsTerm::JointTau {
                scale,
                pre_clip,
                legs_only,
            } => Self::JointTau {
                scale,
                pre_clip,
                legs_only,
            },
            MapObsTerm::LastActionRaw {
                pre_clip,
                legs_only,
            } => Self::LastActionRaw {
                pre_clip,
                legs_only,
            },
            MapObsTerm::Zeros { len } => Self::Zeros { len },
            MapObsTerm::Constant { value } => Self::Constant { value },
            MapObsTerm::PhaseSinCos { period_s } => Self::PhaseSinCos { period_s },
            MapObsTerm::MotionGoalWindow { num_frames } => Self::MotionGoalWindow { num_frames },
            MapObsTerm::MotionAnchorOriB { num_frames } => Self::MotionAnchorOriB { num_frames },
        }
    }
}

impl ObsTerm {
    pub fn from_shorthand_str(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if let Some(arg) = parse_fn_arg(s, "zeros") {
            let len: usize = arg
                .parse()
                .with_context(|| format!("invalid integer N in '{s}'"))?;
            if len == 0 {
                bail!("zeros(N) requires N >= 1, got '{s}'");
            }
            return Ok(Self::Zeros { len });
        }
        if let Some(arg) = parse_fn_arg(s, "const") {
            let value: f64 = arg
                .parse()
                .with_context(|| format!("invalid float V in '{s}'"))?;
            if !value.is_finite() {
                bail!("const(V) requires finite float, got '{s}'");
            }
            return Ok(Self::Constant { value });
        }
        if let Some(arg) = parse_fn_arg(s, "phase_clock") {
            let period_s: f64 = arg
                .parse()
                .with_context(|| format!("invalid float period P in '{s}'"))?;
            if !period_s.is_finite() || period_s <= 0.0 {
                bail!("phase_clock(P) requires positive finite period_s, got '{s}'");
            }
            return Ok(Self::PhaseSinCos { period_s });
        }

        match s {
            "ang_vel" => Ok(Self::GyroRadS {
                scale: 0.25,
                pre_clip: None,
            }),
            "lin_acc" => Ok(Self::AccelMS2 {
                scale: 0.1,
                pre_clip: None,
            }),
            "gravity" => Ok(Self::ProjectedGravity { pre_clip: None }),
            "gyro_gravity" => Ok(Self::GyroGravity { pre_clip: None }),
            "quat" => Ok(Self::QuatWxyz { pre_clip: None }),
            "rpy" => Ok(Self::RpyRad {
                scale: 1.0,
                pre_clip: None,
            }),
            "cmd_vel" => Ok(Self::VelocityCmd {
                scale: 1.0,
                scale_per_axis: None,
                pre_clip: None,
            }),
            "cmd_height" => Ok(Self::BodyHeightCmd),
            "cmd_handstand" => Ok(Self::HandstandCmd),
            "cmd_joystick_jump" => Ok(Self::JoystickJumpCmd),
            "motion_goal_window" => Ok(Self::MotionGoalWindow { num_frames: 10 }),
            "motion_anchor_ori_b" => Ok(Self::MotionAnchorOriB { num_frames: 10 }),
            "dof_pos_12" => Ok(Self::JointPosRel {
                subset: JointPosSubset::Legs12,
                pre_clip: None,
                scale: 1.0,
            }),
            "dof_pos_16" => Ok(Self::JointPosRel {
                subset: JointPosSubset::All16,
                pre_clip: None,
                scale: 1.0,
            }),
            "dof_pos_16_zero_wheels" => Ok(Self::JointPosRel {
                subset: JointPosSubset::All16ZeroWheels,
                pre_clip: None,
                scale: 1.0,
            }),
            "dof_pos_abs_12" => Ok(Self::JointPosAbs {
                subset: JointPosSubset::Legs12,
                pre_clip: None,
                scale: 1.0,
            }),
            "dof_pos_abs_16" => Ok(Self::JointPosAbs {
                subset: JointPosSubset::All16,
                pre_clip: None,
                scale: 1.0,
            }),
            "dof_pos_abs_16_zero_wheels" => Ok(Self::JointPosAbs {
                subset: JointPosSubset::All16ZeroWheels,
                pre_clip: None,
                scale: 1.0,
            }),
            "dof_vel_16" => Ok(Self::JointVel {
                scale_per_group: [0.05; 4],
                pre_clip: None,
                legs_only: false,
            }),
            "dof_vel_12" => Ok(Self::JointVel {
                scale_per_group: [0.05; 4],
                pre_clip: None,
                legs_only: true,
            }),
            "dof_tau_16" => Ok(Self::JointTau {
                scale: 0.05,
                pre_clip: None,
                legs_only: false,
            }),
            "dof_tau_12" => Ok(Self::JointTau {
                scale: 0.05,
                pre_clip: None,
                legs_only: true,
            }),
            "last_action" | "last_action_16" => Ok(Self::LastActionRaw {
                pre_clip: None,
                legs_only: false,
            }),
            "last_action_12" => Ok(Self::LastActionRaw {
                pre_clip: None,
                legs_only: true,
            }),
            other => bail!(
                "unknown observation block shorthand '{other}' (expected ang_vel, lin_acc, gravity, gyro_gravity, quat, rpy, cmd_vel, cmd_height, cmd_handstand, motion_goal_window, motion_anchor_ori_b, dof_pos_12/16/16_zero_wheels, dof_pos_abs_12/16, dof_vel_16/12, dof_tau_16/12, last_action/last_action_12, zeros(N), const(V), or phase_clock(P))"
            ),
        }
    }

    pub const fn width(&self) -> usize {
        match self {
            Self::GyroRadS { .. }
            | Self::AccelMS2 { .. }
            | Self::ProjectedGravity { .. }
            | Self::GyroGravity { .. }
            | Self::RpyRad { .. }
            | Self::VelocityCmd { .. } => 3,
            Self::QuatWxyz { .. } => 4,
            Self::JoystickJumpCmd => 5,
            Self::BodyHeightCmd | Self::HandstandCmd | Self::Constant { .. } => 1,
            Self::JointPosRel { subset, .. } | Self::JointPosAbs { subset, .. } => match subset {
                JointPosSubset::Legs12 => 12,
                JointPosSubset::All16ZeroWheels | JointPosSubset::All16 => 16,
            },
            Self::JointVel { legs_only, .. }
            | Self::JointTau { legs_only, .. }
            | Self::LastActionRaw { legs_only, .. } => {
                if *legs_only {
                    12
                } else {
                    16
                }
            }
            Self::Zeros { len } => *len,
            Self::PhaseSinCos { .. } => 2,
            Self::MotionGoalWindow { num_frames } => *num_frames * (NUM_JOINTS * 2),
            Self::MotionAnchorOriB { num_frames } => *num_frames * 6,
        }
    }

    pub fn block_label(&self) -> String {
        let name = match self {
            Self::GyroRadS { .. } => "ang_vel".to_string(),
            Self::AccelMS2 { .. } => "lin_acc".to_string(),
            Self::ProjectedGravity { .. } => "gravity".to_string(),
            Self::GyroGravity { .. } => "gyro_gravity".to_string(),
            Self::QuatWxyz { .. } => "quat".to_string(),
            Self::RpyRad { .. } => "rpy".to_string(),
            Self::VelocityCmd { .. } => "cmd_vel".to_string(),
            Self::BodyHeightCmd => "cmd_height".to_string(),
            Self::HandstandCmd => "cmd_handstand".to_string(),
            Self::JoystickJumpCmd => "cmd_joystick_jump".to_string(),
            Self::MotionGoalWindow { .. } => "motion_goal_window".to_string(),
            Self::MotionAnchorOriB { .. } => "motion_anchor_ori_b".to_string(),
            Self::JointPosRel { subset, .. } => match subset {
                JointPosSubset::Legs12 => "dof_pos_12".to_string(),
                JointPosSubset::All16 => "dof_pos_16".to_string(),
                JointPosSubset::All16ZeroWheels => "dof_pos_16_zero_wheels".to_string(),
            },
            Self::JointPosAbs { subset, .. } => match subset {
                JointPosSubset::Legs12 => "dof_pos_abs_12".to_string(),
                JointPosSubset::All16 => "dof_pos_abs_16".to_string(),
                JointPosSubset::All16ZeroWheels => "dof_pos_abs_16_zero_wheels".to_string(),
            },
            Self::JointVel { legs_only, .. } => {
                if *legs_only {
                    "dof_vel_12".to_string()
                } else {
                    "dof_vel_16".to_string()
                }
            }
            Self::JointTau { legs_only, .. } => {
                if *legs_only {
                    "dof_tau_12".to_string()
                } else {
                    "dof_tau_16".to_string()
                }
            }
            Self::LastActionRaw { legs_only, .. } => {
                if *legs_only {
                    "last_action_12".to_string()
                } else {
                    "last_action".to_string()
                }
            }
            Self::Zeros { len } => format!("zeros({len})"),
            Self::Constant { value } => format!("const({value})"),
            Self::PhaseSinCos { period_s } => format!("phase_clock({period_s})"),
        };
        format!("{name}:{}", self.width())
    }
}

fn parse_fn_arg<'a>(s: &'a str, fn_name: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(fn_name)?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inner.trim())
}

impl<'de> Deserialize<'de> for ObsTerm {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ObsTermVisitor;

        impl<'de> Visitor<'de> for ObsTermVisitor {
            type Value = ObsTerm;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an observation shorthand string or a { source: ... } map")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                ObsTerm::from_shorthand_str(v).map_err(E::custom)
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mapped = MapObsTerm::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(ObsTerm::from(mapped))
            }
        }

        deserializer.deserialize_any(ObsTermVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputTensorSpec {
    #[serde(default = "default_at_zero")]
    pub tensor: String,
    #[serde(default)]
    pub history: HistorySpec,
    #[serde(default)]
    pub clip: Option<[f64; 2]>,
    #[serde(alias = "obs")]
    pub terms: Vec<ObsTerm>,
    #[serde(default, alias = "tail_obs")]
    pub tail_terms: Vec<ObsTerm>,
}

impl InputTensorSpec {
    pub fn single_frame_dim(&self) -> usize {
        self.terms.iter().map(ObsTerm::width).sum()
    }

    pub fn tail_dim(&self) -> usize {
        self.tail_terms.iter().map(ObsTerm::width).sum()
    }

    pub fn total_dim(&self) -> usize {
        self.single_frame_dim() * self.history.length + self.tail_dim()
    }

    pub fn dim_breakdown(&self) -> String {
        let blocks: Vec<String> = self.terms.iter().map(ObsTerm::block_label).collect();
        let single = self.single_frame_dim();
        let tail = self.tail_dim();
        let tail_blocks: Vec<String> = self.tail_terms.iter().map(ObsTerm::block_label).collect();
        if self.history.length == 1 && tail == 0 {
            format!("single_frame={single} [{}]", blocks.join(" + "))
        } else if tail == 0 {
            format!(
                "history={} * single_frame={single} [{}] = {}",
                self.history.length,
                blocks.join(" + "),
                self.total_dim()
            )
        } else {
            format!(
                "history={} * single_frame={single} [{}] + tail={tail} [{}] = {}",
                self.history.length,
                blocks.join(" + "),
                tail_blocks.join(" + "),
                self.total_dim()
            )
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelFileSpec {
    pub file: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default = "default_step_dt")]
    pub step_dt_s: f64,
}

impl<'de> Deserialize<'de> for ModelFileSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawModelFileSpec {
            file: String,
            #[serde(default)]
            sha256: Option<String>,
            #[serde(default = "default_step_dt")]
            step_dt_s: f64,
        }

        struct ModelVisitor;

        impl<'de> Visitor<'de> for ModelVisitor {
            type Value = ModelFileSpec;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a model file path string or a { file, sha256, step_dt_s } map")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(ModelFileSpec {
                    file: v.to_string(),
                    sha256: None,
                    step_dt_s: default_step_dt(),
                })
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let raw =
                    RawModelFileSpec::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(ModelFileSpec {
                    file: raw.file,
                    sha256: raw.sha256,
                    step_dt_s: raw.step_dt_s,
                })
            }
        }

        deserializer.deserialize_any(ModelVisitor)
    }
}

fn default_step_dt() -> f64 {
    0.02
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KinematicsSpec {
    #[serde(default = "identity_joint_map")]
    pub joint_map: [usize; NUM_JOINTS],
    #[serde(default = "thunder_v4_standing_pose")]
    pub standing_pose: [f64; NUM_JOINTS],
    #[serde(default = "zero_pose")]
    pub sitting_pose: [f64; NUM_JOINTS],
    #[serde(default = "default_counts_150")]
    pub stand_up_counts: usize,
    #[serde(default = "default_counts_150")]
    pub sit_down_counts: usize,
}

impl Default for KinematicsSpec {
    fn default() -> Self {
        Self {
            joint_map: JOINT_ORDER_THUNDER_LEG_MAJOR,
            standing_pose: THUNDER_V4_STANDING_POSE,
            sitting_pose: [0.0; NUM_JOINTS],
            stand_up_counts: 150,
            sit_down_counts: 150,
        }
    }
}

fn identity_joint_map() -> [usize; NUM_JOINTS] {
    JOINT_ORDER_THUNDER_LEG_MAJOR
}
fn thunder_v4_standing_pose() -> [f64; NUM_JOINTS] {
    THUNDER_V4_STANDING_POSE
}
fn thunder_v4_lower_limits() -> [f64; NUM_JOINTS] {
    THUNDER_V4_LOWER_LIMITS
}
fn thunder_v4_upper_limits() -> [f64; NUM_JOINTS] {
    THUNDER_V4_UPPER_LIMITS
}
fn zero_pose() -> [f64; NUM_JOINTS] {
    [0.0; NUM_JOINTS]
}
fn default_counts_150() -> usize {
    150
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputTensorSpec {
    #[serde(default = "default_at_zero")]
    pub action_tensor: String,
    #[serde(default)]
    pub aux_tensors: Vec<String>,
}

impl Default for OutputTensorSpec {
    fn default() -> Self {
        Self {
            action_tensor: default_at_zero(),
            aux_tensors: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionDecodeSpec {
    #[serde(alias = "scale")]
    pub scale_per_group: [f64; 4],
    #[serde(default)]
    pub raw_clip: Option<[f64; 2]>,
    #[serde(default)]
    pub max_abs_raw_guard: Option<f64>,
    #[serde(default = "thunder_v4_lower_limits")]
    pub lower_limits: [f64; NUM_JOINTS],
    #[serde(default = "thunder_v4_upper_limits")]
    pub upper_limits: [f64; NUM_JOINTS],
    #[serde(default)]
    pub leg_rate_limit_rad_s: Option<f64>,
    #[serde(default)]
    pub force_zero_wheel_on_stop: bool,
    #[serde(default)]
    pub zero_command_wheel_history: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GainsSpec {
    pub infer_kp: [f64; NUM_JOINTS],
    pub infer_kd: [f64; NUM_JOINTS],
    pub stand_kp: [f64; NUM_JOINTS],
    pub stand_kd: [f64; NUM_JOINTS],
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GainVectorInput {
    Full([f64; NUM_JOINTS]),
    Roles {
        hip: f64,
        thigh: f64,
        calf: f64,
        #[serde(default)]
        wheel: Option<f64>,
    },
}

impl GainVectorInput {
    fn expand(self, default_wheel: f64) -> [f64; NUM_JOINTS] {
        match self {
            Self::Full(arr) => arr,
            Self::Roles {
                hip,
                thigh,
                calf,
                wheel,
            } => {
                let w = wheel.unwrap_or(default_wheel);
                [
                    hip, thigh, calf, hip, thigh, calf, hip, thigh, calf, hip, thigh, calf, w, w,
                    w, w,
                ]
            }
        }
    }
}

impl<'de> Deserialize<'de> for GainsSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawGainsSpec {
            #[serde(default, alias = "kp")]
            infer_kp: Option<GainVectorInput>,
            #[serde(default, alias = "kd")]
            infer_kd: Option<GainVectorInput>,
            #[serde(default)]
            stand_kp: Option<GainVectorInput>,
            #[serde(default)]
            stand_kd: Option<GainVectorInput>,
        }

        let raw = RawGainsSpec::deserialize(deserializer)?;
        let infer_kp = raw
            .infer_kp
            .ok_or_else(|| de::Error::missing_field("kp / infer_kp"))?
            .expand(0.0);
        let infer_kd = raw
            .infer_kd
            .ok_or_else(|| de::Error::missing_field("kd / infer_kd"))?
            .expand(1.0);
        let stand_kp = raw
            .stand_kp
            .map_or_else(default_stand_kp, |g| g.expand(0.0));
        let stand_kd = raw
            .stand_kd
            .map_or_else(default_stand_kd, |g| g.expand(1.0));
        Ok(GainsSpec {
            infer_kp,
            infer_kd,
            stand_kp,
            stand_kd,
        })
    }
}

fn default_stand_kp() -> [f64; NUM_JOINTS] {
    [
        200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 0.0,
        0.0, 0.0, 0.0,
    ]
}
fn default_stand_kd() -> [f64; NUM_JOINTS] {
    [
        8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 5.0, 5.0, 5.0, 5.0,
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HeightVelocityEnvelopeSpec {
    /// Heights at or below this value clamp lateral `vy` strictly to `0.0 m/s`.
    #[serde(default = "default_bh_vy_zero_end_m")]
    pub vy_zero_end_m: f64,
    /// Intermediate height where lateral `vy` reaches `vy_mid_ratio * base_vy_max`.
    #[serde(default = "default_bh_vy_mid_m")]
    pub vy_mid_m: f64,
    /// Fraction of base `vy_max` unlocked at `vy_mid_m` (e.g. `0.625` -> `0.50 m/s` for `0.80 m/s` max).
    #[serde(default = "default_bh_vy_mid_ratio")]
    pub vy_mid_ratio: f64,
    /// Heights at or above this value unlock full `vy_max`.
    #[serde(default = "default_bh_vy_full_m")]
    pub vy_full_m: f64,
    /// Low-stance height at or below which `low_vx_max` / `low_yaw_max` reach their floor.
    #[serde(default = "default_bh_low_floor_m")]
    pub low_stance_floor_m: f64,
    /// Height above which low-stance `vx` / `yaw` attenuation ends.
    #[serde(default = "default_bh_low_end_m")]
    pub low_stance_end_m: f64,
    /// Optional forward/reverse `vx` cap (m/s) when slammed at or below `low_stance_floor_m`.
    #[serde(default)]
    pub low_vx_max: Option<f64>,
    /// Optional `yaw` cap (rad/s) when slammed at or below `low_stance_floor_m`.
    #[serde(default)]
    pub low_yaw_max: Option<f64>,
}

fn default_bh_vy_zero_end_m() -> f64 {
    0.18
}
fn default_bh_vy_mid_m() -> f64 {
    0.22
}
fn default_bh_vy_mid_ratio() -> f64 {
    0.625
}
fn default_bh_vy_full_m() -> f64 {
    0.34
}
fn default_bh_low_floor_m() -> f64 {
    0.12
}
fn default_bh_low_end_m() -> f64 {
    0.22
}

impl Default for HeightVelocityEnvelopeSpec {
    fn default() -> Self {
        Self {
            vy_zero_end_m: default_bh_vy_zero_end_m(),
            vy_mid_m: default_bh_vy_mid_m(),
            vy_mid_ratio: default_bh_vy_mid_ratio(),
            vy_full_m: default_bh_vy_full_m(),
            low_stance_floor_m: default_bh_low_floor_m(),
            low_stance_end_m: default_bh_low_end_m(),
            low_vx_max: None,
            low_yaw_max: None,
        }
    }
}

impl HeightVelocityEnvelopeSpec {
    #[inline]
    pub fn vy_cap_at_height(&self, height_m: f64, base_vy_max: f64) -> f64 {
        let base = if base_vy_max.is_finite() {
            base_vy_max.max(0.0)
        } else {
            0.0
        };
        if base <= 0.0 || !height_m.is_finite() || height_m <= self.vy_zero_end_m {
            return 0.0;
        }
        if height_m >= self.vy_full_m {
            return base;
        }
        if height_m <= self.vy_mid_m {
            let span = (self.vy_mid_m - self.vy_zero_end_m).max(1e-6);
            let t = ((height_m - self.vy_zero_end_m) / span).clamp(0.0, 1.0);
            base * self.vy_mid_ratio * t
        } else {
            let span = (self.vy_full_m - self.vy_mid_m).max(1e-6);
            let t = ((height_m - self.vy_mid_m) / span).clamp(0.0, 1.0);
            base * (self.vy_mid_ratio + (1.0 - self.vy_mid_ratio) * t)
        }
    }

    #[inline]
    fn blend_low_cap(&self, height_m: f64, base_max: f64, low_cap: Option<f64>) -> f64 {
        let base = if base_max.is_finite() {
            base_max.max(0.0)
        } else {
            0.0
        };
        let Some(cap) = low_cap.filter(|c| c.is_finite() && *c >= 0.0) else {
            return base;
        };
        let floor_val = base.min(cap);
        if !height_m.is_finite() || height_m <= self.low_stance_floor_m {
            return floor_val;
        }
        if height_m >= self.low_stance_end_m {
            return base;
        }
        let span = (self.low_stance_end_m - self.low_stance_floor_m).max(1e-6);
        let t = ((height_m - self.low_stance_floor_m) / span).clamp(0.0, 1.0);
        floor_val + t * (base - floor_val)
    }

    #[inline]
    pub fn vx_cap_at_height(&self, height_m: f64, base_vx_max: f64) -> f64 {
        self.blend_low_cap(height_m, base_vx_max, self.low_vx_max)
    }

    #[inline]
    pub fn yaw_cap_at_height(&self, height_m: f64, base_yaw_max: f64) -> f64 {
        self.blend_low_cap(height_m, base_yaw_max, self.low_yaw_max)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BodyHeightSpec {
    pub default_m: f64,
    pub min_m: f64,
    pub max_m: f64,
    /// Optional explicit standard standing dock height used for SitDown / profile-switch
    /// handover. Decouples nominal standing (e.g. `0.46 m`) from stretched `max_m` (e.g. `0.52 m`).
    /// Defaults to `default_m` when omitted.
    #[serde(default)]
    pub dock_height_m: Option<f64>,
    pub rate_mps: f64,
    #[serde(default = "default_handover_100")]
    pub handover_frames: usize,
    /// Optional height-staged velocity attenuation envelope (e.g. slammed `vy=0` below 0.18 m,
    /// smooth lateral stepping ramp above 0.18 m, and low-stance `vx`/`yaw` protection).
    #[serde(default)]
    pub velocity_envelope: Option<HeightVelocityEnvelopeSpec>,
}

impl BodyHeightSpec {
    #[inline]
    pub fn resolved_dock_height_m(&self) -> f64 {
        self.dock_height_m
            .unwrap_or(self.default_m)
            .clamp(self.min_m, self.max_m)
    }
}

fn default_handover_100() -> usize {
    100
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CommandLimitsSpec {
    #[serde(default = "default_f64_one")]
    pub vx_max: f64,
    /// Optional asymmetric backward (`vx < 0`) speed ceiling (positive magnitude, m/s) for `SpeedMode::Normal`.
    /// When omitted, backward speed uses `vx_max` symmetrically.
    #[serde(default)]
    pub vx_reverse_max: Option<f64>,
    #[serde(default = "default_f64_one")]
    pub vy_max: f64,
    #[serde(default = "default_f64_one")]
    pub yaw_max: f64,
    /// Optional per-axis ceiling for `SpeedMode::High`.
    /// When omitted, `SpeedMode::High` stays strictly within `vx_max` / `vy_max` / `yaw_max`.
    #[serde(default)]
    pub high_vx_max: Option<f64>,
    /// Optional asymmetric backward (`vx < 0`) speed ceiling (positive magnitude, m/s) for `SpeedMode::High`.
    #[serde(default)]
    pub high_vx_reverse_max: Option<f64>,
    #[serde(default)]
    pub high_vy_max: Option<f64>,
    #[serde(default)]
    pub high_yaw_max: Option<f64>,
    #[serde(default)]
    pub forward_min: f64,
    #[serde(default = "default_lateral_min")]
    pub lateral_min: f64,
    #[serde(default = "default_yaw_min")]
    pub yaw_min: f64,
}

impl CommandLimitsSpec {
    /// Returns `(vx_max, vy_max, yaw_max)` bound strictly to this policy's declared limits.
    #[inline]
    pub fn effective_limits(&self, high_speed: bool) -> (f64, f64, f64) {
        if high_speed {
            (
                self.high_vx_max.unwrap_or(self.vx_max),
                self.high_vy_max.unwrap_or(self.vy_max),
                self.high_yaw_max.unwrap_or(self.yaw_max),
            )
        } else {
            (self.vx_max, self.vy_max, self.yaw_max)
        }
    }

    /// Returns the positive backward (`vx < 0`) speed ceiling for the selected speed mode,
    /// clamped never to exceed the forward `vx_max` ceiling.
    #[inline]
    pub fn effective_vx_reverse_max(&self, high_speed: bool) -> f64 {
        let (fwd_max, _, _) = self.effective_limits(high_speed);
        let raw = if high_speed {
            self.high_vx_reverse_max
                .or(self.vx_reverse_max)
                .unwrap_or(fwd_max)
        } else {
            self.vx_reverse_max.unwrap_or(fwd_max)
        };
        if raw.is_finite() && raw >= 0.0 {
            raw.min(fwd_max.max(0.0))
        } else {
            fwd_max.max(0.0)
        }
    }
}

fn default_lateral_min() -> f64 {
    0.30
}

fn default_yaw_min() -> f64 {
    0.40
}

impl Default for CommandLimitsSpec {
    fn default() -> Self {
        Self {
            vx_max: 1.0,
            vx_reverse_max: None,
            vy_max: 1.0,
            yaw_max: 1.0,
            high_vx_max: None,
            high_vx_reverse_max: None,
            high_vy_max: None,
            high_yaw_max: None,
            forward_min: 0.0,
            lateral_min: 0.30,
            yaw_min: 0.40,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HandstandSpec {
    #[serde(default = "default_hs_max_abs_gy")]
    pub max_abs_gravity_y: f64,
    #[serde(default = "default_hs_min_gx")]
    pub min_gravity_x: f64,
    #[serde(default = "default_hs_max_gz")]
    pub max_gravity_z: f64,
    #[serde(default = "default_f64_one")]
    pub right_stick_yaw_gain: f64,
    /// Optional explicit Pose D' (`handstand=1`) yaw speed ceiling in rad/s.
    /// When omitted on v3.0+ policies (`yaw_max >= 9.0`, `1.0 < right_stick_yaw_gain <= 1.5`),
    /// BrainStem derives `(yaw_max * right_stick_yaw_gain).min(12.0)` (e.g. `9.5 * 1.25 = 11.875 rad/s`).
    #[serde(default)]
    pub handstand_yaw_max: Option<f64>,
    /// Smooth `wz` ramp duration (seconds to sweep `0 -> yaw_max`) that shaves hard-step T2
    /// and landing-to-spin power peaks (`1.5–1.95 kW`). Set `0.0` to disable ramping.
    #[serde(default = "default_hs_yaw_ramp_s")]
    pub yaw_ramp_s: f64,
}

fn default_hs_max_abs_gy() -> f64 {
    0.65
}
fn default_hs_min_gx() -> f64 {
    -0.55
}
fn default_hs_max_gz() -> f64 {
    0.45
}
fn default_hs_yaw_ramp_s() -> f64 {
    0.35
}

impl Default for HandstandSpec {
    fn default() -> Self {
        Self {
            max_abs_gravity_y: default_hs_max_abs_gy(),
            min_gravity_x: default_hs_min_gx(),
            max_gravity_z: default_hs_max_gz(),
            right_stick_yaw_gain: 1.0,
            handstand_yaw_max: None,
            yaw_ramp_s: default_hs_yaw_ramp_s(),
        }
    }
}

fn default_jump_max_abs_gy() -> f64 {
    0.75
}
fn default_jump_min_upright() -> f64 {
    0.70
}
fn default_jump_total_steps() -> usize {
    165
}
fn default_jump_blend_steps() -> usize {
    35
}
fn default_jump_stride() -> usize {
    5
}
fn default_jump_wheel_kp() -> f64 {
    17.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostureClipSpec {
    pub total_policy_steps: usize,
    #[serde(default = "default_posture_blend_steps")]
    pub blend_steps: usize,
    pub ref_joint_pos: Vec<[f64; NUM_JOINTS]>,
    pub ref_joint_vel: Vec<[f64; NUM_JOINTS]>,
    #[serde(default)]
    pub target_is_sit: bool,
    #[serde(default)]
    pub target_is_elbow: bool,
}

fn default_posture_blend_steps() -> usize {
    15
}
fn default_posture_wheel_kp() -> f64 {
    35.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostureTransitionsSpec {
    #[serde(default = "default_ten")]
    pub num_goal_frames: usize,
    #[serde(default = "default_jump_stride")]
    pub goal_frame_stride: usize,
    #[serde(default = "default_posture_wheel_kp")]
    pub wheel_virtual_kp: f64,
    pub clips: BTreeMap<String, PostureClipSpec>,
}

impl PostureTransitionsSpec {
    pub fn clip_index(&self, name: &str) -> Option<usize> {
        self.clips.keys().position(|k| k == name)
    }

    pub fn clip_by_index(&self, idx: usize) -> Option<(&str, &PostureClipSpec)> {
        self.clips.iter().nth(idx).map(|(k, v)| (k.as_str(), v))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MotionJumpSpec {
    #[serde(default = "default_ten")]
    pub num_goal_frames: usize,
    #[serde(default = "default_jump_stride")]
    pub goal_frame_stride: usize,
    #[serde(default = "default_jump_total_steps")]
    pub total_policy_steps: usize,
    #[serde(default = "default_jump_blend_steps")]
    pub blend_steps: usize,
    #[serde(default = "default_jump_wheel_kp")]
    pub wheel_virtual_kp: f64,
    #[serde(default = "default_jump_max_abs_gy")]
    pub max_abs_gravity_y: f64,
    #[serde(default = "default_jump_min_upright")]
    pub landing_min_upright_cos: f64,
    pub ref_joint_pos: Vec<[f64; NUM_JOINTS]>,
    pub ref_joint_vel: Vec<[f64; NUM_JOINTS]>,
    pub ref_root_quat_w: Vec<[f64; 4]>,
}

fn default_jj_duration_s() -> f64 {
    1.60
}
fn default_jj_max_dx_m() -> f64 {
    0.70
}
fn default_jj_max_dy_m() -> f64 {
    0.45
}
fn default_jj_cooldown_s() -> f64 {
    1.50
}
fn default_jj_entry_settle_ticks() -> usize {
    25
}
fn default_jj_min_upright_cos() -> f64 {
    0.90
}
fn default_jj_max_abs_roll_gy() -> f64 {
    0.22
}
fn default_jj_regen_power_cap_w() -> f64 {
    1_050.0
}
fn default_jj_regen_joint_cap_w() -> f64 {
    350.0
}
fn default_jj_landing_kp() -> [f64; 3] {
    [68.0, 44.0, 44.0]
}
fn default_jj_landing_kd() -> [f64; 3] {
    [8.5, 9.8, 9.8]
}
fn default_jj_landing_phase_window() -> [f64; 4] {
    [0.34, 0.42, 0.58, 0.74]
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct JoystickJumpSpec {
    #[serde(default = "default_jj_duration_s")]
    pub duration_s: f64,
    #[serde(default = "default_jj_max_dx_m")]
    pub max_dx_m: f64,
    #[serde(default = "default_jj_max_dy_m")]
    pub max_dy_m: f64,
    #[serde(default = "default_jj_cooldown_s")]
    pub cooldown_s: f64,
    #[serde(default = "default_jj_entry_settle_ticks")]
    pub entry_settle_ticks: usize,
    #[serde(default = "default_jj_min_upright_cos")]
    pub min_upright_cos: f64,
    #[serde(default = "default_jj_max_abs_roll_gy")]
    pub max_abs_roll_gy: f64,
    #[serde(default)]
    pub rolling_cruise: bool,
    #[serde(default)]
    pub dynamic_landing_impedance: bool,
    /// Target landing `[hip, thigh, calf]` Kp during the soft-landing window when
    /// `dynamic_landing_impedance` is enabled. Defaults to `[68.0, 44.0, 44.0]`.
    #[serde(default = "default_jj_landing_kp")]
    pub landing_kp: [f64; 3],
    /// Target landing `[hip, thigh, calf]` Kd during the soft-landing window when
    /// `dynamic_landing_impedance` is enabled. Defaults to `[8.5, 9.8, 9.8]`.
    #[serde(default = "default_jj_landing_kd")]
    pub landing_kd: [f64; 3],
    /// Normalized jump phase window `[ramp_in_start, hold_start, hold_end, ramp_out_end]`
    /// for dynamic landing impedance. Defaults to `[0.34, 0.42, 0.58, 0.74]`.
    #[serde(default = "default_jj_landing_phase_window")]
    pub landing_phase_window: [f64; 4],
    #[serde(default)]
    pub axis_torque_caps_nm: Option<[f64; 3]>,
    /// Total 200Hz mechanical regenerative braking cap (W). Defaults to 1,050 W for legacy policies.
    #[serde(default = "default_jj_regen_power_cap_w")]
    pub regen_power_cap_w: f64,
    /// Per-motor 200Hz mechanical regenerative braking cap (W). Defaults to 350 W for legacy policies.
    #[serde(default = "default_jj_regen_joint_cap_w")]
    pub regen_joint_cap_w: f64,
    /// Optional total 200Hz mechanical motoring power cap (W) to hard-lock battery takeoff current
    /// (e.g. 1,400 W ≈ 35 A or 1,200 W ≈ 30 A at 50 V / 80% drive efficiency).
    #[serde(default)]
    pub motor_power_cap_w: Option<f64>,
}

impl JoystickJumpSpec {
    pub fn is_rolling_cruise(&self) -> bool {
        self.rolling_cruise
    }
}

impl Default for JoystickJumpSpec {
    fn default() -> Self {
        Self {
            duration_s: default_jj_duration_s(),
            max_dx_m: default_jj_max_dx_m(),
            max_dy_m: default_jj_max_dy_m(),
            cooldown_s: default_jj_cooldown_s(),
            entry_settle_ticks: default_jj_entry_settle_ticks(),
            min_upright_cos: default_jj_min_upright_cos(),
            max_abs_roll_gy: default_jj_max_abs_roll_gy(),
            rolling_cruise: false,
            dynamic_landing_impedance: false,
            landing_kp: default_jj_landing_kp(),
            landing_kd: default_jj_landing_kd(),
            landing_phase_window: default_jj_landing_phase_window(),
            axis_torque_caps_nm: None,
            regen_power_cap_w: default_jj_regen_power_cap_w(),
            regen_joint_cap_w: default_jj_regen_joint_cap_w(),
            motor_power_cap_w: None,
        }
    }
}

fn default_climb_max_abs_gy() -> f64 {
    0.55
}
fn default_climb_max_gz() -> f64 {
    0.35
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClimbSpec {
    #[serde(default = "default_climb_max_abs_gy")]
    pub max_abs_gravity_y: f64,
    /// Maximum allowed `projected_gravity.z` (default `+0.35` clears ~110 deg nose-up ascent
    /// and nose-down descent on 80-150 cm high platforms while still tripping on full inversion).
    #[serde(default = "default_climb_max_gz")]
    pub max_gravity_z: f64,
}

impl Default for ClimbSpec {
    fn default() -> Self {
        Self {
            max_abs_gravity_y: default_climb_max_abs_gy(),
            max_gravity_z: default_climb_max_gz(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapabilitiesSpec {
    #[serde(default)]
    pub body_height: Option<BodyHeightSpec>,
    #[serde(default)]
    pub handstand: Option<HandstandSpec>,
    #[serde(default)]
    pub climb: Option<ClimbSpec>,
    #[serde(default)]
    pub motion_jump: Option<MotionJumpSpec>,
    #[serde(default)]
    pub posture_transitions: Option<PostureTransitionsSpec>,
    #[serde(default)]
    pub joystick_jump: Option<JoystickJumpSpec>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PolicyManifest {
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub kind: PolicyKind,
    #[serde(default)]
    pub robot: Option<RobotPreset>,
    pub model: ModelFileSpec,
    pub kinematics: KinematicsSpec,
    pub inputs: Vec<InputTensorSpec>,
    pub outputs: OutputTensorSpec,
    pub action_decode: ActionDecodeSpec,
    pub gains: GainsSpec,
    #[serde(default)]
    pub command_limits: CommandLimitsSpec,
    #[serde(default)]
    pub capabilities: CapabilitiesSpec,
}

impl<'de> Deserialize<'de> for PolicyManifest {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawKinematicsSpec {
            #[serde(default)]
            joint_map: Option<JointOrderSpec>,
            #[serde(default = "thunder_v4_standing_pose")]
            standing_pose: [f64; NUM_JOINTS],
            #[serde(default = "zero_pose")]
            sitting_pose: [f64; NUM_JOINTS],
            #[serde(default = "default_counts_150")]
            stand_up_counts: usize,
            #[serde(default = "default_counts_150")]
            sit_down_counts: usize,
        }

        impl Default for RawKinematicsSpec {
            fn default() -> Self {
                Self {
                    joint_map: None,
                    standing_pose: THUNDER_V4_STANDING_POSE,
                    sitting_pose: [0.0; NUM_JOINTS],
                    stand_up_counts: 150,
                    sit_down_counts: 150,
                }
            }
        }

        #[derive(Deserialize)]
        struct RawPolicyManifest {
            #[serde(default = "default_schema_v2")]
            schema_version: u32,
            name: String,
            #[serde(default)]
            description: String,
            #[serde(default)]
            kind: PolicyKind,
            #[serde(default)]
            robot: Option<RobotPreset>,
            #[serde(default)]
            joint_order: Option<JointOrderSpec>,
            model: ModelFileSpec,
            #[serde(default)]
            kinematics: RawKinematicsSpec,
            inputs: Vec<InputTensorSpec>,
            #[serde(default)]
            outputs: OutputTensorSpec,
            action_decode: ActionDecodeSpec,
            gains: GainsSpec,
            #[serde(default)]
            command_limits: CommandLimitsSpec,
            #[serde(default)]
            capabilities: CapabilitiesSpec,
        }

        let raw = RawPolicyManifest::deserialize(deserializer)?;
        let joint_map = match (&raw.joint_order, &raw.kinematics.joint_map) {
            (Some(jo), Some(km)) => {
                let jo_map = jo.to_joint_map().map_err(de::Error::custom)?;
                let km_map = km.to_joint_map().map_err(de::Error::custom)?;
                if jo_map != km_map {
                    return Err(de::Error::custom(
                        "conflicting top-level 'joint_order' and 'kinematics.joint_map'",
                    ));
                }
                jo_map
            }
            (Some(jo), None) => jo.to_joint_map().map_err(de::Error::custom)?,
            (None, Some(km)) => km.to_joint_map().map_err(de::Error::custom)?,
            (None, None) => JOINT_ORDER_THUNDER_LEG_MAJOR,
        };

        Ok(PolicyManifest {
            schema_version: raw.schema_version,
            name: raw.name,
            description: raw.description,
            kind: raw.kind,
            robot: raw.robot,
            model: raw.model,
            kinematics: KinematicsSpec {
                joint_map,
                standing_pose: raw.kinematics.standing_pose,
                sitting_pose: raw.kinematics.sitting_pose,
                stand_up_counts: raw.kinematics.stand_up_counts,
                sit_down_counts: raw.kinematics.sit_down_counts,
            },
            inputs: raw.inputs,
            outputs: raw.outputs,
            action_decode: raw.action_decode,
            gains: raw.gains,
            command_limits: raw.command_limits,
            capabilities: raw.capabilities,
        })
    }
}

impl PolicyManifest {
    pub fn from_yaml_str(raw: &str) -> Result<Self> {
        let m: Self = serde_yaml::from_str(raw).context("failed to parse policy.yaml")?;
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 2 {
            bail!(
                "Unsupported policy.yaml schema_version={}, expected 2",
                self.schema_version
            );
        }
        if self.name.trim().is_empty() {
            bail!("policy name must not be empty");
        }
        if !(0.002..=0.1).contains(&self.model.step_dt_s) || !self.model.step_dt_s.is_finite() {
            bail!(
                "model.step_dt_s out of range [0.002, 0.1]: {}",
                self.model.step_dt_s
            );
        }
        if self.inputs.is_empty() {
            bail!("policy must declare at least 1 input tensor");
        }
        if self.inputs.len() > 4 {
            bail!(
                "policy declares {} inputs (max supported: 4)",
                self.inputs.len()
            );
        }
        if 1 + self.outputs.aux_tensors.len() > 4 {
            bail!(
                "policy declares {} outputs (max supported: 4)",
                1 + self.outputs.aux_tensors.len()
            );
        }
        let check_pre_clip = |clip: Option<[f64; 2]>, ctx: &str| -> Result<()> {
            if let Some([lo, hi]) = clip {
                if !lo.is_finite() || !hi.is_finite() || lo > hi {
                    bail!("invalid pre_clip bounds [{lo}, {hi}] on {ctx}");
                }
            }
            Ok(())
        };
        for inp in &self.inputs {
            if inp.tensor.trim().is_empty() || inp.history.length == 0 || inp.terms.is_empty() {
                bail!("invalid input tensor spec '{}'", inp.tensor);
            }
            if let Some([lo, hi]) = inp.clip {
                if !lo.is_finite() || !hi.is_finite() || lo > hi {
                    bail!("invalid clip bounds [{lo}, {hi}] on input '{}'", inp.tensor);
                }
            }
            for term in inp.terms.iter().chain(inp.tail_terms.iter()) {
                match *term {
                    ObsTerm::GyroRadS { scale, pre_clip }
                    | ObsTerm::AccelMS2 { scale, pre_clip }
                    | ObsTerm::RpyRad { scale, pre_clip }
                    | ObsTerm::JointPosRel {
                        scale, pre_clip, ..
                    }
                    | ObsTerm::JointPosAbs {
                        scale, pre_clip, ..
                    }
                    | ObsTerm::JointTau {
                        scale, pre_clip, ..
                    } => {
                        if !scale.is_finite() {
                            bail!("non-finite scale in obs term on input '{}'", inp.tensor);
                        }
                        check_pre_clip(pre_clip, &inp.tensor)?;
                    }
                    ObsTerm::ProjectedGravity { pre_clip }
                    | ObsTerm::GyroGravity { pre_clip }
                    | ObsTerm::QuatWxyz { pre_clip }
                    | ObsTerm::LastActionRaw { pre_clip, .. } => {
                        check_pre_clip(pre_clip, &inp.tensor)?;
                    }
                    ObsTerm::VelocityCmd {
                        scale,
                        scale_per_axis,
                        pre_clip,
                    } => {
                        if !scale.is_finite()
                            || scale_per_axis.is_some_and(|a| a.iter().any(|v| !v.is_finite()))
                        {
                            bail!("non-finite VelocityCmd scale on input '{}'", inp.tensor);
                        }
                        check_pre_clip(pre_clip, &inp.tensor)?;
                    }
                    ObsTerm::JointVel {
                        scale_per_group,
                        pre_clip,
                        ..
                    } => {
                        if scale_per_group.iter().any(|v| !v.is_finite()) {
                            bail!("non-finite JointVel scale on input '{}'", inp.tensor);
                        }
                        check_pre_clip(pre_clip, &inp.tensor)?;
                    }
                    ObsTerm::Constant { value } => {
                        if !value.is_finite() {
                            bail!("Constant block in '{}' requires finite value", inp.tensor);
                        }
                    }
                    ObsTerm::Zeros { len: 0 } => {
                        bail!("Zeros block in '{}' must have len >= 1", inp.tensor);
                    }
                    ObsTerm::PhaseSinCos { period_s }
                        if !period_s.is_finite() || period_s <= 0.0 =>
                    {
                        bail!(
                            "PhaseSinCos block in '{}' requires positive finite period_s",
                            inp.tensor
                        );
                    }
                    ObsTerm::MotionGoalWindow { num_frames } => {
                        if num_frames == 0 {
                            bail!(
                                "motion obs term in '{}' requires num_frames >= 1",
                                inp.tensor
                            );
                        }
                        if self.capabilities.motion_jump.is_none()
                            && self.capabilities.posture_transitions.is_none()
                        {
                            bail!(
                                "motion_goal_window obs term in '{}' requires capabilities.motion_jump or capabilities.posture_transitions",
                                inp.tensor
                            );
                        }
                    }
                    ObsTerm::MotionAnchorOriB { num_frames } => {
                        if num_frames == 0 {
                            bail!(
                                "motion obs term in '{}' requires num_frames >= 1",
                                inp.tensor
                            );
                        }
                        if self.capabilities.motion_jump.is_none() {
                            bail!(
                                "motion_anchor_ori_b obs term in '{}' requires capabilities.motion_jump",
                                inp.tensor
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        validate_joint_permutation(&self.kinematics.joint_map)?;
        for (i, (&stand_q, &sit_q)) in self
            .kinematics
            .standing_pose
            .iter()
            .zip(self.kinematics.sitting_pose.iter())
            .enumerate()
        {
            if !stand_q.is_finite() || !sit_q.is_finite() {
                bail!("non-finite kinematics pose element at joint {i}");
            }
            let limits = doso_core::kinematics::motor_limits_for_flat_index(i)
                .ok_or_else(|| anyhow::anyhow!("Missing motor limits for joint {i}"))?;
            if stand_q.abs() > limits.position_max || sit_q.abs() > limits.position_max {
                bail!(
                    "kinematics pose out of hardware protocol limits [-{}, {}] at joint {i}",
                    limits.position_max,
                    limits.position_max
                );
            }
        }
        if let Some([lo, hi]) = self.action_decode.raw_clip {
            if !lo.is_finite() || !hi.is_finite() || lo > hi {
                bail!("invalid action_decode.raw_clip [{lo}, {hi}]");
            }
        }
        if let Some(g) = self.action_decode.max_abs_raw_guard {
            if !g.is_finite() || g <= 0.0 {
                bail!("invalid action_decode.max_abs_raw_guard {g}");
            }
        }
        if let Some(r) = self.action_decode.leg_rate_limit_rad_s {
            if !r.is_finite() || r <= 0.0 {
                bail!("invalid action_decode.leg_rate_limit_rad_s {r}");
            }
        }
        if self
            .action_decode
            .scale_per_group
            .iter()
            .any(|v| !v.is_finite())
        {
            bail!("action_decode.scale_per_group contains non-finite value");
        }
        for i in 0..NUM_JOINTS {
            let lo = self.action_decode.lower_limits[i];
            let hi = self.action_decode.upper_limits[i];
            if !lo.is_finite() || !hi.is_finite() || lo > hi {
                bail!("invalid action_decode bounds [{lo}, {hi}] at joint {i}");
            }
            let limits = doso_core::kinematics::motor_limits_for_flat_index(i)
                .ok_or_else(|| anyhow::anyhow!("Missing motor limits for joint {i}"))?;
            let max_hw_bound = if i < WHEEL_START_INDEX {
                limits.position_max
            } else {
                limits.velocity_max
            };
            if lo < -max_hw_bound || hi > max_hw_bound {
                bail!(
                    "action_decode bounds [{lo}, {hi}] exceed hardware protocol range [-{max_hw_bound}, {max_hw_bound}] at joint {i}"
                );
            }
            for (label, kp, kd) in [
                ("infer", self.gains.infer_kp[i], self.gains.infer_kd[i]),
                ("stand", self.gains.stand_kp[i], self.gains.stand_kd[i]),
            ] {
                if !kp.is_finite() || kp < 0.0 || kp > limits.kp_max {
                    bail!(
                        "{label}_kp[{i}]={kp} out of protocol range [0, {}]",
                        limits.kp_max
                    );
                }
                if !kd.is_finite() || kd < 0.0 || kd > limits.kd_max {
                    bail!(
                        "{label}_kd[{i}]={kd} out of protocol range [0, {}]",
                        limits.kd_max
                    );
                }
                if i >= WHEEL_START_INDEX && kp != 0.0 {
                    bail!("wheel joint {i} {label}_kp must be 0.0, got {kp}");
                }
            }
        }
        if let Some(bh) = &self.capabilities.body_height {
            let dock_ok = bh
                .dock_height_m
                .is_none_or(|d| d.is_finite() && d >= bh.min_m && d <= bh.max_m);
            let env_ok = bh.velocity_envelope.is_none_or(|e| {
                e.vy_zero_end_m.is_finite()
                    && e.vy_mid_m.is_finite()
                    && e.vy_mid_ratio.is_finite()
                    && e.vy_full_m.is_finite()
                    && e.low_stance_floor_m.is_finite()
                    && e.low_stance_end_m.is_finite()
                    && e.vy_zero_end_m >= 0.0
                    && e.vy_zero_end_m < e.vy_mid_m
                    && e.vy_mid_m < e.vy_full_m
                    && (0.0..=1.0).contains(&e.vy_mid_ratio)
                    && e.low_stance_floor_m >= 0.0
                    && e.low_stance_floor_m < e.low_stance_end_m
                    && e.low_vx_max.is_none_or(|v| v.is_finite() && v > 0.0)
                    && e.low_yaw_max.is_none_or(|v| v.is_finite() && v > 0.0)
            });
            if !bh.min_m.is_finite()
                || !bh.max_m.is_finite()
                || !bh.default_m.is_finite()
                || !bh.rate_mps.is_finite()
                || bh.min_m <= 0.0
                || bh.max_m <= bh.min_m
                || bh.default_m < bh.min_m
                || bh.default_m > bh.max_m
                || bh.rate_mps <= 0.0
                || !dock_ok
                || !env_ok
            {
                bail!("invalid capabilities.body_height bounds");
            }
        }
        if let Some(hs) = &self.capabilities.handstand {
            if !hs.max_abs_gravity_y.is_finite()
                || !(0.1..=1.0).contains(&hs.max_abs_gravity_y)
                || !hs.min_gravity_x.is_finite()
                || !(-1.0..=0.5).contains(&hs.min_gravity_x)
                || !hs.max_gravity_z.is_finite()
                || !(-0.5..=1.0).contains(&hs.max_gravity_z)
                || !hs.right_stick_yaw_gain.is_finite()
                || !(0.1..=4.0).contains(&hs.right_stick_yaw_gain)
                || !hs.yaw_ramp_s.is_finite()
                || !(0.0..=2.0).contains(&hs.yaw_ramp_s)
                || hs
                    .handstand_yaw_max
                    .is_some_and(|v| !v.is_finite() || !(0.5..=12.5).contains(&v))
            {
                bail!("invalid capabilities.handstand bounds");
            }
        }
        if let Some(cl) = &self.capabilities.climb {
            if !cl.max_abs_gravity_y.is_finite()
                || !(0.1..=0.9).contains(&cl.max_abs_gravity_y)
                || !cl.max_gravity_z.is_finite()
                || !(-0.5..=0.8).contains(&cl.max_gravity_z)
            {
                bail!("invalid capabilities.climb bounds");
            }
        }
        if let Some(mj) = &self.capabilities.motion_jump {
            if mj.num_goal_frames == 0 || mj.goal_frame_stride == 0 || mj.total_policy_steps == 0 {
                bail!("capabilities.motion_jump requires num_goal_frames, goal_frame_stride, total_policy_steps >= 1");
            }
            if !mj.wheel_virtual_kp.is_finite() || !(0.0..=50.0).contains(&mj.wheel_virtual_kp) {
                bail!("capabilities.motion_jump.wheel_virtual_kp out of [0, 50]");
            }
            if !mj.max_abs_gravity_y.is_finite() || !(0.2..=1.0).contains(&mj.max_abs_gravity_y) {
                bail!("capabilities.motion_jump.max_abs_gravity_y out of [0.2, 1.0]");
            }
            if !mj.landing_min_upright_cos.is_finite()
                || !(0.3..=0.99).contains(&mj.landing_min_upright_cos)
            {
                bail!("capabilities.motion_jump.landing_min_upright_cos out of [0.3, 0.99]");
            }
            let n = mj.ref_joint_pos.len();
            if n == 0 || mj.ref_joint_vel.len() != n || mj.ref_root_quat_w.len() != n {
                bail!(
                    "capabilities.motion_jump ref arrays must be non-empty and equal length (pos={}, vel={}, quat={})",
                    n,
                    mj.ref_joint_vel.len(),
                    mj.ref_root_quat_w.len()
                );
            }
            for (idx, ((pos, vel), quat)) in mj
                .ref_joint_pos
                .iter()
                .zip(mj.ref_joint_vel.iter())
                .zip(mj.ref_root_quat_w.iter())
                .enumerate()
            {
                if pos.iter().any(|v| !v.is_finite()) || vel.iter().any(|v| !v.is_finite()) {
                    bail!("capabilities.motion_jump ref pos/vel non-finite at frame {idx}");
                }
                if quat.iter().any(|v| !v.is_finite()) {
                    bail!("capabilities.motion_jump ref_root_quat_w non-finite at frame {idx}");
                }
                let qnorm2: f64 = quat.iter().map(|v| v * v).sum();
                if qnorm2 < 1e-12 {
                    bail!("capabilities.motion_jump ref_root_quat_w zero norm at frame {idx}");
                }
            }
        }
        if let Some(jj) = &self.capabilities.joystick_jump {
            let caps_ok = jj.axis_torque_caps_nm.is_none_or(|caps| {
                caps.iter()
                    .all(|&c| c.is_finite() && (10.0..=120.0).contains(&c))
            });
            let motor_cap_ok = jj
                .motor_power_cap_w
                .is_none_or(|p| p.is_finite() && (400.0..=4_000.0).contains(&p));
            let landing_kp_ok = jj
                .landing_kp
                .iter()
                .all(|&kp| kp.is_finite() && (10.0..=200.0).contains(&kp));
            let landing_kd_ok = jj
                .landing_kd
                .iter()
                .all(|&kd| kd.is_finite() && (1.0..=20.0).contains(&kd));
            let [p0, p1, p2, p3] = jj.landing_phase_window;
            let landing_window_ok = jj.landing_phase_window.iter().all(|v| v.is_finite())
                && p0 >= 0.0
                && p0 < p1
                && p1 <= p2
                && p2 < p3
                && p3 <= 1.0;
            if !jj.duration_s.is_finite()
                || !(0.4..=5.0).contains(&jj.duration_s)
                || !jj.max_dx_m.is_finite()
                || !(0.0..=2.5).contains(&jj.max_dx_m)
                || !jj.max_dy_m.is_finite()
                || !(0.0..=1.0).contains(&jj.max_dy_m)
                || !jj.cooldown_s.is_finite()
                || !(0.0..=30.0).contains(&jj.cooldown_s)
                || !jj.min_upright_cos.is_finite()
                || !(0.5..=0.995).contains(&jj.min_upright_cos)
                || !jj.max_abs_roll_gy.is_finite()
                || !(0.05..=0.8).contains(&jj.max_abs_roll_gy)
                || !caps_ok
                || !motor_cap_ok
                || !landing_kp_ok
                || !landing_kd_ok
                || !landing_window_ok
                || !jj.regen_power_cap_w.is_finite()
                || !(100.0..=3_000.0).contains(&jj.regen_power_cap_w)
                || !jj.regen_joint_cap_w.is_finite()
                || !(50.0..=1_500.0).contains(&jj.regen_joint_cap_w)
            {
                bail!("invalid capabilities.joystick_jump bounds");
            }
        }
        if let Some(pt) = &self.capabilities.posture_transitions {
            if pt.num_goal_frames == 0 || pt.goal_frame_stride == 0 {
                bail!("capabilities.posture_transitions requires num_goal_frames and goal_frame_stride >= 1");
            }
            if !pt.wheel_virtual_kp.is_finite() || !(0.0..=80.0).contains(&pt.wheel_virtual_kp) {
                bail!("capabilities.posture_transitions.wheel_virtual_kp out of [0, 80]");
            }
            if pt.clips.is_empty() {
                bail!("capabilities.posture_transitions.clips must be non-empty");
            }
            for (cname, clip) in &pt.clips {
                let n = clip.ref_joint_pos.len();
                if clip.total_policy_steps == 0 || n == 0 || clip.ref_joint_vel.len() != n {
                    bail!(
                        "capabilities.posture_transitions.clips['{cname}'] has invalid lengths (total_steps={}, pos={}, vel={})",
                        clip.total_policy_steps,
                        n,
                        clip.ref_joint_vel.len()
                    );
                }
                for (fi, (pos, vel)) in clip
                    .ref_joint_pos
                    .iter()
                    .zip(clip.ref_joint_vel.iter())
                    .enumerate()
                {
                    if !pos.iter().all(|v| v.is_finite()) || !vel.iter().all(|v| v.is_finite()) {
                        bail!("capabilities.posture_transitions.clips['{cname}'] non-finite at frame {fi}");
                    }
                }
            }
        }
        let lim = self.command_limits;
        if !lim.vx_max.is_finite()
            || lim.vx_max <= 0.0
            || !lim.vy_max.is_finite()
            || lim.vy_max < 0.0
            || !lim.yaw_max.is_finite()
            || lim.yaw_max <= 0.0
        {
            bail!("command_limits vx_max/yaw_max must be positive and vy_max must be non-negative finite numbers");
        }
        for (name, high, base) in [
            ("high_vx_max", lim.high_vx_max, lim.vx_max),
            ("high_vy_max", lim.high_vy_max, lim.vy_max),
            ("high_yaw_max", lim.high_yaw_max, lim.yaw_max),
        ] {
            if let Some(h) = high {
                if !h.is_finite() || h < base {
                    bail!("command_limits.{name}={h} must be finite and >= {base}");
                }
            }
        }
        if !lim.forward_min.is_finite()
            || !(0.0..=1.0).contains(&lim.forward_min)
            || !lim.lateral_min.is_finite()
            || !(0.0..=1.0).contains(&lim.lateral_min)
            || !lim.yaw_min.is_finite()
            || !(0.0..=1.0).contains(&lim.yaw_min)
        {
            bail!("command_limits forward_min/lateral_min/yaw_min must lie in [0.0, 1.0]");
        }
        Ok(())
    }
}

fn default_accel_m_s2() -> [f64; 3] {
    [0.0, 0.0, 9.80665]
}
fn default_quat_wxyz() -> [f64; 4] {
    [1.0, 0.0, 0.0, 0.0]
}
fn default_projected_gravity() -> [f64; 3] {
    [0.0, 0.0, -1.0]
}

/// Golden test suite serialized in `golden.json` (or YAML) alongside `policy.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenCase {
    pub gyro_rad_s: [f64; 3],
    #[serde(default = "default_accel_m_s2", alias = "lin_acc")]
    pub accel_m_s2: [f64; 3],
    #[serde(default = "default_quat_wxyz", alias = "quat")]
    pub quat_wxyz: [f64; 4],
    #[serde(default = "default_projected_gravity")]
    pub projected_gravity: [f64; 3],
    #[serde(default)]
    pub gyro_gravity: Option<[f64; 3]>,
    #[serde(default)]
    pub velocity_cmd: [f64; 3],
    #[serde(default)]
    pub body_height_cmd: f64,
    #[serde(default)]
    pub handstand_cmd: f64,
    #[serde(default)]
    pub joystick_jump_cmd: [f64; 5],
    #[serde(default)]
    pub motion_frame: Option<u64>,
    #[serde(default)]
    pub motion_clip: Option<String>,
    pub q: [f64; NUM_JOINTS],
    pub dq: [f64; NUM_JOINTS],
    #[serde(default = "zero_pose", alias = "joint_tau")]
    pub tau: [f64; NUM_JOINTS],
    pub expected_raw_action: [f64; NUM_JOINTS],
    #[serde(default)]
    pub expected_decoded_target: Option<[f64; NUM_JOINTS]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenSuite {
    #[serde(default = "default_tol")]
    pub max_abs_tolerance: f64,
    pub steps: Vec<GoldenCase>,
}

fn default_tol() -> f64 {
    1e-4
}
