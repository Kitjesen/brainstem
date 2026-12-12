use anyhow::{bail, Result};
use doso_core::{JointVec16, ProprioFrame, WalkCommand, NUM_JOINTS, WHEEL_START_INDEX};

use crate::blocks::{
    HistoryLayout, HistoryOrder, HistoryPadding, InputTensorSpec, JointPosSubset, MotionJumpSpec,
    ObsTerm, PolicyManifest, PostureTransitionsSpec,
};
use crate::ort::InferenceBackend;

/// Zero-IO per-tick input snapshot passed to [`CompiledPolicyGraph::step`].
#[derive(Debug, Clone, Copy)]
pub struct PolicyEvalContext {
    pub gyro_rad_s: [f64; 3],
    pub accel_m_s2: [f64; 3],
    pub quat_wxyz: [f64; 4],
    pub projected_gravity: [f64; 3],
    pub gyro_gravity: Option<[f64; 3]>,
    pub velocity_cmd: WalkCommand,
    pub body_height_cmd: f64,
    pub handstand_cmd: f64,
    pub joystick_jump_cmd: [f64; 5],
    pub joint_pos: JointVec16,
    pub joint_vel: JointVec16,
    pub joint_tau: JointVec16,
    pub force_wheel_stop: bool,
    pub motion_frame: Option<u64>,
    pub motion_clip_idx: Option<usize>,
}

impl Default for PolicyEvalContext {
    fn default() -> Self {
        Self {
            gyro_rad_s: [0.0; 3],
            accel_m_s2: [0.0, 0.0, 9.80665],
            quat_wxyz: [1.0, 0.0, 0.0, 0.0],
            projected_gravity: [0.0, 0.0, -1.0],
            gyro_gravity: None,
            velocity_cmd: WalkCommand::default(),
            body_height_cmd: 0.0,
            handstand_cmd: 0.0,
            joystick_jump_cmd: [0.0; 5],
            joint_pos: JointVec16::zero(),
            joint_vel: JointVec16::zero(),
            joint_tau: JointVec16::zero(),
            force_wheel_stop: false,
            motion_frame: None,
            motion_clip_idx: None,
        }
    }
}

impl PolicyEvalContext {
    #[inline]
    pub fn from_proprio(
        proprio: &ProprioFrame,
        velocity_cmd: WalkCommand,
        body_height_cmd: f64,
        force_wheel_stop: bool,
    ) -> Self {
        Self {
            gyro_rad_s: proprio.imu.gyro_rad_s,
            accel_m_s2: proprio.imu.accel_m_s2,
            quat_wxyz: proprio.imu.quat_wxyz,
            projected_gravity: proprio.imu.projected_gravity,
            gyro_gravity: None,
            velocity_cmd,
            body_height_cmd,
            handstand_cmd: 0.0,
            joystick_jump_cmd: [0.0; 5],
            joint_pos: proprio.positions(),
            joint_vel: proprio.velocities(),
            joint_tau: JointVec16(std::array::from_fn(|i| proprio.joints[i].tau)),
            force_wheel_stop,
            motion_frame: None,
            motion_clip_idx: None,
        }
    }

    #[inline]
    pub fn with_handstand_cmd(mut self, handstand_cmd: f64) -> Self {
        self.handstand_cmd = handstand_cmd;
        self
    }

    #[inline]
    pub fn with_joystick_jump_cmd(mut self, joystick_jump_cmd: [f64; 5]) -> Self {
        self.joystick_jump_cmd = joystick_jump_cmd;
        self
    }

    #[inline]
    pub fn with_motion_frame(mut self, motion_frame: u64) -> Self {
        self.motion_frame = Some(motion_frame);
        self
    }

    #[inline]
    pub fn with_motion_clip_idx(mut self, motion_clip_idx: usize) -> Self {
        self.motion_clip_idx = Some(motion_clip_idx);
        self
    }

    #[inline]
    pub fn with_gyro_gravity(mut self, gyro_gravity: [f64; 3]) -> Self {
        self.gyro_gravity = Some(gyro_gravity);
        self
    }
}

#[derive(Debug, Clone)]
pub struct PolicyStepOutput {
    pub raw_action: [f64; NUM_JOINTS],
    pub target_action: JointVec16,
    pub clipped_count: usize,
}

struct InputChannelState {
    spec: InputTensorSpec,
    single_dim: usize,
    tail_dim: usize,
    term_widths: Vec<usize>,
    /// Ring of `history.length` frames, each `single_dim` doubles.
    frames: Vec<f64>,
    staged_frames: Vec<f64>,
    initialized: bool,
    single_scratch: Vec<f64>,
    packed_f64: Vec<f64>,
    packed_tensor: Vec<f32>,
}

impl InputChannelState {
    fn new(spec: InputTensorSpec) -> Self {
        let single_dim = spec.single_frame_dim();
        let tail_dim = spec.tail_dim();
        let total_dim = spec.total_dim();
        let term_widths = spec.terms.iter().map(ObsTerm::width).collect();
        Self {
            frames: vec![0.0; single_dim * spec.history.length],
            staged_frames: vec![0.0; single_dim * spec.history.length],
            initialized: false,
            single_scratch: vec![0.0; single_dim],
            packed_f64: vec![0.0; total_dim],
            packed_tensor: vec![0.0; total_dim],
            spec,
            single_dim,
            tail_dim,
            term_widths,
        }
    }

    fn reset(&mut self) {
        self.frames.fill(0.0);
        self.staged_frames.fill(0.0);
        self.single_scratch.fill(0.0);
        self.packed_f64.fill(0.0);
        self.packed_tensor.fill(0.0);
        self.initialized = false;
    }

