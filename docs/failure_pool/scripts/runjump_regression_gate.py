#!/usr/bin/env python3
"""Closed-loop MuJoCo + ONNX regression gate for THUNDER V5 `runjump` policies.

Directly encodes the FC-2026-12-13-001 failure-pool criteria so no future
`runjump` policy can ship with post-jump lock-in, zero-cmd wheel pull,
front-calf collapse, or braking runaway.

Usage:
    python docs/failure_pool/scripts/runjump_regression_gate.py \
        --onnx /path/to/model.onnx \
        --xml  /path/to/thunder_v5.xml
"""

from __future__ import annotations

import argparse
import math
import sys
from dataclasses import dataclass
from pathlib import Path

import mujoco
import numpy as np
import onnxruntime as ort

ALL_JOINTS = [
    "fr_hip_joint", "fr_thigh_joint", "fr_calf_joint",
    "fl_hip_joint", "fl_thigh_joint", "fl_calf_joint",
    "rr_hip_joint", "rr_thigh_joint", "rr_calf_joint",
    "rl_hip_joint", "rl_thigh_joint", "rl_calf_joint",
    "fr_foot_joint", "fl_foot_joint", "rr_foot_joint", "rl_foot_joint",
]
FOOT_GEOMS = [
    "fr_foot_collision", "fl_foot_collision", "rr_foot_collision", "rl_foot_collision"
]
STANDING_POSE = np.array([
    -0.12, -0.93,  1.96,
     0.12,  0.93, -1.96,
     0.12,  0.93, -1.96,
    -0.12, -0.93,  1.96,
     0.0,   0.0,   0.0,  0.0,
], dtype=np.float64)
ACTION_SCALE = np.array([0.15, 0.50, 0.50] * 4 + [5.0] * 4, dtype=np.float64)
LOWER_LIM = np.array(
    [-0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4]
    + [-35.0] * 4,
    dtype=np.float64,
)
UPPER_LIM = np.array(
    [0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85]
    + [35.0] * 4,
    dtype=np.float64,
)
BASE_Z_STAND = 0.4606423667
WHEEL_R = 0.100


def quat_rot_inv(q: np.ndarray, v: np.ndarray) -> np.ndarray:
    w, x, y, z = q
    u = np.array([-x, -y, -z], dtype=np.float64)
    t = 2.0 * np.cross(u, v)
    return v + w * t + np.cross(u, t)


def soft_factor(active: bool, phase: float) -> float:
    if not active or phase < 0.34 or phase >= 0.74:
        return 0.0
    if phase < 0.42:
        u = (phase - 0.34) / 0.08
        return 0.5 * (1.0 - math.cos(math.pi * u))
    if phase <= 0.58:
        return 1.0
    u = (phase - 0.58) / 0.16
    return 0.5 * (1.0 + math.cos(math.pi * u))


@dataclass
class GateResult:
    name: str
    passed: bool
    summary: str


