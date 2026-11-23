use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Args, Subcommand, ValueEnum};
use doso_core::kinematics::thunder_motor_model_for_can_id;
use doso_core::{
    flat_index_to_leg_can, MitCmd16, MitTarget, ProprioFrame, NUM_JOINTS, NUM_LEGS,
    WHEEL_START_INDEX,
};
use doso_hal::{BenchNullHal, HalBackend};
use doso_safety::{SafetyConfig, SafetyGate};

pub const CANONICAL_JOINT_NAMES: [&str; NUM_JOINTS] = [
    "FR_hip", "FR_thigh", "FR_calf", "FL_hip", "FL_thigh", "FL_calf", "RR_hip", "RR_thigh",
    "RR_calf", "RL_hip", "RL_thigh", "RL_calf", "FR_wheel", "FL_wheel", "RR_wheel", "RL_wheel",
];

pub const MAX_SAFE_WHEEL_TEST_DQ: f64 = 8.0;
pub const MAX_SAFE_WHEEL_TEST_KD: f64 = 2.0;
pub const MAX_SAFE_JOG_DELTA_RAD: f64 = 0.35;
pub const MAX_SAFE_JOG_KP: f64 = 40.0;
pub const MAX_SAFE_JOG_KD: f64 = 5.0;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HwBackendKind {
    Socketcan,
    Bench,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LegSelector {
    Fr,
    Fl,
    Rr,
    Rl,
    All,
}

impl LegSelector {
    fn wheel_indices(self) -> &'static [usize] {
        match self {
            Self::Fr => &[12],
            Self::Fl => &[13],
            Self::Rr => &[14],
            Self::Rl => &[15],
            Self::All => &[12, 13, 14, 15],
        }
    }
}

#[derive(Debug, Args)]
pub struct HwArgs {
    /// Hardware backend (`socketcan` on RDK S100P real robot, `bench` for offline/benchtop dry run).
    #[arg(long, value_enum, default_value_t = HwBackendKind::Socketcan, env = "DOSO_HAL_BACKEND")]
    pub backend: HwBackendKind,

    /// Comma-separated 4-leg SocketCAN interface names in `[FR,FL,RR,RL]` order.
    #[arg(long, default_value = "can0,can2,can1,can3")]
    pub can_ifaces: String,

    #[command(subcommand)]
    pub action: HwCommand,
}