    fn commit_staged(&mut self) {
        std::mem::swap(&mut self.frames, &mut self.staged_frames);
        self.initialized = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_term(
        term: &ObsTerm,
        dst: &mut [f64],
        ctx: &PolicyEvalContext,
        joint_map: &[usize; NUM_JOINTS],
        standing_pose: &[f64; NUM_JOINTS],
        last_raw_action: &[f64; NUM_JOINTS],
        step_index: u64,
        step_dt_s: f64,
        default_clip: Option<[f64; 2]>,
        motion_jump: Option<&MotionJumpSpec>,
        posture_transitions: Option<&PostureTransitionsSpec>,
        motion_frame: u64,
        motion_yaw0_inv: Option<[f64; 4]>,
    ) -> usize {
        match *term {
            ObsTerm::GyroRadS { scale, pre_clip } => {
                let clip = pre_clip.or(default_clip);
                for (i, &g) in ctx.gyro_rad_s.iter().enumerate() {
                    let v = apply_clip(g, clip) * scale;
                    dst[i] = sanitize_f64(v);
                }
                3
            }
            ObsTerm::AccelMS2 { scale, pre_clip } => {
                let clip = pre_clip.or(default_clip);
                for (i, &a) in ctx.accel_m_s2.iter().enumerate() {
                    let v = apply_clip(a, clip) * scale;
                    dst[i] = sanitize_f64(v);
                }
                3
            }
            ObsTerm::ProjectedGravity { pre_clip } => {
                let clip = pre_clip.or(default_clip);
                for (i, &pg) in ctx.projected_gravity.iter().enumerate() {
                    let v = apply_clip(pg, clip);
                    dst[i] = sanitize_f64(v);
                }
                3
            }
            ObsTerm::GyroGravity { pre_clip } => {
                let clip = pre_clip.or(default_clip);
                let src = ctx.gyro_gravity.unwrap_or(ctx.projected_gravity);
                for (i, &pg) in src.iter().enumerate() {
                    let v = apply_clip(pg, clip);
                    dst[i] = sanitize_f64(v);
                }
                3
            }
            ObsTerm::QuatWxyz { pre_clip } => {
                let clip = pre_clip.or(default_clip);
                for (i, &q) in ctx.quat_wxyz.iter().enumerate() {
                    let v = apply_clip(q, clip);
                    dst[i] = sanitize_f64(v);
                }
                4
            }
            ObsTerm::RpyRad { scale, pre_clip } => {
                let clip = pre_clip.or(default_clip);
                let rpy = quat_wxyz_to_rpy_rad(ctx.quat_wxyz);
                for (i, &ang) in rpy.iter().enumerate() {
                    let v = apply_clip(ang, clip) * scale;
                    dst[i] = sanitize_f64(v);
                }
                3
            }
            ObsTerm::VelocityCmd {
                scale,
                scale_per_axis,
                pre_clip,
            } => {
                let clip = pre_clip.or(default_clip);
                let scales = scale_per_axis.unwrap_or([scale, scale, scale]);
                let raw = [
                    ctx.velocity_cmd.vx,
                    ctx.velocity_cmd.vy,
                    ctx.velocity_cmd.yaw,
                ];
                for (i, &rv) in raw.iter().enumerate() {
                    let v = apply_clip(rv, clip) * scales[i];
                    dst[i] = sanitize_f64(v);
                }
                3
            }
            ObsTerm::BodyHeightCmd => {
                let v = apply_clip(ctx.body_height_cmd, default_clip);
                dst[0] = sanitize_f64(v);
                1
            }
            ObsTerm::HandstandCmd => {
                let v = apply_clip(ctx.handstand_cmd, default_clip);
                dst[0] = sanitize_f64(v);
                1
            }
            ObsTerm::JoystickJumpCmd => {
                for (i, &val) in ctx.joystick_jump_cmd.iter().enumerate() {
                    let v = apply_clip(val, default_clip);
                    dst[i] = sanitize_f64(v);
                }
                5
            }
            ObsTerm::JointPosRel {
                subset,
                pre_clip,
                scale,
            } => {
                let clip = pre_clip.or(default_clip);
                match subset {
                    JointPosSubset::Legs12 => {
                        let mut k = 0usize;
                        for &hw_idx in joint_map {
                            if hw_idx < WHEEL_START_INDEX {
                                let d = ctx.joint_pos.0[hw_idx] - standing_pose[hw_idx];
                                dst[k] = sanitize_f64(apply_clip(d, clip) * scale);
                                k += 1;
                            }
                        }
                        12
                    }
                    JointPosSubset::All16ZeroWheels => {
                        for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                            dst[p_idx] = if hw_idx < WHEEL_START_INDEX {
                                let d = ctx.joint_pos.0[hw_idx] - standing_pose[hw_idx];
                                sanitize_f64(apply_clip(d, clip) * scale)
                            } else {
                                0.0
                            };
                        }
                        16
                    }
                    JointPosSubset::All16 => {
                        for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                            let d = ctx.joint_pos.0[hw_idx] - standing_pose[hw_idx];
                            dst[p_idx] = sanitize_f64(apply_clip(d, clip) * scale);
                        }
                        16
                    }
                }
            }
            ObsTerm::JointPosAbs {
                subset,
                pre_clip,
                scale,
            } => {
                let clip = pre_clip.or(default_clip);
                match subset {
                    JointPosSubset::Legs12 => {
                        let mut k = 0usize;
                        for &hw_idx in joint_map {
                            if hw_idx < WHEEL_START_INDEX {
                                let q = ctx.joint_pos.0[hw_idx];
                                dst[k] = sanitize_f64(apply_clip(q, clip) * scale);
                                k += 1;
                            }
                        }
                        12
                    }
                    JointPosSubset::All16ZeroWheels => {
                        for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                            dst[p_idx] = if hw_idx < WHEEL_START_INDEX {
                                let q = ctx.joint_pos.0[hw_idx];
                                sanitize_f64(apply_clip(q, clip) * scale)
                            } else {
                                0.0
                            };
                        }
                        16
                    }
                    JointPosSubset::All16 => {
                        for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                            let q = ctx.joint_pos.0[hw_idx];
                            dst[p_idx] = sanitize_f64(apply_clip(q, clip) * scale);
                        }
                        16
                    }
                }
            }
            ObsTerm::JointVel {
                scale_per_group,
                pre_clip,
                legs_only,
            } => {
                let clip = pre_clip.or(default_clip);
                if legs_only {
                    let mut k = 0usize;
                    for &hw_idx in joint_map {
                        if hw_idx < WHEEL_START_INDEX {
                            let r = hw_idx % 3;
                            let v = apply_clip(ctx.joint_vel.0[hw_idx], clip) * scale_per_group[r];
                            dst[k] = sanitize_f64(v);
                            k += 1;
                        }
                    }
                    12
                } else {
                    for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                        let r = if hw_idx < WHEEL_START_INDEX {
                            hw_idx % 3
                        } else {
                            3
                        };
                        let v = apply_clip(ctx.joint_vel.0[hw_idx], clip) * scale_per_group[r];
                        dst[p_idx] = sanitize_f64(v);
                    }
                    16
                }
            }
            ObsTerm::JointTau {
                scale,
                pre_clip,
                legs_only,
            } => {
                let clip = pre_clip.or(default_clip);
                if legs_only {
                    let mut k = 0usize;
                    for &hw_idx in joint_map {
                        if hw_idx < WHEEL_START_INDEX {
                            let v = apply_clip(ctx.joint_tau.0[hw_idx], clip) * scale;
                            dst[k] = sanitize_f64(v);
                            k += 1;
                        }
                    }
                    12
                } else {
                    for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                        let v = apply_clip(ctx.joint_tau.0[hw_idx], clip) * scale;
                        dst[p_idx] = sanitize_f64(v);
                    }
                    16
                }
            }
            ObsTerm::LastActionRaw {
                pre_clip,
                legs_only,
            } => {
                let clip = pre_clip.or(default_clip);
                if legs_only {
                    let mut k = 0usize;
                    for &hw_idx in joint_map {
                        if hw_idx < WHEEL_START_INDEX {
                            let v = apply_clip(last_raw_action[hw_idx], clip);
                            dst[k] = sanitize_f64(v);
                            k += 1;
                        }
                    }
                    12
                } else {
                    for (p_idx, &hw_idx) in joint_map.iter().enumerate() {
                        let v = apply_clip(last_raw_action[hw_idx], clip);
                        dst[p_idx] = sanitize_f64(v);
                    }
                    16
                }
            }
            ObsTerm::Zeros { len } => {
                dst[..len].fill(0.0);
                len
            }
            ObsTerm::Constant { value } => {
                dst[0] = sanitize_f64(value);
                1
            }
            ObsTerm::PhaseSinCos { period_s } => {
                let phase =
                    2.0 * std::f64::consts::PI * ((step_index as f64) * step_dt_s) / period_s;
                let (sin_v, cos_v) = (phase.sin(), phase.cos());
                dst[0] = sanitize_f64(sin_v);
                dst[1] = sanitize_f64(cos_v);
                2
            }
            ObsTerm::MotionGoalWindow { num_frames } => {
                let width = num_frames * (NUM_JOINTS * 2);
                let ref_pair: Option<(&[[f64; NUM_JOINTS]], &[[f64; NUM_JOINTS]], u64)> =
                    if let (Some(pt), Some(cidx)) = (posture_transitions, ctx.motion_clip_idx) {
                        pt.clip_by_index(cidx).map(|(_, c)| {
                            (
                                c.ref_joint_pos.as_slice(),
                                c.ref_joint_vel.as_slice(),
                                pt.goal_frame_stride as u64,
                            )
                        })
                    } else if let Some(pt) = posture_transitions {
                        pt.clip_by_index(0).map(|(_, c)| {
                            (
                                c.ref_joint_pos.as_slice(),
                                c.ref_joint_vel.as_slice(),
                                pt.goal_frame_stride as u64,
                            )
                        })
                    } else {
                        motion_jump.map(|mj| {
                            (
                                mj.ref_joint_pos.as_slice(),
                                mj.ref_joint_vel.as_slice(),
                                mj.goal_frame_stride as u64,
                            )
                        })
                    };
                if let Some((ref_pos, ref_vel, stride)) = ref_pair {
                    let last_valid = ref_pos.len().saturating_sub(1) as u64;
                    for k in 0..num_frames {
                        let fi = motion_frame
                            .saturating_add((k as u64).saturating_mul(stride))
                            .min(last_valid) as usize;
                        let base = k * (NUM_JOINTS * 2);
                        for (j, &q_val) in ref_pos[fi].iter().enumerate() {
                            dst[base + j] = sanitize_f64(apply_clip(q_val, default_clip));
                        }
                        for (j, &dq_val) in ref_vel[fi].iter().enumerate() {
                            dst[base + NUM_JOINTS + j] =
                                sanitize_f64(apply_clip(dq_val, default_clip));
                        }
                    }
                } else {
                    dst[..width].fill(0.0);
                }
                width
            }
            ObsTerm::MotionAnchorOriB { num_frames } => {
                let width = num_frames * 6;
                if let Some(mj) = motion_jump {
                    let last_valid = mj.ref_root_quat_w.len().saturating_sub(1) as u64;
                    let stride = mj.goal_frame_stride as u64;
                    let q_imu = quat_normalize(ctx.quat_wxyz);
                    let q_zeroed = match motion_yaw0_inv {
                        Some(y_inv) => quat_normalize(quat_mul(y_inv, q_imu)),
                        None => q_imu,
                    };
                    let q_z_inv = quat_conj(q_zeroed);
                    for k in 0..num_frames {
                        let fi = motion_frame
                            .saturating_add((k as u64).saturating_mul(stride))
                            .min(last_valid) as usize;
                        let q_ref = quat_normalize(mj.ref_root_quat_w[fi]);
                        let q_rel = quat_mul(q_z_inv, q_ref);
                        let r6 = quat_to_rot6d(q_rel);
                        let base = k * 6;
                        for (i, &val) in r6.iter().enumerate() {
                            dst[base + i] = sanitize_f64(apply_clip(val, default_clip));
                        }
                    }
                } else {
                    dst[..width].fill(0.0);
                }
                width
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_and_pack(
        &mut self,
        ctx: &PolicyEvalContext,
        joint_map: &[usize; NUM_JOINTS],
        standing_pose: &[f64; NUM_JOINTS],
        last_raw_action: &[f64; NUM_JOINTS],
        step_index: u64,
        step_dt_s: f64,
        motion_jump: Option<&MotionJumpSpec>,
        posture_transitions: Option<&PostureTransitionsSpec>,
        motion_frame: u64,
        motion_yaw0_inv: Option<[f64; 4]>,
    ) {
        let default_clip = self.spec.clip;
        let mut offset = 0usize;
        for term in &self.spec.terms {
            let w = Self::encode_term(
                term,
                &mut self.single_scratch[offset..],
                ctx,
                joint_map,
                standing_pose,
                last_raw_action,
                step_index,
                step_dt_s,
                default_clip,
                motion_jump,
                posture_transitions,
                motion_frame,
                motion_yaw0_inv,
            );
            offset += w;
        }
        debug_assert_eq!(offset, self.single_dim);

        let h_len = self.spec.history.length;
        if !self.initialized {
            match self.spec.history.padding {
                HistoryPadding::RepeatFirst => {
                    for k in 0..h_len {
                        self.staged_frames[k * self.single_dim..(k + 1) * self.single_dim]
                            .copy_from_slice(&self.single_scratch);
                    }
                }
                HistoryPadding::Zero => {
                    self.staged_frames.fill(0.0);
                    self.staged_frames[(h_len - 1) * self.single_dim..h_len * self.single_dim]
                        .copy_from_slice(&self.single_scratch);
                }
            }
        } else if h_len == 1 {
            self.staged_frames.copy_from_slice(&self.single_scratch);
        } else {
            self.staged_frames[..(h_len - 1) * self.single_dim]
                .copy_from_slice(&self.frames[self.single_dim..]);
            self.staged_frames[(h_len - 1) * self.single_dim..h_len * self.single_dim]
                .copy_from_slice(&self.single_scratch);
        }

        let hist_total = self.single_dim * h_len;
        match self.spec.history.layout {
            HistoryLayout::FrameMajor => match self.spec.history.order {
                HistoryOrder::OldestFirst => {
                    self.packed_f64[..hist_total].copy_from_slice(&self.staged_frames);
                }
                HistoryOrder::NewestFirst => {
                    for k in 0..h_len {
                        let src_k = h_len - 1 - k;
                        self.packed_f64[k * self.single_dim..(k + 1) * self.single_dim]
                            .copy_from_slice(
                                &self.staged_frames
                                    [src_k * self.single_dim..(src_k + 1) * self.single_dim],
                            );
                    }
                }
            },
            HistoryLayout::TermMajor => {
                // Exact match to `CtsPolicyState.append`: for each term width, iterate frames!
                let mut src_term_offset = 0usize;
                let mut dst = 0usize;
                for &w in &self.term_widths {
                    for k in 0..h_len {
                        let frame_idx = match self.spec.history.order {
                            HistoryOrder::OldestFirst => k,
                            HistoryOrder::NewestFirst => h_len - 1 - k,
                        };
                        let base = frame_idx * self.single_dim + src_term_offset;
                        self.packed_f64[dst..dst + w]
                            .copy_from_slice(&self.staged_frames[base..base + w]);
                        dst += w;
                    }
                    src_term_offset += w;
                }
            }
        }

        let mut tail_off = 0usize;
        for term in &self.spec.tail_terms {
            let w = Self::encode_term(
                term,
                &mut self.packed_f64[hist_total + tail_off..],
                ctx,
                joint_map,
                standing_pose,
                last_raw_action,
                step_index,
                step_dt_s,
                default_clip,
                motion_jump,
                posture_transitions,
                motion_frame,
                motion_yaw0_inv,
            );
            tail_off += w;
        }
        debug_assert_eq!(tail_off, self.tail_dim);

        // Cast `packed_f64` -> `packed_tensor` (`f32`) as the final step right before ORT inference.
        for (dst, &v) in self.packed_tensor.iter_mut().zip(self.packed_f64.iter()) {
            *dst = v as f32;
        }
    }
}