class RunJumpSim:
    def __init__(self, xml_path: Path, onnx_path: Path) -> None:
        spec = mujoco.MjSpec.from_file(str(xml_path))
        has_plane = any(g.type == mujoco.mjtGeom.mjGEOM_PLANE for g in spec.geoms)
        if not has_plane:
            g = spec.worldbody.add_geom()
            g.name = "ground"
            g.type = mujoco.mjtGeom.mjGEOM_PLANE
            g.size = [40.0, 40.0, 0.1]
            g.friction = [1.0, 0.005, 0.0001]
            g.condim = 4
            g.priority = 2
            g.solref = [0.004, 1.0]
            g.contype = 1
            g.conaffinity = 1
        self.model = spec.compile()
        self.model.opt.timestep = 0.005
        self.data = mujoco.MjData(self.model)
        self.qadr = [
            self.model.jnt_qposadr[mujoco.mj_name2id(self.model, mujoco.mjtObj.mjOBJ_JOINT, n)]
            for n in ALL_JOINTS
        ]
        self.vadr = [
            self.model.jnt_dofadr[mujoco.mj_name2id(self.model, mujoco.mjtObj.mjOBJ_JOINT, n)]
            for n in ALL_JOINTS
        ]
        self.foot_gids = [
            mujoco.mj_name2id(self.model, mujoco.mjtObj.mjOBJ_GEOM, g) for g in FOOT_GEOMS
        ]
        self.sess = ort.InferenceSession(str(onnx_path), providers=["CPUExecutionProvider"])
        self.in_name = self.sess.get_inputs()[0].name
        self.reset()

    def reset(self) -> None:
        mujoco.mj_resetData(self.model, self.data)
        self.data.qpos[0:3] = [0.0, 0.0, BASE_Z_STAND]
        self.data.qpos[3:7] = [1.0, 0.0, 0.0, 0.0]
        for i in range(16):
            self.data.qpos[self.qadr[i]] = STANDING_POSE[i]
        mujoco.mj_forward(self.model, self.data)
        self.h_g = np.zeros((5, 3))
        self.h_w = np.zeros((5, 3))
        self.h_q = np.zeros((5, 12))
        self.h_v = np.zeros((5, 16))
        self.h_a = np.zeros((5, 16))
        self.last_raw = np.zeros(16)
        self.initialized = False

    def infer_once(self, jcmd: list[float]) -> tuple[np.ndarray, np.ndarray]:
        quat = self.data.qpos[3:7].copy()
        pg = quat_rot_inv(quat, np.array([0.0, 0.0, -1.0]))
        gyro = self.data.qvel[3:6].copy()
        q = np.array([self.data.qpos[self.qadr[i]] for i in range(16)])
        dq = np.array([self.data.qvel[self.vadr[i]] for i in range(16)])
        ql_rel = q[:12] - STANDING_POSE[:12]
        if not self.initialized:
            self.h_g[:] = pg
            self.h_w[:] = gyro
            self.h_q[:] = ql_rel
            self.h_v[:] = dq
            self.h_a[:] = self.last_raw
            self.initialized = True
        else:
            self.h_g[:-1] = self.h_g[1:]; self.h_g[-1] = pg
            self.h_w[:-1] = self.h_w[1:]; self.h_w[-1] = gyro
            self.h_q[:-1] = self.h_q[1:]; self.h_q[-1] = ql_rel
            self.h_v[:-1] = self.h_v[1:]; self.h_v[-1] = dq
            self.h_a[:-1] = self.h_a[1:]; self.h_a[-1] = self.last_raw
        obs = np.concatenate([
            self.h_g.ravel(), self.h_w.ravel(), self.h_q.ravel(),
            self.h_v.ravel(), self.h_a.ravel(), np.asarray(jcmd, dtype=np.float64),
        ]).astype(np.float32)[None, :]
        raw = np.clip(self.sess.run(None, {self.in_name: obs})[0][0].astype(np.float64), -6.0, 6.0)
        self.last_raw = raw.copy()
        target = np.clip(STANDING_POSE + raw * ACTION_SCALE, LOWER_LIM, UPPER_LIM)
        return raw, target

    def step_control(self, jcmd: list[float], power_cap: bool) -> dict[str, float]:
        _, target = self.infer_once(jcmd)
        active = jcmd[2] > 0.5
        phase = float(jcmd[3])
        sf = soft_factor(active, phase)
        kp_axis = [90.0 + sf * (68.0 - 90.0), 90.0 + sf * (44.0 - 90.0), 90.0 + sf * (44.0 - 90.0)]
        kd_axis = [6.93 + sf * (8.5 - 6.93), 6.93 + sf * (9.8 - 6.93), 6.93 + sf * (9.8 - 6.93)]
        t_caps = [45.0, 65.0, 65.0] * 4 if power_cap else [120.0, 120.0, 120.0] * 4

        peak_tau = 0.0
        for _ in range(4):
            q = np.array([self.data.qpos[self.qadr[i]] for i in range(16)])
            dq = np.array([self.data.qvel[self.vadr[i]] for i in range(16)])
            tau = np.zeros(16)
            for i in range(12):
                ax = i % 3
                t_raw = kp_axis[ax] * (target[i] - q[i]) - kd_axis[ax] * dq[i]
                tc = t_caps[i]
                tmax = min(max(tc * (1.0 - dq[i] / 17.48), 0.0), tc)
                tmin = max(min(-tc * (1.0 + dq[i] / 17.48), 0.0), -tc)
                tau[i] = np.clip(t_raw, tmin, tmax)
            for i in range(12, 16):
                t_raw = 1.0 * (target[i] - dq[i])
                tmax = np.clip(17.0 * (1.0 - dq[i] / 40.0), 0.0, 17.0)
                tmin = np.clip(-17.0 * (1.0 + dq[i] / 40.0), -17.0, 0.0)
                tau[i] = np.clip(t_raw, tmin, tmax)
            if power_cap:
                p_neg = np.maximum(-(tau * dq), 0.0)
                p_pos = np.maximum(tau * dq, 0.0)
                sc = np.where(p_neg > 340.0, 340.0 / np.maximum(p_neg, 1e-6), 1.0)
                p_after = float(np.sum(p_neg * sc))
                if p_after > 900.0:
                    sc = np.where(p_neg > 0.0, sc * (900.0 / p_after), sc)
                p_tot = float(np.sum(p_pos))
                if p_tot > 1200.0:
                    sc = np.where(p_pos > 0.0, sc * (1200.0 / p_tot), sc)
                tau *= sc
            peak_tau = max(peak_tau, float(np.max(np.abs(tau[:12]))))
            self.data.qfrc_applied[:] = 0.0
            for i in range(16):
                self.data.qfrc_applied[self.vadr[i]] = tau[i]
            mujoco.mj_step(self.model, self.data)

        quat = self.data.qpos[3:7]
        pg = quat_rot_inv(quat, np.array([0.0, 0.0, -1.0]))
        vel_b = quat_rot_inv(quat, self.data.qvel[0:3])
        q = np.array([self.data.qpos[self.qadr[i]] for i in range(16)])
        dq = np.array([self.data.qvel[self.vadr[i]] for i in range(16)])
        foot_z = [float(self.data.geom_xpos[g, 2]) - WHEEL_R for g in self.foot_gids]
        return {
            "z": float(self.data.qpos[2]),
            "vx": float(vel_b[0]),
            "pg0": float(pg[0]),
            "pg1": float(pg[1]),
            "pg2": float(pg[2]),
            "max_calf": float(np.max(np.abs(q[[2, 5, 8, 11]]))),
            "max_thigh_err": float(np.max(np.abs(q[[1, 4, 7, 10]] - STANDING_POSE[[1, 4, 7, 10]]))),
            "max_wvel": float(np.max(np.abs(dq[12:16]))),
            "min_foot_clr": float(min(foot_z)),
            "peak_tau": peak_tau,
        }