#[derive(Debug, Subcommand)]
pub enum HwCommand {
    /// Scan all 16 motors (`can0..can3`, IDs 1..=4) and report online status, angle, voltage, temp, and faults.
    Ping {
        #[arg(long, default_value_t = 1500)]
        timeout_ms: u64,
        /// Return exit 0 even when fewer than 16 motors respond.
        #[arg(long, default_value_t = false)]
        allow_partial: bool,
    },
    /// Stream 16-axis joint angles, velocities, torques, temperatures, and faults.
    Joints {
        #[arg(long, default_value_t = 10)]
        count: usize,
        #[arg(long, default_value_t = 10.0)]
        hz: f64,
        #[arg(long, default_value_t = false)]
        continuous: bool,
    },
    /// Poll 16-motor Vbus voltages and check pack voltage bounds (40V..60V).
    Voltage {
        #[arg(long, default_value_t = 24)]
        samples: usize,
    },
    /// Passive (motors disabled) leg-mapping check: move each joint by hand to verify FR/FL/RR/RL wiring.
    VerifyLegs {
        #[arg(long, default_value_t = 0.08)]
        threshold_rad: f64,
        #[arg(long, default_value_t = 30)]
        timeout_s: u64,
    },
    /// Safety-gated suspended wheel velocity test (enforces kp=0, SafetyGate, auto-disable on exit).
    WheelTest {
        #[arg(long, value_enum, default_value_t = LegSelector::Fr)]
        leg: LegSelector,
        #[arg(long, default_value_t = 2.0)]
        dq: f64,
        #[arg(long, default_value_t = 0.5)]
        kd: f64,
        #[arg(long, default_value_t = 1500)]
        duration_ms: u64,
        /// Mandatory safety interlock confirming the robot is safely suspended with wheels off the ground.
        #[arg(long, default_value_t = false)]
        i_confirm_robot_is_suspended: bool,
    },
    /// Safety-gated suspended single leg-joint gentle jog (clamped delta/gains, SafetyGate, auto-disable).
    JointJog {
        /// Leg joint index `0..=11` (`0..2`=FR, `3..5`=FL, `6..8`=RR, `9..11`=RL).
        #[arg(long)]
        joint: usize,
        #[arg(long, default_value_t = 0.12)]
        delta_rad: f64,
        #[arg(long, default_value_t = 20.0)]
        kp: f64,
        #[arg(long, default_value_t = 2.0)]
        kd: f64,
        #[arg(long, default_value_t = 1200)]
        duration_ms: u64,
        /// Mandatory safety interlock confirming the robot is safely suspended in mid-air.
        #[arg(long, default_value_t = false)]
        i_confirm_robot_is_suspended: bool,
    },
    /// Read Hipnuc Hi91 IMU directly (`/dev/imu`) or via selected backend.
    Imu {
        #[arg(long, env = "DOSO_IMU_PORT", default_value = "/dev/imu")]
        port: String,
        #[arg(long, env = "DOSO_IMU_BAUD", default_value_t = 921_600)]
        baud: u32,
        #[arg(long, default_value_t = 20)]
        count: usize,
        #[arg(long, default_value_t = 10.0)]
        hz: f64,
    },
    /// Read YunZhuo serial transmitter (`/dev/yunzhuo`) or Linux joystick (`/dev/input/js0`).
    Remote {
        #[arg(long, env = "DOSO_REMOTE_PORT", default_value = "/dev/yunzhuo")]
        port: String,
        #[arg(long, env = "DOSO_JOYSTICK_DEV", default_value = "/dev/input/js0")]
        joystick: String,
        #[arg(long, default_value_t = 30)]
        count: usize,
        #[arg(long, default_value_t = 10.0)]
        hz: f64,
    },
    /// Write hardware zero offset to all 12 leg joints (requires explicit confirmation flag).
    SetZero {
        /// Mandatory calibration safety lock — writes mechanical zero to leg motor flash/RAM.
        #[arg(long, default_value_t = false)]
        i_confirm_calibrate_zero: bool,
    },
}

pub fn parse_can_ifaces(raw: &str) -> Result<[String; 4]> {
    let parts: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() != 4 {
        bail!(
            "--can-ifaces must specify exactly 4 comma-separated interfaces (FR,FL,RR,RL), got {}",
            parts.len()
        );
    }
    Ok([
        parts[0].clone(),
        parts[1].clone(),
        parts[2].clone(),
        parts[3].clone(),
    ])
}

fn open_hal(
    backend: HwBackendKind,
    ifaces: &[String; 4],
    allow_tx: bool,
) -> Result<Box<dyn HalBackend>> {
    match backend {
        HwBackendKind::Bench => Ok(Box::new(BenchNullHal::new(allow_tx))),
        HwBackendKind::Socketcan => {
            #[cfg(target_os = "linux")]
            {
                let refs = [
                    ifaces[0].as_str(),
                    ifaces[1].as_str(),
                    ifaces[2].as_str(),
                    ifaces[3].as_str(),
                ];
                let hal = doso_hal::SocketCanHal::open(refs, allow_tx)?;
                Ok(Box::new(hal))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (ifaces, allow_tx);
                bail!(
                    "SocketCAN hardware backend is only available on Linux (RDK S100P). Use `--backend bench` for offline dry-run tests on this host."
                );
            }
        }
    }
}

fn elapsed_us(t0: Instant) -> u64 {
    t0.elapsed().as_micros().max(1) as u64
}