/// Pre-allocated, zero-heap-allocation execution graph for any `PolicyManifest`.
pub struct CompiledPolicyGraph {
    manifest: PolicyManifest,
    channels: Vec<InputChannelState>,
    output_buffers: Vec<Vec<f32>>,
    last_raw_action: [f64; NUM_JOINTS],
    previous_target: JointVec16,
    step_index: u64,
    motion_yaw0_inv: Option<[f64; 4]>,
}

impl CompiledPolicyGraph {
    pub fn new(manifest: PolicyManifest) -> Self {
        let channels = manifest
            .inputs
            .iter()
            .cloned()
            .map(InputChannelState::new)
            .collect();
        let num_outputs = 1 + manifest.outputs.aux_tensors.len();
        let mut output_buffers = Vec::with_capacity(num_outputs);
        output_buffers.push(vec![0.0_f32; NUM_JOINTS]);
        for _ in &manifest.outputs.aux_tensors {
            output_buffers.push(vec![0.0_f32; 64]);
        }
        let standing = JointVec16(manifest.kinematics.standing_pose);
        Self {
            manifest,
            channels,
            output_buffers,
            last_raw_action: [0.0; NUM_JOINTS],
            previous_target: standing,
            step_index: 0,
            motion_yaw0_inv: None,
        }
    }