def run_all_gates(xml_path: Path, onnx_path: Path, power_cap: bool) -> list[GateResult]:
    sim = RunJumpSim(xml_path, onnx_path)
    tag = "cap=ON" if power_cap else "cap=OFF"
    results: list[GateResult] = []

    # G1: Static ONNX fixed point at exact standing_pose, cmd=0 (step-0 and 10-step settled)
    sim.reset()
    tgt = STANDING_POSE.copy()
    max_w_tgt = 0.0
    max_leg_err = 0.0
    for _ in range(10):
        _, tgt = sim.infer_once([0.0, 0.0, 0.0, 0.0, 0.0])
        max_w_tgt = max(max_w_tgt, float(np.max(np.abs(tgt[12:16]))))
        max_leg_err = max(max_leg_err, float(np.max(np.abs(tgt[:12] - STANDING_POSE[:12]))))
    g1_ok = max_w_tgt <= 1.5 and max_leg_err <= 0.30
    results.append(GateResult(
        f"G1_fixed_point[{tag}]",
        g1_ok,
        f"max|wheelT|={max_w_tgt:.2f} (<=1.5), max|legT-stand|={max_leg_err:.2f} (<=0.30)",
    ))

    # G2: 5.0 s pure idle stand
    sim.reset()
    snaps = [sim.step_control([0.0, 0.0, 0.0, 0.0, 0.0], power_cap) for _ in range(250)]
    tail = snaps[50:]
    z_min = min(s["z"] for s in tail)
    z_max = max(s["z"] for s in tail)
    pg0_max = max(abs(s["pg0"]) for s in tail)
    cf_max = max(s["max_calf"] for s in tail)
    th_max = max(s["max_thigh_err"] for s in tail)
    wv_max = max(s["max_wvel"] for s in tail)
    vx_max = max(abs(s["vx"]) for s in tail)
    g2_ok = (
        0.41 <= z_min and z_max <= 0.50 and pg0_max <= 0.08
        and cf_max <= 2.25 and th_max <= 0.28 and wv_max <= 1.5 and vx_max <= 0.15
    )
    results.append(GateResult(
        f"G2_idle_5s[{tag}]",
        g2_ok,
        f"z=[{z_min:.3f},{z_max:.3f}] |pg0|={pg0_max:.3f} cf={cf_max:.2f} thErr={th_max:.2f} wV={wv_max:.2f} |vx|={vx_max:.2f}",
    ))

    # G3: Vertical jump (dx=0) + 5.0 s post-jump idle hold (FC-2026-12-13-001 direct repro)
    sim.reset()
    for _ in range(20):
        sim.step_control([0.0, 0.0, 0.0, 0.0, 0.0], power_cap)
    max_clr = 0.0
    fell = False
    for k in range(80):
        ph = k / 80.0
        s = sim.step_control([0.0, 0.0, 1.0, ph, math.sin(math.pi * ph)], power_cap)
        max_clr = max(max_clr, s["min_foot_clr"])
        if s["pg2"] > -0.7 or s["z"] < 0.20:
            fell = True
    post = []
    for _ in range(250):
        s = sim.step_control([0.0, 0.0, 0.0, 0.0, 0.0], power_cap)
        post.append(s)
        if s["pg2"] > -0.7 or s["z"] < 0.20:
            fell = True
    tail = post[50:]
    pg0_max = max(abs(s["pg0"]) for s in tail)
    cf_max = max(s["max_calf"] for s in tail)
    th_max = max(s["max_thigh_err"] for s in tail)
    wv_max = max(s["max_wvel"] for s in tail)
    vx_max = max(abs(s["vx"]) for s in tail)
    g3_ok = (
        (not fell) and max_clr >= 0.12 and pg0_max <= 0.08
        and cf_max <= 2.25 and th_max <= 0.28 and wv_max <= 1.5 and vx_max <= 0.15
    )
    results.append(GateResult(
        f"G3_post_jump_5s[{tag}]",
        g3_ok,
        f"fell={fell} clr={max_clr:.2f}m |pg0|={pg0_max:.3f} cf={cf_max:.2f} thErr={th_max:.2f} wV={wv_max:.2f} |vx|={vx_max:.2f}",
    ))

    # G4: Accel -> Cruise -> Full Decel Braking -> Stop (0.8 and 2.0 m/s)
    for v_tgt in (0.8, 2.0):
        sim.reset()
        fell = False
        cruise_vxs = []
        decel_pg0 = 0.0
        # 1.5 s accel & cruise
        for k in range(75):
            vc = min(v_tgt, v_tgt * (k + 1) / 25.0)
            s = sim.step_control([vc, 0.0, 0.0, 0.0, 0.0], power_cap)
            if k >= 45:
                cruise_vxs.append(s["vx"])
            if s["pg2"] > -0.7 or s["z"] < 0.20:
                fell = True
        # 3.0 s decel & hold at 0.0 (ramped down at 2.5 m/s^2 like brainstem)
        stop_tail = []
        vc = v_tgt
        for k in range(150):
            vc = max(0.0, vc - 2.5 * 0.02)
            s = sim.step_control([vc, 0.0, 0.0, 0.0, 0.0], power_cap)
            decel_pg0 = max(decel_pg0, abs(s["pg0"]))
            if s["pg2"] > -0.7 or s["z"] < 0.20:
                fell = True
            if k >= 85:
                stop_tail.append(s)
        mean_vx = float(np.mean(cruise_vxs))
        pg0_s = max(abs(s["pg0"]) for s in stop_tail)
        cf_s = max(s["max_calf"] for s in stop_tail)
        wv_s = max(s["max_wvel"] for s in stop_tail)
        vx_s = max(abs(s["vx"]) for s in stop_tail)
        g4_ok = (
            (not fell) and abs(mean_vx - v_tgt) <= 0.35 and decel_pg0 <= 0.24
            and pg0_s <= 0.08 and cf_s <= 2.25 and wv_s <= 1.5 and vx_s <= 0.15
        )
        results.append(GateResult(
            f"G4_decel_{v_tgt:.1f}to0[{tag}]",
            g4_ok,
            f"fell={fell} cruiseVx={mean_vx:.2f} decelPg0={decel_pg0:.3f} stop(|pg0|={pg0_s:.3f} cf={cf_s:.2f} wV={wv_s:.2f} |vx|={vx_s:.2f})",
        ))

    # G5: Mid-run leap at 1.5 m/s -> rollout -> decel to stop
    sim.reset()
    fell = False
    max_clr = 0.0
    for k in range(60):
        vc = min(1.5, 1.5 * (k + 1) / 25.0)
        s = sim.step_control([vc, 0.0, 0.0, 0.0, 0.0], power_cap)
        if s["pg2"] > -0.7 or s["z"] < 0.20:
            fell = True
    for k in range(80):
        ph = k / 80.0
        s = sim.step_control([1.5, 0.0, 1.0, ph, math.sin(math.pi * ph)], power_cap)
        max_clr = max(max_clr, s["min_foot_clr"])
        if s["pg2"] > -0.7 or s["z"] < 0.20:
            fell = True
    for _ in range(30):
        s = sim.step_control([1.5, 0.0, 0.0, 0.0, 0.0], power_cap)
        if s["pg2"] > -0.7 or s["z"] < 0.20:
            fell = True
    vc = 1.5
    stop_tail = []
    for k in range(150):
        vc = max(0.0, vc - 2.5 * 0.02)
        s = sim.step_control([vc, 0.0, 0.0, 0.0, 0.0], power_cap)
        if s["pg2"] > -0.7 or s["z"] < 0.20:
            fell = True
        if k >= 85:
            stop_tail.append(s)
    pg0_s = max(abs(s["pg0"]) for s in stop_tail)
    cf_s = max(s["max_calf"] for s in stop_tail)
    wv_s = max(s["max_wvel"] for s in stop_tail)
    vx_s = max(abs(s["vx"]) for s in stop_tail)
    g5_ok = (
        (not fell) and max_clr >= 0.12 and pg0_s <= 0.08
        and cf_s <= 2.25 and wv_s <= 1.5 and vx_s <= 0.15
    )
    results.append(GateResult(
        f"G5_runjump_1.5_stop[{tag}]",
        g5_ok,
        f"fell={fell} clr={max_clr:.2f}m stop(|pg0|={pg0_s:.3f} cf={cf_s:.2f} wV={wv_s:.2f} |vx|={vx_s:.2f})",
    ))
    return results


def main() -> int:
    parser = argparse.ArgumentParser(description="FC-2026-12-13-001 runjump closed-loop regression gate")
    parser.add_argument("--onnx", type=Path, required=True, help="Path to runjump model.onnx")
    parser.add_argument("--xml", type=Path, required=True, help="Path to thunder_v5.xml")
    parser.add_argument(
        "--modes",
        choices=["both", "uncapped", "capped"],
        default="both",
        help="Run uncapped (live hardware), capped (1200W/900W), or both",
    )
    args = parser.parse_args()

    caps = [False, True] if args.modes == "both" else ([False] if args.modes == "uncapped" else [True])
    all_res: list[GateResult] = []
    for cap in caps:
        all_res.extend(run_all_gates(args.xml, args.onnx, power_cap=cap))

    failed = 0
    for r in all_res:
        status = "PASS" if r.passed else "FAIL"
        print(f"[{status}] {r.name:<28} {r.summary}")
        if not r.passed:
            failed += 1
    print(f"\nSummary: {len(all_res) - failed}/{len(all_res)} passed")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
