#![forbid(unsafe_code)]

//! Deployable 4-wheel-grounded, rear-wheel-stationary bidirectional stance transition
//! (`X (><) <-> Parallel All-Elbow (>>)`).
//!
//! SafetyGate-compliant by construction:
//!   - Every wheel target uses `MitTarget::wheel_vel(dq, kd)` with `kp == 0.0` strictly
//!     (outer wheel angle loop folded into velocity command via trapezoidal unwrapped `wheel_q_rel`).
//!   - Rear calves stay strictly inside `[-5.55, 0.0]` / `[0.0, +5.55]` (never approaching `-6.18/-2π`).
//!   - Parked/sitting resting pose is ALWAYS canonical X-zero `[0; 12]` (`|q| << π`, 100% safe
//!     across Robstride `zero_sta = 1` power cycles — zero `mod 2π` wrap risk).
//!   - Rear knee branch (`RR_calf < -PI && RL_calf > +PI`) is NEVER crossed via linear joint lerp.

use std::f64::consts::PI;
use std::sync::OnceLock;

use doso_core::{JointVec16, MitCmd16, MitTarget, NUM_JOINTS, WHEEL_START_INDEX};

/// Canonical X-stance (`><`, H = 0.4606 m) 12-DoF leg pose `[FR, FL, RR, RL]`.
pub const X_POSE: [f64; 12] = [
    -0.12, -0.93, 1.96, // FR
    0.12, 0.93, -1.96, // FL
    0.12, 0.93, -1.96, // RR
    -0.12, -0.93, 1.96, // RL
];

/// Canonical Parallel All-Elbow (`>>`, H = 0.4300 m) 12-DoF leg pose `[FR, FL, RR, RL]`.
pub const E_POSE: [f64; 12] = [
    -0.12, -0.89, 1.76, // FR
    0.12, 0.89, -1.76, // FL
    0.12, 1.92, -4.44, // RR
    -0.12, -1.92, 4.44, // RL
];

/// Canonical X-stance folded belly rest pose (`SetZero` calibration zero, 100% power-cycle safe).
pub const X_SIT_POSE: [f64; 12] = [0.0; 12];

pub const X_HEIGHT: f64 = 0.460_642_366_7;
pub const E_HEIGHT: f64 = 0.429_977_848_2;

#[allow(clippy::approx_constant)]
pub const Q_MIN: [f64; 12] = [
    -0.41, -3.14, 0.00, -0.41, -3.14, -3.14, -0.41, -3.14, -5.55, -0.41, -3.14, 0.00,
];
#[allow(clippy::approx_constant)]
pub const Q_MAX: [f64; 12] = [
    0.41, 3.14, 3.14, 0.41, 3.14, 0.00, 0.41, 3.14, 0.00, 0.41, 3.14, 5.55,
];

pub const WHEEL_FWD_SIGN: [f64; 4] = [1.0, -1.0, 1.0, -1.0];
pub const WHEEL_RADIUS: f64 = 0.10;
pub const WHEEL_HALF_WIDTH: f64 = 0.024;
pub const WHEEL_VEL_LIMIT: f64 = 37.69;
pub const GRAVITY: f64 = 9.81;

pub const TRANSITION_LEG_KP: f64 = 90.0;
pub const TRANSITION_LEG_KD: f64 = 6.93;

/// Pure velocity-mode wheel damping (`kd <= RS02::kd_max = 5.0`) + outer-loop position gains (`kp == 0.0` strictly!).
pub const FLIP_WHEEL_KD: [f64; 4] = [4.0, 4.0, 5.0, 5.0];
pub const FLIP_WHEEL_KPOS: [f64; 4] = [11.25, 11.25, 13.0, 13.0]; // kd * kpos == [45, 45, 65, 65] Nm/rad

/// Returns `true` if the 12+ element leg vector lies on the Parallel All-Elbow (`>>`) rear-knee branch.
pub fn is_all_elbow_pose(q: &[f64]) -> bool {
    q.len() >= 12 && q[8] < -PI && q[11] > PI
}

/// Returns `true` if `from` and `to` lie on opposite sides of the straight-leg rear-knee branch (`±PI`).
pub fn crosses_rear_knee_branch(from: &[f64], to: &[f64]) -> bool {
    is_all_elbow_pose(from) != is_all_elbow_pose(to)
}

/// Returns `true` if either rear calf (`RR=8` or `RL=11`) lies on the All-Elbow branch (`±PI`).
pub fn has_any_elbow_rear_calf(q: &[f64]) -> bool {
    q.len() >= 12 && (q[8] < -PI || q[11] > PI)
}

/// Returns `true` when one rear calf is on All-Elbow while the other is on X (asymmetric branch).
pub fn is_asymmetric_rear_knee_branch(q: &[f64]) -> bool {
    has_any_elbow_rear_calf(q) && !is_all_elbow_pose(q)
}

/// Expands a 12-DoF leg pose to a 16-DoF `JointVec16` with zeroed wheel slots.
pub fn leg12_to_joint16(q12: &[f64; 12]) -> JointVec16 {
    let mut out = [0.0; NUM_JOINTS];
    out[..12].copy_from_slice(q12);
    JointVec16(out)
}

/// Extracts body pitch (rad, positive = nose down) from IMU `projected_gravity`.
pub fn pitch_from_projected_gravity(pg: [f64; 3]) -> f64 {
    if !pg[0].is_finite() || !pg[2].is_finite() || (pg[0] == 0.0 && pg[2] == 0.0) {
        return 0.0;
    }
    pg[0].atan2(-pg[2])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StanceDirection {
    XToElbow,
    ElbowToX,
}

impl StanceDirection {
    pub const fn label(self) -> &'static str {
        match self {
            Self::XToElbow => "stance_x_to_elbow",
            Self::ElbowToX => "stance_elbow_to_x",
        }
    }
}

// ============================================================================
// Exact Thunder V5 URDF / MJCF Inertial & Kinematic Model (49.1521 kg)
// ============================================================================

const BASE_MASS: f64 = 18.699_307 + 0.052_594_641 + 0.020_111_656 + 0.052_594_641 + 0.020_111_656;