    pub fn manifest(&self) -> &PolicyManifest {
        &self.manifest
    }

    pub fn reset(&mut self) {
        for ch in &mut self.channels {
            ch.reset();
        }
        self.last_raw_action = [0.0; NUM_JOINTS];
        self.previous_target = JointVec16(self.manifest.kinematics.standing_pose);
        self.step_index = 0;
        self.motion_yaw0_inv = None;
    }

    pub fn seed_previous_target(&mut self, pos: JointVec16) {
        let sanitized = std::array::from_fn(|i| {
            if pos.0[i].is_finite() {
                pos.0[i]
            } else {
                self.manifest.kinematics.standing_pose[i]
            }
        });
        self.previous_target = JointVec16(sanitized);
    }

    pub fn packed_input(&self, idx: usize) -> &[f32] {
        &self.channels[idx].packed_tensor
    }

    pub fn packed_input_f64(&self, idx: usize) -> &[f64] {
        &self.channels[idx].packed_f64
    }

    pub fn step(
        &mut self,
        ctx: &PolicyEvalContext,
        backend: &mut dyn InferenceBackend,
    ) -> Result<PolicyStepOutput> {
        let joint_map = &self.manifest.kinematics.joint_map;
        let standing = &self.manifest.kinematics.standing_pose;
        let step_dt = self.manifest.model.step_dt_s;
        let motion_jump = self.manifest.capabilities.motion_jump.as_ref();
        let posture_transitions = self.manifest.capabilities.posture_transitions.as_ref();
        let motion_frame = ctx.motion_frame.unwrap_or(self.step_index);
        let candidate_yaw0_inv = if motion_jump.is_some() {
            Some(
                self.motion_yaw0_inv
                    .unwrap_or_else(|| yaw_only_inv(ctx.quat_wxyz)),
            )
        } else {
            None
        };
        for ch in &mut self.channels {
            ch.encode_and_pack(
                ctx,
                joint_map,
                standing,
                &self.last_raw_action,
                self.step_index,
                step_dt,
                motion_jump,
                posture_transitions,
                motion_frame,
                candidate_yaw0_inv,
            );
        }

        // Build stack slice of `(&str, &[f32])` (typically 1 or 2 inputs).
        let mut input_refs: [(&str, &[f32]); 4] = [("", &[]); 4];
        if self.channels.len() > 4 {
            bail!("Policy exceeds 4 input tensors");
        }
        for (i, ch) in self.channels.iter().enumerate() {
            input_refs[i] = (ch.spec.tensor.as_str(), ch.packed_tensor.as_slice());
        }

        backend.infer_into(&input_refs[..self.channels.len()], &mut self.output_buffers)?;

        let raw_slice = &self.output_buffers[0];
        if raw_slice.len() != NUM_JOINTS {
            bail!("Expected 16 action outputs, got {}", raw_slice.len());
        }

        // Permute from policy joint order -> canonical Thunder hardware joint order.
        let mut raw_hw = [0.0_f64; NUM_JOINTS];
        for (p_idx, &v) in raw_slice.iter().enumerate() {
            let mut vf = v as f64;
            if !vf.is_finite() {
                bail!("ONNX output[{p_idx}] is non-finite ({vf})");
            }
            if vf.abs() > 1_000.0 {
                bail!("ONNX output[{p_idx}]={vf} diverged past ±1000.0");
            }
            if let Some(max_guard) = self.manifest.action_decode.max_abs_raw_guard {
                if vf.abs() > max_guard {
                    tracing::warn!(
                        joint = p_idx,
                        raw = vf,
                        guard = max_guard,
                        "ONNX raw output exceeded guard; clamping instead of aborting policy step"
                    );
                    vf = vf.clamp(-max_guard, max_guard);
                }
            }
            let hw_idx = joint_map[p_idx];
            raw_hw[hw_idx] = vf;
        }

        // Commit staged history buffers, yaw anchor, raw action history, and step counter
        // ONLY after inference and all output checks succeed.
        if let Some(y0) = candidate_yaw0_inv {
            self.motion_yaw0_inv = Some(y0);
        }
        for ch in &mut self.channels {
            ch.commit_staged();
        }
        let zero_cmd = ctx.velocity_cmd.is_zero();
        let mut next_hist_raw = raw_hw;
        if self.manifest.action_decode.zero_command_wheel_history && zero_cmd {
            for w in &mut next_hist_raw[WHEEL_START_INDEX..NUM_JOINTS] {
                *w = 0.0;
            }
        }
        self.last_raw_action = next_hist_raw;
        self.step_index = self.step_index.wrapping_add(1);

        // Decode into physical joint target (in canonical Thunder hardware order).
        let dec = &self.manifest.action_decode;
        let mut clipped_raw = JointVec16(raw_hw);
        if let Some([lo, hi]) = dec.raw_clip {
            for v in &mut clipped_raw.0 {
                *v = v.clamp(lo, hi);
            }
        }
        let scaled = if let Some(per_joint) = dec.scale_per_joint {
            JointVec16(std::array::from_fn(|i| clipped_raw.0[i] * per_joint[i]))
        } else {
            clipped_raw.scale_by_role(dec.scale_per_group)
        };
        let mut clipped_count = 0usize;
        let mut target: [f64; NUM_JOINTS] = std::array::from_fn(|i| {
            let req = scaled.0[i] + standing[i];
            let clamped = req.clamp(dec.lower_limits[i], dec.upper_limits[i]);
            if (clamped - req).abs() > 1e-9 {
                clipped_count += 1;
            }
            clamped
        });

        if let Some(rate_rad_s) = dec.leg_rate_limit_rad_s {
            let max_delta = rate_rad_s * step_dt;
            for (i, (t, &prev)) in target[..WHEEL_START_INDEX]
                .iter_mut()
                .zip(self.previous_target.0[..WHEEL_START_INDEX].iter())
                .enumerate()
            {
                *t = (prev + (*t - prev).clamp(-max_delta, max_delta))
                    .clamp(dec.lower_limits[i], dec.upper_limits[i]);
            }
        }

        let mut target_vec = JointVec16(target);
        self.previous_target = target_vec;
        if ctx.force_wheel_stop || (zero_cmd && dec.force_zero_wheel_on_stop) {
            target_vec = target_vec.discard_wheels();
        }

        Ok(PolicyStepOutput {
            raw_action: raw_hw,
            target_action: target_vec,
            clipped_count,
        })
    }
}