fn print_joint_table(frame: &ProprioFrame, ifaces: &[String; 4]) -> usize {
    println!(
        "{:<3} {:<10} {:<9} {:<5} {:<6} {:>9} {:>9} {:>8} {:>7} {:>6} {:<4} {:<4}",
        "IDX",
        "JOINT",
        "BUS:ID",
        "MODEL",
        "STATE",
        "Q(rad)",
        "DQ(r/s)",
        "TAU(Nm)",
        "VBUS(V)",
        "TEMP",
        "MODE",
        "ERR"
    );
    let mut online_count = 0usize;
    for (idx, j) in frame.joints.iter().enumerate() {
        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
        let bus = &ifaces[leg as usize];
        let model = match thunder_motor_model_for_can_id(can_id) {
            Some(doso_core::MotorModel::Rs04) => "RS04",
            Some(doso_core::MotorModel::Rs02) => "RS02",
            None => "?",
        };
        if j.online {
            online_count += 1;
        }
        println!(
            "{:<3} {:<10} {:<9} {:<5} {:<6} {:>9.4} {:>9.3} {:>8.3} {:>7.2} {:>5.1}C {:<4} 0x{:02X}",
            idx,
            CANONICAL_JOINT_NAMES[idx],
            format!("{bus}:{can_id}"),
            model,
            if j.online { "ONLINE" } else { "OFF" },
            j.q,
            j.dq,
            j.tau,
            j.vbus_v,
            j.temp_c,
            j.status_code,
            j.error_bits
        );
    }
    online_count
}