const BASE_COM: [f64; 3] = [
    (18.699_307 * 0.000_813_619_09
        + 0.052_594_641 * 0.393_721_59
        + 0.020_111_656 * 0.411_763_46
        + 0.052_594_641 * -0.306_379_93
        + 0.020_111_656 * -0.425_909_32)
        / BASE_MASS,
    (18.699_307 * 0.005_326_332_1
        + 0.052_594_641 * -0.000_260_350_77
        + 0.020_111_656 * -0.000_851_359_58
        + 0.052_594_641 * 4.431_039_9e-6
        + 0.020_111_656 * 2.262_548e-6)
        / BASE_MASS,
    (18.699_307 * 0.074_538_811
        + 0.052_594_641 * 0.037_545_192
        + 0.020_111_656 * 0.093_954_973
        + 0.052_594_641 * 0.194_171_69
        + 0.020_111_656 * 0.079_013_598)
        / BASE_MASS,
];

#[derive(Clone, Copy)]
struct LegGeom {
    p_hip: [f64; 3],
    a_hip: [f64; 3],
    p_thigh: [f64; 3],
    a_thigh: [f64; 3],
    p_calf: [f64; 3],
    a_calf: [f64; 3],
    p_foot: [f64; 3],
    p_foot_geom: [f64; 3],
    m_hip: f64,
    com_hip: [f64; 3],
    m_thigh: f64,
    com_thigh: [f64; 3],
    m_calf: f64,
    com_calf: [f64; 3],
    m_foot: f64,
    com_foot: [f64; 3],
}

const LEG_GEOM: [LegGeom; 4] = [
    // FR
    LegGeom {
        p_hip: [0.249_499_13, -0.064_995_569, 0.081_05],
        a_hip: [-1.0, 0.0, 0.0],
        p_thigh: [0.078, -0.0795, 0.0],
        a_thigh: [0.0, 1.0, 0.0],
        p_calf: [-0.246_590_1, -0.0716, -0.041_15],
        a_calf: [0.0, 1.0, 0.0],
        p_foot: [0.240_808_02, -0.075_289_757, 0.030_105],
        p_foot_geom: [0.0, -0.016_71, 0.0],
        m_hip: 2.193_629_2,
        com_hip: [0.070_021_867, -0.051_083_253, -0.000_610_096_71],
        m_thigh: 2.963_294_9,
        com_thigh: [-0.162_572_86, -0.043_773_55, -0.027_550_182],
        m_calf: 1.731_802_3,
        com_calf: [0.103_169_3, -0.041_767_823, 0.012_791_645],
        m_foot: 0.688_123_43,
        com_foot: [1.122_186e-6, -0.016_423_688, 7.856_109e-8],
    },
    // FL
    LegGeom {
        p_hip: [0.249_499_13, 0.065_004_431, 0.081_05],
        a_hip: [-1.0, 0.0, 0.0],
        p_thigh: [0.078, 0.0795, 0.0],
        a_thigh: [0.0, -1.0, 0.0],
        p_calf: [-0.246_590_1, 0.0716, -0.041_15],
        a_calf: [0.0, -1.0, 0.0],
        p_foot: [0.240_808_02, 0.075_289_757, 0.030_105],
        p_foot_geom: [0.0, 0.016_71, 0.0],
        m_hip: 2.193_629_2,
        com_hip: [0.070_021_867, 0.051_083_253, -0.000_610_096_71],
        m_thigh: 2.963_294_9,
        com_thigh: [-0.162_687_18, 0.043_773_55, -0.026_664_463],
        m_calf: 1.731_802_3,
        com_calf: [0.103_187_35, 0.041_767_823, 0.012_894_822],
        m_foot: 0.688_123_43,
        com_foot: [1.106_988_7e-6, 0.016_423_688, 2.001_227_5e-7],
    },
    // RR
    LegGeom {
        p_hip: [-0.249_500_87, -0.064_995_569, 0.081_05],
        a_hip: [1.0, 0.0, 0.0],
        p_thigh: [-0.078, -0.0795, 0.0],
        a_thigh: [0.0, 1.0, 0.0],
        p_calf: [0.246_590_1, -0.0716, -0.041_15],
        a_calf: [0.0, 1.0, 0.0],
        p_foot: [-0.240_808_02, -0.075_289_757, 0.030_105],
        p_foot_geom: [0.0, -0.016_71, 0.0],
        m_hip: 2.193_629_2,
        com_hip: [-0.070_021_867, -0.051_083_253, -0.000_610_096_71],
        m_thigh: 2.963_294_9,
        com_thigh: [0.162_572_86, -0.043_773_55, -0.027_550_182],
        m_calf: 1.731_802_3,
        com_calf: [-0.103_169_3, -0.041_767_823, 0.012_791_645],
        m_foot: 0.688_123_43,
        com_foot: [-1.122_186e-6, -0.016_423_688, 7.856_109e-8],
    },
    // RL
    LegGeom {
        p_hip: [-0.249_500_87, 0.065_004_431, 0.081_05],
        a_hip: [1.0, 0.0, 0.0],
        p_thigh: [-0.078, 0.0795, 0.0],
        a_thigh: [0.0, -1.0, 0.0],
        p_calf: [0.246_590_1, 0.0716, -0.041_15],
        a_calf: [0.0, -1.0, 0.0],
        p_foot: [-0.240_808_02, 0.075_289_757, 0.030_105],
        p_foot_geom: [0.0, 0.016_71, 0.0],
        m_hip: 2.193_629_2,
        com_hip: [-0.070_021_867, 0.051_083_253, -0.000_610_096_71],
        m_thigh: 2.963_294_9,
        com_thigh: [0.162_687_18, 0.043_773_55, -0.026_664_463],
        m_calf: 1.731_802_3,
        com_calf: [-0.103_187_35, 0.041_767_823, 0.012_894_822],
        m_foot: 0.688_123_43,
        com_foot: [-1.106_988_7e-6, 0.016_423_688, 2.001_227_5e-7],
    },
];

pub const ROBOT_TOTAL_MASS_KG: f64 =
    BASE_MASS + 4.0 * (2.193_629_2 + 2.963_294_9 + 1.731_802_3 + 0.688_123_43);
pub const ROBOT_WEIGHT_N: f64 = ROBOT_TOTAL_MASS_KG * GRAVITY;