#[inline]
fn quat_wxyz_to_rpy_rad(q: [f64; 4]) -> [f64; 3] {
    let [mut w, mut x, mut y, mut z] = q;
    let norm_sq = w * w + x * x + y * y + z * z;
    if !norm_sq.is_finite() || norm_sq < 1e-24 {
        return [0.0; 3];
    }
    let inv = 1.0 / norm_sq.sqrt();
    w *= inv;
    x *= inv;
    y *= inv;
    z *= inv;

    let sinr_cosp = 2.0 * (w * x + y * z);
    let cosr_cosp = 1.0 - 2.0 * (x * x + y * y);
    let roll = sinr_cosp.atan2(cosr_cosp);

    let sinp = (2.0 * (w * y - z * x)).clamp(-1.0, 1.0);
    let pitch = sinp.asin();

    let siny_cosp = 2.0 * (w * z + x * y);
    let cosy_cosp = 1.0 - 2.0 * (y * y + z * z);
    let yaw = siny_cosp.atan2(cosy_cosp);

    [roll, pitch, yaw]
}

#[inline]
fn apply_clip(v: f64, clip: Option<[f64; 2]>) -> f64 {
    match clip {
        Some([lo, hi]) => v.clamp(lo, hi),
        None => v,
    }
}

#[inline]
fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[inline]
fn quat_normalize(q: [f64; 4]) -> [f64; 4] {
    let n2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
    if !n2.is_finite() || n2 < 1e-24 {
        return [1.0, 0.0, 0.0, 0.0];
    }
    let inv = 1.0 / n2.sqrt();
    [q[0] * inv, q[1] * inv, q[2] * inv, q[3] * inv]
}

#[inline]
fn quat_conj(q: [f64; 4]) -> [f64; 4] {
    [q[0], -q[1], -q[2], -q[3]]
}

#[inline]
fn quat_mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let [w1, x1, y1, z1] = a;
    let [w2, x2, y2, z2] = b;
    [
        w1 * w2 - x1 * x2 - y1 * y2 - z1 * z2,
        w1 * x2 + x1 * w2 + y1 * z2 - z1 * y2,
        w1 * y2 - x1 * z2 + y1 * w2 + z1 * x2,
        w1 * z2 + x1 * y2 - y1 * x2 + z1 * w2,
    ]
}

#[inline]
fn yaw_only_inv(q: [f64; 4]) -> [f64; 4] {
    let [w, x, y, z] = quat_normalize(q);
    let yaw = (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (y * y + z * z));
    let half = 0.5 * yaw;
    [half.cos(), 0.0, 0.0, -half.sin()]
}

#[inline]
fn quat_to_rot6d(q: [f64; 4]) -> [f64; 6] {
    let [w, x, y, z] = quat_normalize(q);
    [
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - w * z),
        2.0 * (x * y + w * z),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (x * z - w * y),
        2.0 * (y * z + w * x),
    ]
}