pub fn run_ping(
    hal: &mut dyn HalBackend,
    ifaces: &[String; 4],
    timeout_ms: u64,
    allow_partial: bool,
) -> Result<usize> {
    let t0 = Instant::now();
    let deadline = Duration::from_millis(timeout_ms.max(100));
    let mut latest = ProprioFrame::default();
    while t0.elapsed() < deadline {
        latest = hal.sample_proprio(elapsed_us(t0));
        if latest.online_mask() == 0xFFFF && t0.elapsed() >= Duration::from_millis(250) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let online = print_joint_table(&latest, ifaces);
    let diag = hal.diagnostics();
    println!(
        "PING_SUMMARY: backend={} online={online}/{NUM_JOINTS} imu_online={} rx_frames={} tx_frames={}",
        diag.backend_name, latest.imu.online, diag.rx_frames, diag.tx_frames
    );
    if !allow_partial && online < NUM_JOINTS {
        bail!(
            "Only {online}/{NUM_JOINTS} motors responded within {timeout_ms}ms (pass --allow-partial to ignore missing motors)"
        );
    }
    Ok(online)
}

pub fn run_joints(
    hal: &mut dyn HalBackend,
    ifaces: &[String; 4],
    count: usize,
    hz: f64,
    continuous: bool,
) -> Result<()> {
    let period = Duration::from_secs_f64((1.0 / hz.clamp(0.5, 100.0)).max(0.01));
    let t0 = Instant::now();
    let mut iter = 0usize;
    while continuous || iter < count {
        let frame = hal.sample_proprio(elapsed_us(t0));
        println!(
            "--- Sample #{} (t={:.2}s, online={}/16, imu={}) ---",
            iter + 1,
            t0.elapsed().as_secs_f64(),
            frame.online_mask().count_ones(),
            frame.imu.online
        );
        print_joint_table(&frame, ifaces);
        iter += 1;
        if continuous || iter < count {
            thread::sleep(period);
        }
    }
    Ok(())
}

pub fn run_voltage(
    hal: &mut dyn HalBackend,
    ifaces: &[String; 4],
    samples: usize,
) -> Result<(f64, f64)> {
    let t0 = Instant::now();
    let mut latest = ProprioFrame::default();
    for _ in 0..samples.max(NUM_JOINTS) {
        latest = hal.sample_proprio(elapsed_us(t0));
        thread::sleep(Duration::from_millis(15));
    }
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut sum_v = 0.0;
    let mut valid_n = 0usize;
    for (idx, j) in latest.joints.iter().enumerate() {
        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
        let v = f64::from(j.vbus_v);
        let flag = if v > 1.0 && !(40.0..=60.0).contains(&v) {
            "WARN"
        } else if v > 1.0 {
            "OK"
        } else {
            "N/A"
        };
        if v > 1.0 {
            min_v = min_v.min(v);
            max_v = max_v.max(v);
            sum_v += v;
            valid_n += 1;
        }
        println!(
            "{:<3} {:<10} {:<9} online={:<5} vbus={:>6.2}V  [{flag}]",
            idx,
            CANONICAL_JOINT_NAMES[idx],
            format!("{}:{can_id}", ifaces[leg as usize]),
            j.online,
            v
        );
    }
    let avg_v = if valid_n > 0 {
        sum_v / valid_n as f64
    } else {
        0.0
    };
    if valid_n == 0 {
        min_v = 0.0;
        max_v = 0.0;
    }
    println!(
        "VOLTAGE_SUMMARY: valid={valid_n}/{NUM_JOINTS} min={min_v:.2}V max={max_v:.2}V avg={avg_v:.2}V"
    );
    Ok((min_v, max_v))
}

pub fn run_verify_legs(
    hal: &mut dyn HalBackend,
    ifaces: &[String; 4],
    threshold_rad: f64,
    timeout_s: u64,
) -> Result<()> {
    let t0 = Instant::now();
    // Collect baseline angles while motors remain strictly disabled.
    let mut baseline = ProprioFrame::default();
    for _ in 0..10 {
        baseline = hal.sample_proprio(elapsed_us(t0));
        thread::sleep(Duration::from_millis(10));
    }
    println!(
        "PASSIVE LEG VERIFY (motors disabled, threshold={threshold_rad:.3} rad, window={timeout_s}s)."
    );
    println!("Move each leg/wheel gently by hand to verify FR/FL/RR/RL mapping:");
    let deadline = Duration::from_secs(timeout_s.max(1));
    let mut last_reported = [0.0f64; NUM_JOINTS];
    while t0.elapsed() < deadline {
        let cur = hal.sample_proprio(elapsed_us(t0));
        for idx in 0..NUM_JOINTS {
            if !cur.joints[idx].online {
                continue;
            }
            let delta = cur.joints[idx].q - baseline.joints[idx].q;
            if delta.abs() >= threshold_rad && (delta - last_reported[idx]).abs() >= threshold_rad {
                let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                println!(
                    "MOVED: idx={idx:<2} joint={:<10} leg={} bus={}:{can_id} q0={:+.3} q={:+.3} delta={:+.3} rad",
                    CANONICAL_JOINT_NAMES[idx],
                    leg.label(),
                    ifaces[leg as usize],
                    baseline.joints[idx].q,
                    cur.joints[idx].q,
                    delta
                );
                last_reported[idx] = delta;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

pub fn validate_wheel_test_params(dq: f64, kd: f64, confirmed: bool) -> Result<(f64, f64)> {
    if !confirmed {
        bail!(
            "Refusing to energize wheels without `--i-confirm-robot-is-suspended` (suspend robot first!)"
        );
    }
    if !dq.is_finite() || !kd.is_finite() || kd <= 0.0 {
        bail!("Invalid wheel-test parameters: dq={dq}, kd={kd}");
    }
    let safe_dq = dq.clamp(-MAX_SAFE_WHEEL_TEST_DQ, MAX_SAFE_WHEEL_TEST_DQ);
    let safe_kd = kd.clamp(0.1, MAX_SAFE_WHEEL_TEST_KD);
    Ok((safe_dq, safe_kd))
}

fn passive_damping_cmd(leg_kd: f64, wheel_kd: f64) -> MitCmd16 {
    MitCmd16(std::array::from_fn(|i| MitTarget {
        q: 0.0,
        dq: 0.0,
        kp: 0.0,
        kd: if i < WHEEL_START_INDEX {
            leg_kd
        } else {
            wheel_kd
        },
        tau: 0.0,
    }))
}

pub fn run_wheel_test(
    hal: &mut dyn HalBackend,
    leg: LegSelector,
    dq: f64,
    kd: f64,
    duration_ms: u64,
    confirmed: bool,
) -> Result<()> {
    let (safe_dq, safe_kd) = validate_wheel_test_params(dq, kd, confirmed)?;
    let mut gate = SafetyGate::new(SafetyConfig {
        allow_motor_enable: true,
        min_upright_cos: -1.0, // suspended orientation may tilt slightly
        ..SafetyConfig::default()
    });
    let t0 = Instant::now();
    let p0 = hal.sample_proprio(elapsed_us(t0));
    let indices = leg.wheel_indices();
    println!(
        "WHEEL_TEST START: targets={indices:?} dq={safe_dq:+.2} rad/s kd={safe_kd:.2} kp=0.0 duration={duration_ms}ms"
    );

    hal.enable_motors()?;
    let run_res = (|| -> Result<()> {
        let steps = (duration_ms.clamp(200, 10_000) / 20).max(1);
        for step in 0..steps {
            let now_us = elapsed_us(t0);
            let p = hal.sample_proprio(now_us);
            let mut cmd = passive_damping_cmd(1.5, 0.5);
            // Hold leg joints gently at initial angles while spinning selected wheels with kp = 0.0
            for i in 0..NUM_LEGS {
                cmd.0[i] = MitTarget {
                    q: p0.joints[i].q,
                    dq: 0.0,
                    kp: 0.0,
                    kd: 2.0,
                    tau: 0.0,
                };
            }
            for &wi in indices {
                cmd.0[wi] = MitTarget {
                    q: 0.0,
                    dq: safe_dq,
                    kp: 0.0,
                    kd: safe_kd,
                    tau: 0.0,
                };
            }
            gate.filter_and_dispatch(hal, &p, now_us, true, None, &cmd)
                .map_err(|r| anyhow::anyhow!("SafetyGate tripped during wheel-test: {r:?}"))?;
            if step % 10 == 0 {
                let speeds: Vec<String> = indices
                    .iter()
                    .map(|&wi| format!("{}={:+.2}", CANONICAL_JOINT_NAMES[wi], p.joints[wi].dq))
                    .collect();
                println!("  step {step:3}/{steps}: {}", speeds.join(" "));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })();

    // Always damp & disable motors before returning
    let _ = hal.disable_motors(false);
    run_res?;
    println!("WHEEL_TEST_OK: wheels stopped and motors disabled.");
    Ok(())
}

pub fn validate_joint_jog_params(
    joint: usize,
    delta_rad: f64,
    kp: f64,
    kd: f64,
    confirmed: bool,
) -> Result<(f64, f64, f64)> {
    if !confirmed {
        bail!(
            "Refusing to energize joint without `--i-confirm-robot-is-suspended` (suspend robot first!)"
        );
    }
    if joint >= WHEEL_START_INDEX {
        bail!("--joint must be a leg joint index 0..=11 (use `hw wheel-test` for wheels 12..=15)");
    }
    if !delta_rad.is_finite() || !kp.is_finite() || !kd.is_finite() || kp <= 0.0 || kd <= 0.0 {
        bail!("Invalid joint-jog parameters: delta={delta_rad}, kp={kp}, kd={kd}");
    }
    Ok((
        delta_rad.clamp(-MAX_SAFE_JOG_DELTA_RAD, MAX_SAFE_JOG_DELTA_RAD),
        kp.clamp(1.0, MAX_SAFE_JOG_KP),
        kd.clamp(0.5, MAX_SAFE_JOG_KD),
    ))
}

pub fn run_joint_jog(
    hal: &mut dyn HalBackend,
    joint: usize,
    delta_rad: f64,
    kp: f64,
    kd: f64,
    duration_ms: u64,
    confirmed: bool,
) -> Result<()> {
    let (safe_delta, safe_kp, safe_kd) =
        validate_joint_jog_params(joint, delta_rad, kp, kd, confirmed)?;
    let mut gate = SafetyGate::new(SafetyConfig {
        allow_motor_enable: true,
        min_upright_cos: -1.0,
        ..SafetyConfig::default()
    });
    let t0 = Instant::now();
    let p0 = hal.sample_proprio(elapsed_us(t0));
    let q0 = p0.joints[joint].q;
    println!(
        "JOINT_JOG START: joint={joint} ({}) q0={q0:+.3} target={:+.3} kp={safe_kp:.1} kd={safe_kd:.1} duration={duration_ms}ms",
        CANONICAL_JOINT_NAMES[joint],
        q0 + safe_delta
    );

    hal.enable_motors()?;
    let run_res = (|| -> Result<()> {
        let steps = (duration_ms.clamp(400, 10_000) / 20).max(2);
        for step in 0..=steps {
            let now_us = elapsed_us(t0);
            let p = hal.sample_proprio(now_us);
            // Smooth triangle wave: 0 -> +delta -> 0 so joint always returns to q0
            let frac = step as f64 / steps as f64;
            let s = if frac <= 0.5 {
                frac * 2.0
            } else {
                (1.0 - frac) * 2.0
            };
            let q_target = q0 + safe_delta * s;
            let mut cmd = passive_damping_cmd(1.5, 0.5);
            cmd.0[joint] = MitTarget {
                q: q_target,
                dq: 0.0,
                kp: safe_kp,
                kd: safe_kd,
                tau: 0.0,
            };
            gate.filter_and_dispatch(hal, &p, now_us, true, None, &cmd)
                .map_err(|r| anyhow::anyhow!("SafetyGate tripped during joint-jog: {r:?}"))?;
            if step % 10 == 0 || step == steps {
                println!(
                    "  step {step:3}/{steps}: q_cmd={q_target:+.4} q_meas={:+.4} dq={:+.3} tau={:+.2}",
                    p.joints[joint].q, p.joints[joint].dq, p.joints[joint].tau
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })();

    let _ = hal.disable_motors(false);
    run_res?;
    println!("JOINT_JOG_OK: joint returned and motors disabled.");
    Ok(())
}

pub fn run_set_zero(hal: &mut dyn HalBackend, ifaces: &[String; 4], confirmed: bool) -> Result<()> {
    if !confirmed {
        bail!(
            "Refusing to write mechanical zero without `--i-confirm-calibrate-zero` (verify physical zero jig first!)"
        );
    }
    let t0 = Instant::now();
    let p = hal.sample_proprio(elapsed_us(t0));
    println!("Current leg angles BEFORE set-zero:");
    for (idx, joint_name) in CANONICAL_JOINT_NAMES.iter().enumerate().take(NUM_LEGS) {
        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
        println!(
            "  idx={idx:<2} {:<10} {}:{} q={:+.4} rad online={}",
            joint_name, ifaces[leg as usize], can_id, p.joints[idx].q, p.joints[idx].online
        );
    }
    hal.disable_motors(false)?;
    hal.calibrate_set_zero()?;
    println!("SET_ZERO_OK: 12 leg joints zero-calibrated.");
    Ok(())
}

pub fn run_hw(args: HwArgs) -> Result<()> {
    let ifaces = parse_can_ifaces(&args.can_ifaces)?;
    match args.action {
        HwCommand::Ping {
            timeout_ms,
            allow_partial,
        } => {
            // Enable reporting query frames (TX enabled for bringup/Vbus, motors stay disabled)
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            let _ = hal.disable_motors(false);
            run_ping(hal.as_mut(), &ifaces, timeout_ms, allow_partial)?;
        }
        HwCommand::Joints {
            count,
            hz,
            continuous,
        } => {
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            let _ = hal.disable_motors(false);
            run_joints(hal.as_mut(), &ifaces, count, hz, continuous)?;
        }
        HwCommand::Voltage { samples } => {
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            let _ = hal.disable_motors(false);
            run_voltage(hal.as_mut(), &ifaces, samples)?;
        }
        HwCommand::VerifyLegs {
            threshold_rad,
            timeout_s,
        } => {
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            let _ = hal.disable_motors(false);
            run_verify_legs(hal.as_mut(), &ifaces, threshold_rad, timeout_s)?;
        }
        HwCommand::WheelTest {
            leg,
            dq,
            kd,
            duration_ms,
            i_confirm_robot_is_suspended,
        } => {
            let _ = validate_wheel_test_params(dq, kd, i_confirm_robot_is_suspended)?;
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            run_wheel_test(
                hal.as_mut(),
                leg,
                dq,
                kd,
                duration_ms,
                i_confirm_robot_is_suspended,
            )?;
        }
        HwCommand::JointJog {
            joint,
            delta_rad,
            kp,
            kd,
            duration_ms,
            i_confirm_robot_is_suspended,
        } => {
            let _ =
                validate_joint_jog_params(joint, delta_rad, kp, kd, i_confirm_robot_is_suspended)?;
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            run_joint_jog(
                hal.as_mut(),
                joint,
                delta_rad,
                kp,
                kd,
                duration_ms,
                i_confirm_robot_is_suspended,
            )?;
        }
        HwCommand::Imu {
            port,
            baud,
            count,
            hz,
        } => {
            let period = Duration::from_secs_f64((1.0 / hz.clamp(1.0, 100.0)).max(0.01));
            let t0 = Instant::now();
            match args.backend {
                HwBackendKind::Bench => {
                    let mut hal = BenchNullHal::new(false);
                    for i in 0..count {
                        let imu = hal.sample_proprio(elapsed_us(t0)).imu;
                        println!(
                            "[{:02}] online={} quat=[{:+.4},{:+.4},{:+.4},{:+.4}] gyro=[{:+.3},{:+.3},{:+.3}] grav=[{:+.3},{:+.3},{:+.3}]",
                            i + 1,
                            imu.online,
                            imu.quat_wxyz[0],
                            imu.quat_wxyz[1],
                            imu.quat_wxyz[2],
                            imu.quat_wxyz[3],
                            imu.gyro_rad_s[0],
                            imu.gyro_rad_s[1],
                            imu.gyro_rad_s[2],
                            imu.projected_gravity[0],
                            imu.projected_gravity[1],
                            imu.projected_gravity[2]
                        );
                        thread::sleep(period);
                    }
                }
                HwBackendKind::Socketcan => {
                    #[cfg(target_os = "linux")]
                    {
                        let reader = doso_hal::SerialImuReader::open(&port, baud)?;
                        for i in 0..count {
                            let imu = reader.sample(elapsed_us(t0));
                            println!(
                                "[{:02}] port={port}@{baud} online={} quat=[{:+.4},{:+.4},{:+.4},{:+.4}] gyro=[{:+.3},{:+.3},{:+.3}] grav=[{:+.3},{:+.3},{:+.3}]",
                                i + 1,
                                imu.online,
                                imu.quat_wxyz[0],
                                imu.quat_wxyz[1],
                                imu.quat_wxyz[2],
                                imu.quat_wxyz[3],
                                imu.gyro_rad_s[0],
                                imu.gyro_rad_s[1],
                                imu.gyro_rad_s[2],
                                imu.projected_gravity[0],
                                imu.projected_gravity[1],
                                imu.projected_gravity[2]
                            );
                            thread::sleep(period);
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = (port, baud);
                        bail!("Direct serial IMU reading requires Linux (use --backend bench for dry-run)");
                    }
                }
            }
        }
        HwCommand::Remote {
            port,
            joystick,
            count,
            hz,
        } => {
            let period = Duration::from_secs_f64((1.0 / hz.clamp(1.0, 100.0)).max(0.01));
            let t0 = Instant::now();
            match args.backend {
                HwBackendKind::Bench => {
                    let mut hal = BenchNullHal::new(false);
                    for i in 0..count {
                        let pad = hal.sample_remote(elapsed_us(t0));
                        println!(
                            "[{:02}] active={} L=[{:+.2},{:+.2}] R=[{:+.2},{:+.2}] l1={} l2={} r1={} r2={} damp={}",
                            i + 1,
                            pad.active,
                            pad.lx,
                            pad.ly,
                            pad.rx,
                            pad.ry,
                            pad.l1,
                            pad.l2,
                            pad.r1,
                            pad.r2,
                            pad.damp_btn
                        );
                        thread::sleep(period);
                    }
                }
                HwBackendKind::Socketcan => {
                    #[cfg(target_os = "linux")]
                    {
                        let reader = doso_hal::LinuxRemoteInputReader::spawn(
                            Some(port.clone()),
                            joystick.clone(),
                        );
                        for i in 0..count {
                            let pad = reader.sample(elapsed_us(t0));
                            println!(
                                "[{:02}] serial={port} js={joystick} active={} L=[{:+.2},{:+.2}] R=[{:+.2},{:+.2}] l1={} l2={} r1={} r2={} damp={}",
                                i + 1,
                                pad.active,
                                pad.lx,
                                pad.ly,
                                pad.rx,
                                pad.ry,
                                pad.l1,
                                pad.l2,
                                pad.r1,
                                pad.r2,
                                pad.damp_btn
                            );
                            thread::sleep(period);
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = (port, joystick);
                        bail!("Direct YunZhuo/joystick reading requires Linux (use --backend bench for dry-run)");
                    }
                }
            }
        }
        HwCommand::SetZero {
            i_confirm_calibrate_zero,
        } => {
            if !i_confirm_calibrate_zero {
                bail!(
                    "Refusing to write mechanical zero without `--i-confirm-calibrate-zero` (verify physical zero jig first!)"
                );
            }
            let mut hal = open_hal(args.backend, &ifaces, true)?;
            run_set_zero(hal.as_mut(), &ifaces, i_confirm_calibrate_zero)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_ping_voltage_and_safety_gates_pass() {
        let ifaces = parse_can_ifaces("can0,can2,can1,can3").unwrap();
        let mut hal = BenchNullHal::new(true);
        let online = run_ping(&mut hal, &ifaces, 260, false).unwrap();
        assert_eq!(online, NUM_JOINTS);

        let (min_v, max_v) = run_voltage(&mut hal, &ifaces, 16).unwrap();
        assert!(
            min_v >= 40.0 && max_v <= 60.0,
            "vbus out of range: {min_v}..{max_v}"
        );

        // Safety confirmation locks must refuse unconfirmed motor tests & set-zero
        assert!(validate_wheel_test_params(2.0, 0.5, false).is_err());
        assert!(validate_joint_jog_params(0, 0.1, 20.0, 2.0, false).is_err());
        assert!(validate_joint_jog_params(12, 0.1, 20.0, 2.0, true).is_err());
        assert!(run_set_zero(&mut hal, &ifaces, false).is_err());

        // Clamping checks
        let (dq, kd) = validate_wheel_test_params(99.0, 99.0, true).unwrap();
        assert_eq!(dq, MAX_SAFE_WHEEL_TEST_DQ);
        assert_eq!(kd, MAX_SAFE_WHEEL_TEST_KD);
        let (delta, kp, jkd) = validate_joint_jog_params(3, -9.0, 500.0, 50.0, true).unwrap();
        assert_eq!(delta, -MAX_SAFE_JOG_DELTA_RAD);
        assert_eq!(kp, MAX_SAFE_JOG_KP);
        assert_eq!(jkd, MAX_SAFE_JOG_KD);

        // Confirmed benchtop wheel-test & joint-jog pass cleanly and leave motors disabled
        run_wheel_test(&mut hal, LegSelector::Fr, 2.0, 0.5, 200, true).unwrap();
        run_joint_jog(&mut hal, 0, 0.1, 20.0, 2.0, 400, true).unwrap();
        assert!(hal.motor_disable_confirmed());
    }
}