#[inline]
fn vadd(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn vsub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn vscale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn vcross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn mat_vec(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

#[inline]
fn mat_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut c = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            c[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    c
}

#[inline]
fn rot_axis(axis: [f64; 3], angle: f64) -> [[f64; 3]; 3] {
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    let (x, y, z) = (axis[0], axis[1], axis[2]);
    [
        [t * x * x + c, t * x * y - s * z, t * x * z + s * y],
        [t * x * y + s * z, t * y * y + c, t * y * z - s * x],
        [t * x * z - s * y, t * y * z + s * x, t * z * z + c],
    ]
}

/// Solves a 3x3 linear system `A x = b` via Gaussian elimination with partial pivoting.
fn solve_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> [f64; 3] {
    for col in 0..3 {
        let mut piv = col;
        let mut best = a[col][col].abs();
        for (row, r_vals) in a.iter().enumerate().skip(col + 1) {
            let v = r_vals[col].abs();
            if v > best {
                best = v;
                piv = row;
            }
        }
        if piv != col {
            a.swap(col, piv);
            b.swap(col, piv);
        }
        let diag = a[col][col];
        if diag.abs() < 1e-12 {
            return [0.0; 3];
        }
        for row in (col + 1)..3 {
            let f = a[row][col] / diag;
            let (top, bot) = a.split_at_mut(row);
            for (dst, &src) in bot[0].iter_mut().zip(top[col].iter()).skip(col) {
                *dst -= f * src;
            }
            b[row] -= f * b[col];
        }
    }
    let mut x = [0.0; 3];
    for row in (0..3).rev() {
        let mut sum = b[row];
        for k in (row + 1)..3 {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
    }
    x
}

#[inline]
pub fn quintic(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * u * (10.0 + u * (-15.0 + 6.0 * u))
}

struct LegChain {
    p0: [f64; 3],
    p1: [f64; 3],
    p2: [f64; 3],
    ax0: [f64; 3],
    ax1: [f64; 3],
    ax2: [f64; 3],
    p_foot: [f64; 3],
    com_hip: [f64; 3],
    com_thigh: [f64; 3],
    com_calf: [f64; 3],
    com_foot: [f64; 3],
}

fn leg_chain(leg_idx: usize, q3: [f64; 3]) -> LegChain {
    let g = &LEG_GEOM[leg_idx];
    let (qh, qt, qc) = (q3[0], q3[1], q3[2]);

    let p0 = g.p_hip;
    let ax0 = g.a_hip;
    let r1 = rot_axis(ax0, qh);

    let p1 = vadd(p0, mat_vec(&r1, g.p_thigh));
    let ax1 = mat_vec(&r1, g.a_thigh);
    let r2 = mat_mul(&r1, &rot_axis(g.a_thigh, qt));

    let p2 = vadd(p1, mat_vec(&r2, g.p_calf));
    let ax2 = mat_vec(&r2, g.a_calf);
    let r3 = mat_mul(&r2, &rot_axis(g.a_calf, qc));

    let p_foot_origin = vadd(p2, mat_vec(&r3, g.p_foot));
    let p_foot = vadd(p_foot_origin, mat_vec(&r3, g.p_foot_geom));

    LegChain {
        p0,
        p1,
        p2,
        ax0,
        ax1,
        ax2,
        p_foot,
        com_hip: vadd(p0, mat_vec(&r1, g.com_hip)),
        com_thigh: vadd(p1, mat_vec(&r2, g.com_thigh)),
        com_calf: vadd(p2, mat_vec(&r3, g.com_calf)),
        com_foot: vadd(p_foot_origin, mat_vec(&r3, g.com_foot)),
    }
}

pub fn fk_leg(leg_idx: usize, q3: [f64; 3]) -> [f64; 3] {
    leg_chain(leg_idx, q3).p_foot
}

/// Estimates vertical base height above wheel-ground contact (m) from 12-DoF leg joint angles
/// and IMU `projected_gravity` (`g_body`, downward unit vector in base frame).
///
/// Uses the mean of the 2 lowest (most ground-bearing) wheels so diagonal trotting swing legs
/// do not falsely drag the height estimate downward, while physically stalled/crouched legs
/// accurately report low clearance. Returns `None` if inputs are non-finite or the robot is
/// tilted past ~70 deg (`u_up.z <= 0.35`).
pub fn estimate_body_height_m(q12: &[f64; 12], projected_gravity: [f64; 3]) -> Option<f64> {
    if !q12.iter().all(|v| v.is_finite()) || !projected_gravity.iter().all(|v| v.is_finite()) {
        return None;
    }
    let g_norm = (projected_gravity[0] * projected_gravity[0]
        + projected_gravity[1] * projected_gravity[1]
        + projected_gravity[2] * projected_gravity[2])
        .sqrt();
    if g_norm < 1e-3 {
        return None;
    }
    let u_up = [
        -projected_gravity[0] / g_norm,
        -projected_gravity[1] / g_norm,
        -projected_gravity[2] / g_norm,
    ];
    if u_up[2] <= 0.35 {
        return None;
    }
    let mut h_legs = [0.0_f64; 4];
    for (i, h_slot) in h_legs.iter_mut().enumerate() {
        let g = &LEG_GEOM[i];
        let q3 = [q12[3 * i], q12[3 * i + 1], q12[3 * i + 2]];
        let ch = leg_chain(i, q3);
        let r1 = rot_axis(g.a_hip, q3[0]);
        let wheel_axis = mat_vec(&r1, [0.0, 1.0, 0.0]);
        let cos_axis = vdot(wheel_axis, u_up).abs().min(1.0);
        let sin_axis = (1.0 - cos_axis * cos_axis).sqrt();
        let r_contact = WHEEL_RADIUS * sin_axis + WHEEL_HALF_WIDTH * cos_axis;
        *h_slot = -vdot(ch.p_foot, u_up) + r_contact;
    }
    h_legs.sort_by(f64::total_cmp);
    Some(0.5 * (h_legs[2] + h_legs[3]))
}

/// Analytical 3x3 foot position Jacobian `J[row][col]` for one leg in body frame.
pub fn leg_jacobian(leg_idx: usize, q3: [f64; 3]) -> [[f64; 3]; 3] {
    let ch = leg_chain(leg_idx, q3);
    let c0 = vcross(ch.ax0, vsub(ch.p_foot, ch.p0));
    let c1 = vcross(ch.ax1, vsub(ch.p_foot, ch.p1));
    let c2 = vcross(ch.ax2, vsub(ch.p_foot, ch.p2));
    [
        [c0[0], c1[0], c2[0]],
        [c0[1], c1[1], c2[1]],
        [c0[2], c1[2], c2[2]],
    ]
}

pub fn fk_feet_and_com(q12: &[f64; 12]) -> ([[f64; 3]; 4], [f64; 3]) {
    let mut feet = [[0.0; 3]; 4];
    let mut com_sum = vscale(BASE_COM, BASE_MASS);
    for i in 0..4 {
        let g = &LEG_GEOM[i];
        let q3 = [q12[3 * i], q12[3 * i + 1], q12[3 * i + 2]];
        let ch = leg_chain(i, q3);
        feet[i] = ch.p_foot;
        com_sum = vadd(com_sum, vscale(ch.com_hip, g.m_hip));
        com_sum = vadd(com_sum, vscale(ch.com_thigh, g.m_thigh));
        com_sum = vadd(com_sum, vscale(ch.com_calf, g.m_calf));
        com_sum = vadd(com_sum, vscale(ch.com_foot, g.m_foot));
    }
    (feet, vscale(com_sum, 1.0 / ROBOT_TOTAL_MASS_KG))
}

pub fn solve_leg_ik(leg_idx: usize, target: [f64; 3], seed: [f64; 3], iters: usize) -> [f64; 3] {
    let mut q = seed;
    let s = 3 * leg_idx;
    for _ in 0..iters {
        let p = fk_leg(leg_idx, q);
        let err = vsub(target, p);
        if err[0] * err[0] + err[1] * err[1] + err[2] * err[2] < 1e-10 {
            break;
        }
        let j = leg_jacobian(leg_idx, q);
        let mut jtj = [[0.0; 3]; 3];
        let mut jte = [0.0; 3];
        for r in 0..3 {
            for c in 0..3 {
                jtj[r][c] = j[0][r] * j[0][c] + j[1][r] * j[1][c] + j[2][r] * j[2][c];
            }
            jtj[r][r] += 1e-4;
            jte[r] = j[0][r] * err[0] + j[1][r] * err[1] + j[2][r] * err[2];
        }
        let dq = solve_3x3(jtj, jte);
        for k in 0..3 {
            q[k] = (q[k] + dq[k].clamp(-0.35, 0.35)).clamp(Q_MIN[s + k], Q_MAX[s + k]);
        }
    }
    q
}

fn solve_thigh_for_z_behind_hip(
    leg_idx: usize,
    q_hip: f64,
    q_calf: f64,
    target_z_b: f64,
    q_thigh_seed: f64,
    max_x_b: f64,
) -> f64 {
    let lo = Q_MIN[3 * leg_idx + 1];
    let hi = Q_MAX[3 * leg_idx + 1];
    let span_lo = (q_thigh_seed - 0.50).max(lo);
    let span_hi = (q_thigh_seed + 0.50).min(hi);
    const N: usize = 101;
    let mut qts = [0.0; N];
    let mut xs = [0.0; N];
    let mut dzs = [0.0; N];
    for k in 0..N {
        let cand = span_lo + (span_hi - span_lo) * (k as f64 / (N - 1) as f64);
        let p = fk_leg(leg_idx, [q_hip, cand, q_calf]);
        qts[k] = cand;
        xs[k] = p[0];
        dzs[k] = p[2] - target_z_b;
    }

    let mut best_dist = f64::INFINITY;
    let mut best_qt = q_thigh_seed;
    for k in 0..(N - 1) {
        if dzs[k] * dzs[k + 1] <= 0.0 && xs[k].min(xs[k + 1]) <= max_x_b {
            let frac = dzs[k].abs() / (dzs[k].abs() + dzs[k + 1].abs() + 1e-12);
            let mut qt_r = qts[k] + frac * (qts[k + 1] - qts[k]);
            for _ in 0..10 {
                let p = fk_leg(leg_idx, [q_hip, qt_r, q_calf]);
                let err = target_z_b - p[2];
                if err.abs() < 1e-8 {
                    break;
                }
                let dz_dqt = leg_jacobian(leg_idx, [q_hip, qt_r, q_calf])[2][1];
                if dz_dqt.abs() < 1e-6 {
                    break;
                }
                qt_r = (qt_r + (err / dz_dqt).clamp(-0.05, 0.05)).clamp(lo, hi);
            }
            let p = fk_leg(leg_idx, [q_hip, qt_r, q_calf]);
            if (p[2] - target_z_b).abs() < 1e-4 && p[0] <= max_x_b + 1e-3 {
                let d = (qt_r - q_thigh_seed).abs();
                if d < best_dist {
                    best_dist = d;
                    best_qt = qt_r;
                }
            }
        }
    }
    best_qt
}

/// Minimum-norm non-negative 4-wheel vertical ground reaction forces balancing weight & roll/pitch.
pub fn solve_vertical_support_forces(
    feet_b: &[[f64; 3]; 4],
    com_xy: [f64; 2],
    total_weight_n: f64,
) -> [f64; 4] {
    if total_weight_n <= 1e-6 {
        return [0.0; 4];
    }
    let a: [[f64; 4]; 3] = [
        [1.0, 1.0, 1.0, 1.0],
        [feet_b[0][0], feet_b[1][0], feet_b[2][0], feet_b[3][0]],
        [feet_b[0][1], feet_b[1][1], feet_b[2][1], feet_b[3][1]],
    ];
    let b = [
        total_weight_n,
        com_xy[0] * total_weight_n,
        com_xy[1] * total_weight_n,
    ];
    let mut aat = [[0.0; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            aat[r][c] =
                a[r][0] * a[c][0] + a[r][1] * a[c][1] + a[r][2] * a[c][2] + a[r][3] * a[c][3];
        }
        aat[r][r] += 1e-8;
    }
    let lam = solve_3x3(aat, b);
    let mut f = [0.0; 4];
    let mut sum = 0.0;
    for i in 0..4 {
        let v = (a[0][i] * lam[0] + a[1][i] * lam[1] + a[2][i] * lam[2]).clamp(0.0, total_weight_n);
        f[i] = v;
        sum += v;
    }
    if sum > 1e-3 {
        let scale = total_weight_n / sum;
        for v in &mut f {
            *v *= scale;
        }
    }
    f
}

#[inline]
fn vdot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Exact upright sagittal gravity-compensation torques `[hip=0, thigh, calf]` combining:
/// 1. Vertical ground reaction force balance `-J_foot[2, :] * fz[leg]`
/// 2. Link self-weight gravitational bias (`thigh`, `calf`, `foot` CoMs)
///
/// Hip feedforward is intentionally zeroed because rubber tires on ground resist lateral slip
/// via tire friction `F_y`; injecting vertical-only `-J_foot[2, hip] * fz` (~20-26 Nm) forces
/// opposing hips to squeeze sideways against the floor, nearly doubling static copper heat.
fn static_gravity_ff_torques(
    q12: &[f64; 12],
    feet: &[[f64; 3]; 4],
    com: [f64; 3],
    scale: f64,
) -> [f64; 12] {
    let fz = solve_vertical_support_forces(feet, [com[0], com[1]], ROBOT_WEIGHT_N * scale);
    let g_up = [0.0, 0.0, GRAVITY * scale];
    let mut tau = [0.0; 12];
    for leg in 0..4 {
        let g = &LEG_GEOM[leg];
        let q3 = [q12[3 * leg], q12[3 * leg + 1], q12[3 * leg + 2]];
        let ch = leg_chain(leg, q3);
        let c1 = vcross(ch.ax1, vsub(ch.p_foot, ch.p1));
        let c2 = vcross(ch.ax2, vsub(ch.p_foot, ch.p2));

        // Link gravity torque opposing downward weight [0,0,-m*g]: +ax . ((com - p_joint) x [0,0,+m*g])
        let bias_thigh = vdot(ch.ax1, vcross(vsub(ch.com_thigh, ch.p1), vscale(g_up, g.m_thigh)))
            + vdot(ch.ax1, vcross(vsub(ch.com_calf, ch.p1), vscale(g_up, g.m_calf)))
            + vdot(ch.ax1, vcross(vsub(ch.com_foot, ch.p1), vscale(g_up, g.m_foot)));
        let bias_calf = vdot(ch.ax2, vcross(vsub(ch.com_calf, ch.p2), vscale(g_up, g.m_calf)))
            + vdot(ch.ax2, vcross(vsub(ch.com_foot, ch.p2), vscale(g_up, g.m_foot)));

        tau[3 * leg] = 0.0;
        tau[3 * leg + 1] = -c1[2] * fz[leg] + bias_thigh;
        tau[3 * leg + 2] = -c2[2] * fz[leg] + bias_calf;
    }
    tau
}

/// Public sagittal gravity-compensation torques `[hip=0, thigh, calf]` for static `Standing` hold.
pub fn static_sagittal_gravity_ff_torques(q12: &[f64; 12]) -> [f64; 12] {
    let (feet, com) = fk_feet_and_com(q12);
    static_gravity_ff_torques(q12, &feet, com, 1.0)
}

/// Computes the static gravity-compensated standing target `q_stand + tau_ff / stand_kp`
/// clamped strictly within `[Q_MIN, Q_MAX]`, eliminating static rear sag in All-Elbow (`>>`).
pub fn static_standing_pose_with_ff(q_stand: &[f64; 12], stand_kp: &[f64; 12]) -> JointVec16 {
    let (feet, com) = fk_feet_and_com(q_stand);
    let tau_ff = static_gravity_ff_torques(q_stand, &feet, com, 1.0);
    let q_eff = std::array::from_fn(|k| {
        let kp = stand_kp[k];
        let ff_rad = if kp.is_finite() && kp > 1.0 {
            tau_ff[k] / kp
        } else {
            0.0
        };
        (q_stand[k] + ff_rad).clamp(Q_MIN[k], Q_MAX[k])
    });
    leg12_to_joint16(&q_eff)
}

// ============================================================================
// Manifold 1: 4-Wheel-Grounded, Rear-Wheel-Stationary X (><) <-> All-Elbow (>>)
// ============================================================================

pub fn build_4wheel_x_to_elbow_manifold(n_samples: usize) -> (Vec<[f64; 12]>, Vec<[[f64; 3]; 4]>) {
    let (x_feet, _) = fk_feet_and_com(&X_POSE);
    let (e_feet, _) = fk_feet_and_com(&E_POSE);
    let z_x = x_feet[2][2];
    let z_e = e_feet[2][2];
    let w_x = x_feet[0][0] - x_feet[2][0];
    let w_e = e_feet[0][0] - e_feet[2][0];
    let z_apex = -0.388;
    let s_split = 0.76;
    let rr_c_mid = -4.38;

    let mut q_grid = vec![[0.0; 12]; n_samples];
    let mut feet_grid = vec![[[0.0; 3]; 4]; n_samples];

    let idx_split = ((s_split * (n_samples - 1) as f64).ceil() as usize).min(n_samples - 2);
    let s_at_split = idx_split as f64 / (n_samples - 1) as f64;

    let mut qt_rr = X_POSE[7];
    let mut q_fr = [X_POSE[0], X_POSE[1], X_POSE[2]];
    let mut q_fl = [X_POSE[3], X_POSE[4], X_POSE[5]];
    let mut q_rr = [X_POSE[6], X_POSE[7], X_POSE[8]];
    let mut rr_foot_split = x_feet[2];

    for i in 0..n_samples {
        let s = i as f64 / (n_samples - 1) as f64;
        let wf = quintic(s);
        let z_b;
        if i <= idx_split {
            let u = s / s_at_split;
            let w = quintic(u);
            let bump = (PI * u).sin().powi(2);
            z_b = (1.0 - w) * z_x + w * z_e + bump * (z_apex - 0.5 * (z_x + z_e));
            let rr_c = (1.0 - w) * X_POSE[8] + w * rr_c_mid;
            qt_rr = solve_thigh_for_z_behind_hip(2, 0.12, rr_c, z_b, qt_rr, -0.26);
            q_rr = [0.12, qt_rr, rr_c];
        } else {
            let u = (s - s_at_split) / (1.0 - s_at_split);
            let w = quintic(u);
            z_b = z_e;
            let ft_rr = [
                (1.0 - w) * rr_foot_split[0] + w * e_feet[2][0],
                (1.0 - w) * rr_foot_split[1] + w * e_feet[2][1],
                z_b,
            ];
            q_rr = solve_leg_ik(2, ft_rr, q_rr, 16);
        }

        let q_rl = [-q_rr[0], -q_rr[1], -q_rr[2]];
        let ft_rr_now = fk_leg(2, q_rr);
        let fr_x = ft_rr_now[0] + (1.0 - wf) * w_x + wf * w_e;
        let ft_fr = [fr_x, (1.0 - wf) * x_feet[0][1] + wf * e_feet[0][1], z_b];
        let ft_fl = [fr_x, (1.0 - wf) * x_feet[1][1] + wf * e_feet[1][1], z_b];
        q_fr = solve_leg_ik(0, ft_fr, q_fr, 16);
        q_fl = solve_leg_ik(1, ft_fl, q_fl, 16);

        let q12 = [
            q_fr[0], q_fr[1], q_fr[2], q_fl[0], q_fl[1], q_fl[2], q_rr[0], q_rr[1], q_rr[2],
            q_rl[0], q_rl[1], q_rl[2],
        ];
        let (feet, _) = fk_feet_and_com(&q12);
        q_grid[i] = q12;
        feet_grid[i] = feet;
        if i == idx_split {
            rr_foot_split = feet[2];
        }
    }

    q_grid[0] = X_POSE;
    feet_grid[0] = x_feet;
    q_grid[n_samples - 1] = E_POSE;
    feet_grid[n_samples - 1] = e_feet;
    (q_grid, feet_grid)
}

/// Real-time 50 Hz (+ 200 Hz wheel inner update) rear-wheel-stationary 4-wheel `X <-> All-Elbow` controller.
#[derive(Debug, Clone)]
pub struct StanceTransitionController {
    pub direction: StanceDirection,
    q_grid: Vec<[f64; 12]>,
    feet_grid: Vec<[[f64; 3]; 4]>,
    entry_duration: f64,
    flip_duration: f64,
    settle_duration: f64,
    elapsed: f64,
    q_entry: [f64; 12],
    entry_kp: [f64; 12],
    entry_kd: [f64; 12],
    target_stand_kp: [f64; 12],
    target_stand_kd: [f64; 12],
    target_wheel_kd: [f64; 4],
    wb_anchor: [f64; 4],
    wheel_ref_sum: [f64; 4],
    wheel_anchored: bool,
    tau_ff_filt: [f64; 12],
    tau_ff_init: bool,
    prev_qw_des: Option<[f64; 4]>,
    last_qw_des: [f64; 4],
    last_dq_ff: [f64; 4],
    last_wheel_kd: [f64; 4],
    last_wheel_scale: f64,
    last_leg_q_eff: [f64; 12],
    last_leg_kp: [f64; 12],
    last_leg_kd: [f64; 12],
}

impl StanceTransitionController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        direction: StanceDirection,
        q12_entry_cmd: [f64; 12],
        q12_meas_init: [f64; 12],
        entry_kp: [f64; 12],
        entry_kd: [f64; 12],
        target_stand_kp: [f64; 12],
        target_stand_kd: [f64; 12],
        target_wheel_kd: [f64; 4],
        pitch_init: f64,
    ) -> Self {
        type Manifold241Cache = (Vec<[f64; 12]>, Vec<[[f64; 3]; 4]>);
        static MANIFOLD_241: OnceLock<Manifold241Cache> = OnceLock::new();
        let (base_q, base_feet) =
            MANIFOLD_241.get_or_init(|| build_4wheel_x_to_elbow_manifold(241));
        let (mut q_grid, mut feet_grid) = (base_q.clone(), base_feet.clone());
        if direction == StanceDirection::ElbowToX {
            q_grid.reverse();
            feet_grid.reverse();
        }
        let (entry_feet, _) = fk_feet_and_com(&q12_entry_cmd);
        let rear_x0 = 0.5 * (entry_feet[2][0] + entry_feet[3][0]);
        let wb_anchor = std::array::from_fn(|i| entry_feet[i][0] - rear_x0);
        // Wheel relative angle starts at 0.0 (integrated via 200Hz trapezoidal dq — immune to RS02 +-4pi wrap!).
        let wheel_ref_sum = std::array::from_fn(|i| {
            WHEEL_FWD_SIGN[i] * pitch_init + q12_meas_init[3 * i + 1] + q12_meas_init[3 * i + 2]
        });
        let clamped_target_wheel_kd = std::array::from_fn(|w| target_wheel_kd[w].clamp(1.0, 5.0));

        Self {
            direction,
            q_grid,
            feet_grid,
            entry_duration: 0.16,
            flip_duration: 1.00,
            settle_duration: 0.16,
            elapsed: 0.0,
            q_entry: q12_entry_cmd,
            entry_kp,
            entry_kd,
            target_stand_kp,
            target_stand_kd,
            target_wheel_kd: clamped_target_wheel_kd,
            wb_anchor,
            wheel_ref_sum,
            wheel_anchored: true,
            tau_ff_filt: [0.0; 12],
            tau_ff_init: false,
            prev_qw_des: None,
            last_qw_des: [0.0; 4],
            last_dq_ff: [0.0; 4],
            last_wheel_kd: FLIP_WHEEL_KD,
            last_wheel_scale: 1.0,
            last_leg_q_eff: q12_entry_cmd,
            last_leg_kp: entry_kp,
            last_leg_kd: entry_kd,
        }
    }

    pub fn total_duration(&self) -> f64 {
        self.entry_duration + self.flip_duration + self.settle_duration
    }

    pub fn is_done(&self) -> bool {
        self.elapsed >= self.total_duration()
    }

    pub fn target_standing_pose(&self) -> JointVec16 {
        let q_end = self.q_grid.last().unwrap_or(&E_POSE);
        if self.direction == StanceDirection::XToElbow {
            static_standing_pose_with_ff(q_end, &self.target_stand_kp)
        } else {
            leg12_to_joint16(q_end)
        }
    }

    fn sample_manifold(&self, s: f64) -> ([f64; 12], [[f64; 3]; 4]) {
        let n = self.q_grid.len();
        let idx_f = s.clamp(0.0, 1.0) * (n - 1) as f64;
        let i0 = (idx_f as usize).min(n - 2);
        let a = idx_f - i0 as f64;
        let q =
            std::array::from_fn(|k| (1.0 - a) * self.q_grid[i0][k] + a * self.q_grid[i0 + 1][k]);
        let feet = std::array::from_fn(|leg| {
            std::array::from_fn(|axis| {
                (1.0 - a) * self.feet_grid[i0][leg][axis] + a * self.feet_grid[i0 + 1][leg][axis]
            })
        });
        (q, feet)
    }

    /// 50 Hz outer step: computes bumpless leg PD target + wheel angle target + velocity-mode `MitCmd16`.
    pub fn step_50hz(
        &mut self,
        dt: f64,
        q12_meas: &[f64; 12],
        wheel_q_rel: &[f64; 4],
        pitch: f64,
    ) -> MitCmd16 {
        let t = self.elapsed;
        self.elapsed += dt;

        if !self.wheel_anchored {
            for i in 0..4 {
                self.wheel_ref_sum[i] = WHEEL_FWD_SIGN[i] * pitch
                    + q12_meas[3 * i + 1]
                    + q12_meas[3 * i + 2]
                    + wheel_q_rel[i];
            }
            self.wheel_anchored = true;
        }

        let flip_end = self.entry_duration + self.flip_duration;
        let (q_kin, feet_des, leg_kp, leg_kd, ff_blend, wheel_scale, wheel_kd) = if t < self
            .entry_duration
        {
            let w = quintic(t / self.entry_duration.max(1e-6));
            let q = std::array::from_fn(|k| (1.0 - w) * self.q_entry[k] + w * self.q_grid[0][k]);
            let (f, _) = fk_feet_and_com(&q);
            let kp = std::array::from_fn(|k| (1.0 - w) * self.entry_kp[k] + w * TRANSITION_LEG_KP);
            let kd = std::array::from_fn(|k| (1.0 - w) * self.entry_kd[k] + w * TRANSITION_LEG_KD);
            (q, f, kp, kd, w, 1.0, FLIP_WHEEL_KD)
        } else if t < flip_end {
            let s = (t - self.entry_duration) / self.flip_duration.max(1e-6);
            let (q, f) = self.sample_manifold(s);
            (
                q,
                f,
                [TRANSITION_LEG_KP; 12],
                [TRANSITION_LEG_KD; 12],
                1.0,
                1.0,
                FLIP_WHEEL_KD,
            )
        } else {
            let w = quintic(((t + dt - flip_end) / self.settle_duration.max(1e-6)).clamp(0.0, 1.0));
            let q = *self.q_grid.last().unwrap();
            let f = *self.feet_grid.last().unwrap();
            let kp = std::array::from_fn(|k| {
                (1.0 - w) * TRANSITION_LEG_KP + w * self.target_stand_kp[k]
            });
            let kd = std::array::from_fn(|k| {
                (1.0 - w) * TRANSITION_LEG_KD + w * self.target_stand_kd[k]
            });
            let wkd =
                std::array::from_fn(|i| (1.0 - w) * FLIP_WHEEL_KD[i] + w * self.target_wheel_kd[i]);
            // Keep full static gravity feedforward active on X->Elbow settle so rear-heavy
            // All-Elbow enters Standing at exact 0.430 m height with zero rear sag.
            let settle_ff = if self.direction == StanceDirection::XToElbow {
                1.0
            } else {
                1.0 - w
            };
            (q, f, kp, kd, settle_ff, 1.0 - w, wkd)
        };

        let (_, com_now) = fk_feet_and_com(&q_kin);
        let tau_raw = static_gravity_ff_torques(&q_kin, &feet_des, com_now, 1.0);
        if !self.tau_ff_init {
            self.tau_ff_filt = tau_raw;
            self.tau_ff_init = true;
        } else {
            for (filt, &raw) in self.tau_ff_filt.iter_mut().zip(tau_raw.iter()) {
                *filt = 0.70 * *filt + 0.30 * raw;
            }
        }

        let mut q_eff = [0.0; 12];
        for k in 0..12 {
            let ff_rad = if leg_kp[k] > 1.0 {
                ff_blend * self.tau_ff_filt[k] / leg_kp[k]
            } else {
                0.0
            };
            q_eff[k] = (q_kin[k] + ff_rad).clamp(Q_MIN[k], Q_MAX[k]);
        }
        self.last_leg_q_eff = q_eff;
        self.last_leg_kp = leg_kp;
        self.last_leg_kd = leg_kd;
        self.last_wheel_kd = wheel_kd;
        self.last_wheel_scale = wheel_scale;

        // Rear-wheel-stationary wheel target: dx_world[2..4] == 0 on symmetric manifold!
        let rear_x_now = 0.5 * (feet_des[2][0] + feet_des[3][0]);
        let mut qw_des = [0.0; 4];
        for i in 0..4 {
            let dx_world = (feet_des[i][0] - rear_x_now) - self.wb_anchor[i];
            let roll_comp = WHEEL_FWD_SIGN[i] * (dx_world / WHEEL_RADIUS);
            qw_des[i] = self.wheel_ref_sum[i]
                - (WHEEL_FWD_SIGN[i] * pitch + q12_meas[3 * i + 1] + q12_meas[3 * i + 2])
                + roll_comp;
        }
        let dq_ff = match self.prev_qw_des {
            Some(prev) => {
                std::array::from_fn(|i| ((qw_des[i] - prev[i]) / dt.max(1e-4)).clamp(-25.0, 25.0))
            }
            None => [0.0; 4],
        };
        self.prev_qw_des = Some(qw_des);
        self.last_qw_des = qw_des;
        self.last_dq_ff = dq_ff;

        self.build_mit_cmd(wheel_q_rel)
    }

    /// 200 Hz inner refresh: updates wheel velocity commands cleanly from latest `wheel_q_rel` while holding leg PD targets.
    pub fn build_mit_cmd(&self, wheel_q_rel: &[f64; 4]) -> MitCmd16 {
        let mut cmd = MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd.0[i] = MitTarget::leg_pd(
                self.last_leg_q_eff[i],
                self.last_leg_kp[i],
                self.last_leg_kd[i],
            );
        }
        for w in 0..4 {
            let dq = (self.last_wheel_scale
                * (self.last_dq_ff[w]
                    + FLIP_WHEEL_KPOS[w] * (self.last_qw_des[w] - wheel_q_rel[w])))
                .clamp(-WHEEL_VEL_LIMIT, WHEEL_VEL_LIMIT);
            cmd.0[WHEEL_START_INDEX + w] = MitTarget::wheel_vel(dq, self.last_wheel_kd[w]);
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doso_safety::SafetyGate;

    #[test]
    fn urdf_mass_heights_and_branch_detection_match_contract() {
        assert!((ROBOT_TOTAL_MASS_KG - 49.152_118_9).abs() < 1e-4);
        let (xf, xcom) = fk_feet_and_com(&X_POSE);
        let (ef, ecom) = fk_feet_and_com(&E_POSE);
        assert!((0.10 - xf[0][2] - X_HEIGHT).abs() < 0.004);
        assert!((0.10 - ef[0][2] - E_HEIGHT).abs() < 0.004);
        assert!((xcom[0] - 0.0004).abs() < 0.002);
        assert!((ecom[0] - (-0.0227)).abs() < 0.002);
        assert!(!is_all_elbow_pose(&X_POSE));
        assert!(!is_all_elbow_pose(&X_SIT_POSE));
        assert!(is_all_elbow_pose(&E_POSE));
        assert!(crosses_rear_knee_branch(&X_POSE, &E_POSE));
        assert!(crosses_rear_knee_branch(&E_POSE, &X_POSE));

        // Sagittal gravity FF matches MuJoCo inverse-dynamics bias+GRF and leaves hips free of lateral squeeze.
        let tx = static_sagittal_gravity_ff_torques(&X_POSE);
        let te = static_sagittal_gravity_ff_torques(&E_POSE);
        for leg in 0..4 {
            assert_eq!(tx[3 * leg], 0.0, "X hip FF must be 0 to avoid lateral squeeze");
            assert_eq!(te[3 * leg], 0.0, "E hip FF must be 0 to avoid lateral squeeze");
        }
        assert!((tx[1] - 6.98).abs() < 0.4, "X FR_thigh FF got {}", tx[1]);
        assert!((tx[2] - 15.71).abs() < 0.5, "X FR_calf FF got {}", tx[2]);
        assert!((te[7] - 10.87).abs() < 0.5, "E RR_thigh FF got {}", te[7]);
        assert!((te[8] - 23.74).abs() < 0.6, "E RR_calf FF got {}", te[8]);
    }

    #[test]
    fn analytical_jacobian_matches_finite_difference() {
        let eps = 1e-6;
        for pose in [&X_POSE, &E_POSE] {
            for leg in 0..4 {
                let q3 = [pose[3 * leg], pose[3 * leg + 1], pose[3 * leg + 2]];
                let j = leg_jacobian(leg, q3);
                for col in 0..3 {
                    let mut qp = q3;
                    let mut qm = q3;
                    qp[col] += eps;
                    qm[col] -= eps;
                    let dp = vsub(fk_leg(leg, qp), fk_leg(leg, qm));
                    for row in 0..3 {
                        let fd = dp[row] / (2.0 * eps);
                        assert!(
                            (j[row][col] - fd).abs() < 1e-5,
                            "leg={leg} ({row},{col}) j={} fd={fd}",
                            j[row][col]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn stance_manifold_is_coplanar_symmetric_monotonic_and_safety_gate_valid() {
        let (qg, fg) = build_4wheel_x_to_elbow_manifold(241);
        assert_eq!(qg[0], X_POSE);
        assert_eq!(*qg.last().unwrap(), E_POSE);
        let mut prev_wb = fg[0][0][0] - fg[0][2][0];
        for i in 0..qg.len() {
            for k in 0..12 {
                assert!(qg[i][k] >= Q_MIN[k] - 1e-9 && qg[i][k] <= Q_MAX[k] + 1e-9);
            }
            assert!(qg[i][8] >= -4.80 && qg[i][11] <= 4.80);
            for k in 0..3 {
                assert!((qg[i][9 + k] + qg[i][6 + k]).abs() < 1e-12);
            }
            let zmin = fg[i].iter().map(|p| p[2]).fold(f64::INFINITY, f64::min);
            let zmax = fg[i].iter().map(|p| p[2]).fold(f64::NEG_INFINITY, f64::max);
            assert!(zmax - zmin < 5e-4, "z_spread={} at i={i}", zmax - zmin);
            let wb = fg[i][0][0] - fg[i][2][0];
            assert!(wb <= prev_wb + 1e-4, "wheelbase non-monotonic at i={i}");
            prev_wb = wb;
        }

        // Verify every emitted MitCmd16 in BOTH directions passes SafetyGate::validate_mit_frame,
        // never exceeds +-4.85 rad on rear calves, finishes quickly (~1.32s), and ends bumplessly
        // at target_standing_pose (with gravity FF preserved for X->Elbow)!
        for dir in [StanceDirection::XToElbow, StanceDirection::ElbowToX] {
            let q0 = if dir == StanceDirection::XToElbow {
                X_POSE
            } else {
                E_POSE
            };
            let target_kp = if dir == StanceDirection::XToElbow {
                [240.0, 260.0, 260.0, 240.0, 260.0, 260.0, 240.0, 260.0, 260.0, 240.0, 260.0, 260.0]
            } else {
                [200.0; 12]
            };
            let target_kd = if dir == StanceDirection::XToElbow {
                [9.5, 10.0, 10.0, 9.5, 10.0, 10.0, 9.5, 10.0, 10.0, 9.5, 10.0, 10.0]
            } else {
                [8.0; 12]
            };
            let mut ctrl = StanceTransitionController::new(
                dir,
                q0,
                q0,
                [200.0; 12],
                [8.0; 12],
                target_kp,
                target_kd,
                [5.0; 4],
                0.0,
            );
            let q_end = ctrl.target_standing_pose();
            let mut steps = 0usize;
            let mut last_cmd = MitCmd16::default();
            while !ctrl.is_done() {
                last_cmd = ctrl.step_50hz(0.02, &q0, &[0.0; 4], 0.0);
                SafetyGate::validate_mit_frame(&last_cmd, None)
                    .expect("Every StanceTransition MitCmd16 must pass SafetyGate");
                assert!(last_cmd.0[8].q >= -4.85 && last_cmd.0[11].q <= 4.85);
                for w in 0..4 {
                    assert_eq!(last_cmd.0[WHEEL_START_INDEX + w].kp, 0.0);
                }
                steps += 1;
                assert!(steps < 120);
            }
            assert!((60..=75).contains(&steps), "fast flip expected ~66 steps (1.32s), got {steps}");
            for k in 0..12 {
                assert!(
                    (last_cmd.0[k].q - q_end.0[k]).abs() < 2e-2,
                    "dir={dir:?} joint={k} end={} expected={}",
                    last_cmd.0[k].q,
                    q_end.0[k]
                );
                assert!((last_cmd.0[k].kp - target_kp[k]).abs() < 5.0);
            }
        }
    }
}