#[inline]
fn normalize_vec3_gravity(v: [f64; 3]) -> [f64; 3] {
    if !v.iter().all(|x| x.is_finite()) {
        return [0.0, 0.0, -1.0];
    }
    let n2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if n2 < 1e-24 {
        return [0.0, 0.0, -1.0];
    }
    let inv = 1.0 / n2.sqrt();
    [v[0] * inv, v[1] * inv, v[2] * inv]
}

/// Integrates body-frame gravity at 200Hz via midpoint Rodrigues gyro rotation,
/// applying slow complementary drift correction toward `imu_pg` only after sustained low rate.
pub fn step_gyro_gravity(
    g_body: [f64; 3],
    prev_gyro: [f64; 3],
    curr_gyro: [f64; 3],
    imu_pg: [f64; 3],
    dt_s: f64,
    low_rate_hold_s: &mut f64,
) -> [f64; 3] {
    const LOW_RATE_RAD_S: f64 = 0.50;
    const LOW_RATE_HOLD_S: f64 = 0.25;
    const LOCK_TAU_S: f64 = 0.30;

    let mut g = normalize_vec3_gravity(g_body);
    let prev_s: [f64; 3] = std::array::from_fn(|k| sanitize_f64(prev_gyro[k]));
    let curr_s: [f64; 3] = std::array::from_fn(|k| sanitize_f64(curr_gyro[k]));
    let w_mid = [
        0.5 * (prev_s[0] + curr_s[0]),
        0.5 * (prev_s[1] + curr_s[1]),
        0.5 * (prev_s[2] + curr_s[2]),
    ];
    let w_norm = (w_mid[0] * w_mid[0] + w_mid[1] * w_mid[1] + w_mid[2] * w_mid[2]).sqrt();
    if dt_s.is_finite() && dt_s > 0.0 {
        let theta = w_norm * dt_s;
        if theta > 1e-12 {
            let inv_w = 1.0 / w_norm;
            let u = [w_mid[0] * inv_w, w_mid[1] * inv_w, w_mid[2] * inv_w];
            let (s, c) = theta.sin_cos();
            let u_cross_g = [
                u[1] * g[2] - u[2] * g[1],
                u[2] * g[0] - u[0] * g[2],
                u[0] * g[1] - u[1] * g[0],
            ];
            let u_dot_g = u[0] * g[0] + u[1] * g[1] + u[2] * g[2];
            let k = u_dot_g * (1.0 - c);
            g = normalize_vec3_gravity([
                g[0] * c - u_cross_g[0] * s + u[0] * k,
                g[1] * c - u_cross_g[1] * s + u[1] * k,
                g[2] * c - u_cross_g[2] * s + u[2] * k,
            ]);
        }

        let w_curr_norm =
            (curr_s[0] * curr_s[0] + curr_s[1] * curr_s[1] + curr_s[2] * curr_s[2]).sqrt();
        if w_curr_norm < LOW_RATE_RAD_S {
            *low_rate_hold_s = (*low_rate_hold_s + dt_s).min(1.0);
        } else {
            *low_rate_hold_s = 0.0;
        }
        if *low_rate_hold_s >= LOW_RATE_HOLD_S && imu_pg.iter().all(|v| v.is_finite()) {
            let imu_norm =
                (imu_pg[0] * imu_pg[0] + imu_pg[1] * imu_pg[1] + imu_pg[2] * imu_pg[2]).sqrt();
            if imu_norm > 0.5 {
                let imu_u = [
                    imu_pg[0] / imu_norm,
                    imu_pg[1] / imu_norm,
                    imu_pg[2] / imu_norm,
                ];
                let dot = g[0] * imu_u[0] + g[1] * imu_u[1] + g[2] * imu_u[2];
                if dot < -0.99 {
                    g = imu_u;
                } else {
                    let alpha = dt_s / (LOCK_TAU_S + dt_s);
                    g = normalize_vec3_gravity([
                        (1.0 - alpha) * g[0] + alpha * imu_u[0],
                        (1.0 - alpha) * g[1] + alpha * imu_u[1],
                        (1.0 - alpha) * g[2] + alpha * imu_u[2],
                    ]);
                }
            }
        }
    }
    g
}

#[cfg(test)]
mod motion_tests {
    use super::*;
    use crate::ort::AnalyticalMockBackend;

    #[test]
    fn term_major_tail_obs_and_yaw_invariant_anchor_ori_pack_650d() {
        let yaml = r#"
schema_version: 2
name: motion_jump_unit
kind: custom
robot: thunder_v4
joint_order:
  - fr_hip_joint
  - fr_thigh_joint
  - fr_calf_joint
  - fr_foot_joint
  - fl_hip_joint
  - fl_thigh_joint
  - fl_calf_joint
  - fl_foot_joint
  - rr_hip_joint
  - rr_thigh_joint
  - rr_calf_joint
  - rr_foot_joint
  - rl_hip_joint
  - rl_thigh_joint
  - rl_calf_joint
  - rl_foot_joint
model: "mock.onnx"
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: all16, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - motion_goal_window
      - motion_anchor_ori_b
action_decode:
  scale_per_group: [0.5, 0.5, 0.5, 2.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  motion_jump:
    num_goal_frames: 10
    goal_frame_stride: 5
    total_policy_steps: 20
    blend_steps: 10
    wheel_virtual_kp: 17.0
    max_abs_gravity_y: 0.75
    landing_min_upright_cos: 0.70
    ref_joint_pos:
      - [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6]
      - [0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7]
    ref_joint_vel:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
      - [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]
    ref_root_quat_w:
      - [1.0, 0.0, 0.0, 0.0]
      - [0.0, 0.0, 1.0, 0.0]
"#;
        let m = PolicyManifest::from_yaml_str(yaml).expect("jump manifest must validate");
        assert_eq!(m.inputs[0].single_frame_dim(), 54);
        assert_eq!(m.inputs[0].tail_dim(), 380);
        assert_eq!(m.inputs[0].total_dim(), 650);

        let mut g1 = CompiledPolicyGraph::new(m.clone());
        let mut g2 = CompiledPolicyGraph::new(m);
        let mut backend = AnalyticalMockBackend::default();

        // Graph 1 starts at yaw=0; Graph 2 starts at yaw=pi/2 -> must emit identical obs!
        let ctx1 = PolicyEvalContext {
            quat_wxyz: [1.0, 0.0, 0.0, 0.0],
            projected_gravity: [0.0, 0.0, -1.0],
            gyro_rad_s: [0.25, -0.5, 0.75],
            ..Default::default()
        };
        let hy = std::f64::consts::FRAC_PI_4;
        let ctx2 = PolicyEvalContext {
            quat_wxyz: [hy.cos(), 0.0, 0.0, hy.sin()],
            ..ctx1
        };

        g1.step(&ctx1, &mut backend).unwrap();
        g2.step(&ctx2, &mut backend).unwrap();
        let o1 = g1.packed_input_f64(0);
        let o2 = g2.packed_input_f64(0);
        assert_eq!(o1.len(), 650);
        for (i, (&a, &b)) in o1.iter().zip(o2.iter()).enumerate() {
            assert!(
                (a - b).abs() < 1e-11,
                "yaw invariance failed at idx {i}: {a} vs {b}"
            );
        }
        // Term-major gyro unscaled starts at index 3*5 = 15..30 (all 5 repeats of 0.25, -0.5, 0.75)
        assert!((o1[15] - 0.25).abs() < 1e-12);
        assert!((o1[27] - 0.25).abs() < 1e-12);
        assert!((o1[28] + 0.5).abs() < 1e-12);
        // Goal frame 0 (step 0) at 270..286 equals ref_joint_pos[0], frame 1 (clamped to idx 1) at 302..318 equals ref_joint_pos[1]
        assert!((o1[270] - 0.1).abs() < 1e-12);
        assert!((o1[285] - 1.6).abs() < 1e-12);
        assert!((o1[302] - 0.2).abs() < 1e-12);
        // Anchor rot6d for ref[0]=identity is [1,0, 0,1, 0,0] at 590..596; for ref[1]=(0,0,1,0) is [-1,0, 0,1, 0,0] at 596..602
        assert!((o1[590] - 1.0).abs() < 1e-12);
        assert!((o1[593] - 1.0).abs() < 1e-12);
        assert!((o1[596] + 1.0).abs() < 1e-12);
        assert!((o1[599] - 1.0).abs() < 1e-12);
    }

    #[test]
    fn gyro_gravity_590d_manifest_packs_without_anchor_ori() {
        let yaml = r#"
schema_version: 2
name: motion_jump_gyro_590_unit
kind: custom
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gyro_gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: all16, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - motion_goal_window
action_decode:
  scale_per_group: [0.5, 0.5, 0.5, 2.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  motion_jump:
    num_goal_frames: 10
    goal_frame_stride: 5
    total_policy_steps: 20
    blend_steps: 10
    ref_joint_pos:
      - [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6]
    ref_joint_vel:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_root_quat_w:
      - [1.0, 0.0, 0.0, 0.0]
"#;
        let m = PolicyManifest::from_yaml_str(yaml).expect("590d manifest must validate");
        assert_eq!(m.inputs[0].single_frame_dim(), 54);
        assert_eq!(m.inputs[0].tail_dim(), 320);
        assert_eq!(m.inputs[0].total_dim(), 590);

        let mut g = CompiledPolicyGraph::new(m);
        let mut backend = AnalyticalMockBackend::default();
        let ctx = PolicyEvalContext {
            projected_gravity: [0.0, 0.0, -1.0],
            gyro_gravity: Some([-0.7, 0.1, 0.7]),
            ..Default::default()
        };
        g.step(&ctx, &mut backend).unwrap();
        let packed = g.packed_input_f64(0);
        assert_eq!(packed.len(), 590);
        for k in 0..5 {
            assert!((packed[k * 3] + 0.7).abs() < 1e-12);
            assert!((packed[k * 3 + 1] - 0.1).abs() < 1e-12);
            assert!((packed[k * 3 + 2] - 0.7).abs() < 1e-12);
        }
    }

    #[test]
    fn step_gyro_gravity_tracks_360_flip_under_frozen_imu_and_locks_when_still() {
        // 1. Quarter-turn exact Rodrigues check
        let mut hold = 0.0;
        let q_turn = step_gyro_gravity(
            [0.0, 0.0, -1.0],
            [0.0, -10.0, 0.0],
            [0.0, -10.0, 0.0],
            [0.0, 0.0, -1.0],
            std::f64::consts::FRAC_PI_2 / 10.0,
            &mut hold,
        );
        assert!((q_turn[0] + 1.0).abs() < 1e-12, "q_turn={q_turn:?}");
        assert!(q_turn[1].abs() < 1e-12);
        assert!(q_turn[2].abs() < 1e-12);

        // 2. Full 360-deg backflip at 200Hz with frozen imu_pg
        let w = [0.0, -10.0, 0.0];
        let total_s = 2.0 * std::f64::consts::PI / 10.0;
        let n_steps = 1000usize;
        let dt_s = total_s / (n_steps as f64);
        let mut g = [0.0, 0.0, -1.0];
        let mut hold = 0.25;
        let frozen_imu = [0.0, 0.0, -1.0];
        for i in 0..n_steps {
            g = step_gyro_gravity(g, w, w, frozen_imu, dt_s, &mut hold);
            if i + 1 == n_steps / 4 {
                assert!((g[0] + 1.0).abs() < 1e-6, "quarter={g:?}");
                assert!(hold == 0.0);
            }
        }
        assert!(
            g[0].abs() < 1e-6 && g[1].abs() < 1e-6 && (g[2] + 1.0).abs() < 1e-6,
            "end={g:?}"
        );

        // 3. Low-rate drift lock: dormant before 0.25s, pulls toward imu_pg afterward
        let tilted_imu = [0.1, 0.0, -(1.0_f64 - 0.01_f64).sqrt()];
        let mut g_still = [0.0, 0.0, -1.0];
        let mut hold_still = 0.0;
        for _ in 0..49 {
            // 0.245s < 0.25s -> no complementary pull yet
            g_still = step_gyro_gravity(
                g_still,
                [0.0; 3],
                [0.0; 3],
                tilted_imu,
                0.005,
                &mut hold_still,
            );
        }
        assert!(g_still[0].abs() < 1e-12, "locked too early: {g_still:?}");
        for _ in 0..120 {
            // 0.6s more -> smoothly tracks toward tilted_imu
            g_still = step_gyro_gravity(
                g_still,
                [0.0; 3],
                [0.0; 3],
                tilted_imu,
                0.005,
                &mut hold_still,
            );
        }
        assert!(
            g_still[0] > 0.075,
            "drift lock did not converge: {g_still:?}"
        );
    }

    struct FixedRawBackend(f32);

    impl InferenceBackend for FixedRawBackend {
        fn backend_name(&self) -> &'static str {
            "fixed-raw-mock"
        }

        fn infer_into(
            &mut self,
            _inputs: &[(&str, &[f32])],
            outputs: &mut [Vec<f32>],
        ) -> Result<()> {
            outputs[0].clear();
            outputs[0].resize(NUM_JOINTS, self.0);
            Ok(())
        }
    }

    #[test]
    fn finite_raw_spike_clamps_to_guard_while_nan_and_blowup_error() {
        let yaml = r#"
schema_version: 2
name: raw_guard_clamp_unit
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    obs: [gravity]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  max_abs_raw_guard: 12.0
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
"#;
        let m = PolicyManifest::from_yaml_str(yaml).unwrap();

        // Finite spike (15.0 / -15.0) clamps cleanly to ±12.0 instead of aborting control
        let mut g_pos = CompiledPolicyGraph::new(m.clone());
        let out_pos = g_pos
            .step(&PolicyEvalContext::default(), &mut FixedRawBackend(15.0))
            .expect("finite raw spike above max_abs_raw_guard must clamp cleanly");
        assert!(out_pos.raw_action.iter().all(|&v| (v - 12.0).abs() < 1e-9));

        let mut g_neg = CompiledPolicyGraph::new(m.clone());
        let out_neg = g_neg
            .step(&PolicyEvalContext::default(), &mut FixedRawBackend(-18.0))
            .expect("negative finite raw spike must clamp cleanly");
        assert!(out_neg.raw_action.iter().all(|&v| (v + 12.0).abs() < 1e-9));

        // NaN and >1000 blowup must still abort
        let mut g_nan = CompiledPolicyGraph::new(m.clone());
        assert!(g_nan
            .step(
                &PolicyEvalContext::default(),
                &mut FixedRawBackend(f32::NAN)
            )
            .is_err());

        let mut g_blowup = CompiledPolicyGraph::new(m.clone());
        assert!(g_blowup
            .step(&PolicyEvalContext::default(), &mut FixedRawBackend(1500.0))
            .is_err());

        // Seeding non-finite or out-of-range previous_target under leg_rate_limit_rad_s stays bounded.
        let yaml_slew = r#"
schema_version: 2
name: slew_clamp_unit
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    obs: [gravity]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  leg_rate_limit_rad_s: 5.0
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
"#;
        let m_slew = PolicyManifest::from_yaml_str(yaml_slew).unwrap();
        let mut g_slew = CompiledPolicyGraph::new(m_slew.clone());
        let mut seed = JointVec16(m_slew.kinematics.standing_pose);
        seed.0[0] = f64::NAN;
        seed.0[1] = -9.0; // out of lower_limits
        g_slew.seed_previous_target(seed);
        let out_slew = g_slew
            .step(&PolicyEvalContext::default(), &mut FixedRawBackend(0.0))
            .unwrap();
        assert!(out_slew.target_action.0[0].is_finite());
        assert!(out_slew.target_action.0[1] >= m_slew.action_decode.lower_limits[1]);
        assert!(out_slew.target_action.0[1] <= m_slew.action_decode.upper_limits[1]);
    }

    #[test]
    fn failed_inference_preserves_history_step_index_and_yaw_anchor() {
        struct ToggleBackend {
            fail_infer: bool,
            raw_val: f32,
        }
        impl InferenceBackend for ToggleBackend {
            fn backend_name(&self) -> &'static str {
                "toggle-mock"
            }
            fn infer_into(
                &mut self,
                _inputs: &[(&str, &[f32])],
                outputs: &mut [Vec<f32>],
            ) -> anyhow::Result<()> {
                if self.fail_infer {
                    anyhow::bail!("simulated ORT inference failure");
                }
                outputs[0].resize(NUM_JOINTS, 0.0);
                outputs[0].fill(self.raw_val);
                Ok(())
            }
        }

        let yaml = r#"
schema_version: 2
name: atomic_history_unit
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    history:
      length: 3
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs: [gravity]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
"#;
        let m = PolicyManifest::from_yaml_str(yaml).unwrap();
        let mut g = CompiledPolicyGraph::new(m);
        let ctx0 = PolicyEvalContext {
            projected_gravity: [0.1, 0.2, -0.97],
            ..Default::default()
        };

        // 1. Failing on step 0 leaves initialized=false, frames=0, step_index=0, last_raw_action=0.
        let mut b_fail = ToggleBackend {
            fail_infer: true,
            raw_val: 0.5,
        };
        assert!(g.step(&ctx0, &mut b_fail).is_err());
        assert_eq!(g.step_index, 0);
        assert!(!g.channels[0].initialized);
        assert!(g.channels[0].frames.iter().all(|&v| v == 0.0));
        assert_eq!(g.last_raw_action, [0.0; NUM_JOINTS]);

        // 2. Successful step 0 commits history + step_index=1 + last_raw_action.
        let mut b_ok = ToggleBackend {
            fail_infer: false,
            raw_val: 0.75,
        };
        let _ = g.step(&ctx0, &mut b_ok).unwrap();
        assert_eq!(g.step_index, 1);
        assert!(g.channels[0].initialized);
        let snap_frames = g.channels[0].frames.clone();
        assert!(g.last_raw_action.iter().all(|&v| (v - 0.75).abs() < 1e-6));

        // 3. Failing on step 1 (NaN output or backend error) preserves step 0 history verbatim.
        let mut ctx1 = ctx0;
        ctx1.projected_gravity = [-0.8, 0.5, -0.1];
        let mut b_nan = ToggleBackend {
            fail_infer: false,
            raw_val: f32::NAN,
        };
        assert!(g.step(&ctx1, &mut b_nan).is_err());
        assert_eq!(g.step_index, 1);
        assert_eq!(g.channels[0].frames, snap_frames);
        assert!(g.last_raw_action.iter().all(|&v| (v - 0.75).abs() < 1e-6));

        // 4. motion_yaw0_inv stays None when first MotionJump step fails.
        let mj_yaml = r#"
schema_version: 2
name: atomic_mj_unit
kind: custom
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    obs: [motion_anchor_ori_b]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  motion_jump:
    ref_joint_pos: [[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]]
    ref_joint_vel: [[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]]
    ref_root_quat_w: [[1,0,0,0]]
"#;
        let mj_m = PolicyManifest::from_yaml_str(mj_yaml).unwrap();
        let mut mj_g = CompiledPolicyGraph::new(mj_m);
        let mj_ctx = PolicyEvalContext {
            quat_wxyz: [
                std::f64::consts::FRAC_1_SQRT_2,
                0.0,
                0.0,
                std::f64::consts::FRAC_1_SQRT_2,
            ],
            ..Default::default()
        };
        assert!(mj_g.step(&mj_ctx, &mut b_fail).is_err());
        assert!(mj_g.motion_yaw0_inv.is_none());
    }
}
