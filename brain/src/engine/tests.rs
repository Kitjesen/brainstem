use super::special_moves::format_jump_trace_csv;
use super::types::*;
use super::*;
use doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
use doso_policy::JoystickJumpSpec;
use doso_safety::COMPRESSED_OVERVOLTAGE_BIT;

mod gesture_tests {
    use std::path::PathBuf;

    use doso_core::{FsmState, JointVec16, NUM_JOINTS, WHEEL_START_INDEX};
    use doso_hal::BenchNullHal;
    use doso_policy::LoadedPolicyPackage;
    use doso_safety::SafetyConfig;

    use super::{BatteryAlertLevel, BrainEngine, LowVoltageConfig};
    use crate::gestures::{GestureClip, GestureKeyframe, GesturePose};

    const STANDING: [f64; NUM_JOINTS] = [
        -0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0,
        0.0, 0.0,
    ];

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn standing_engine(policy_dir: &str) -> BrainEngine {
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models").join("packages").join(policy_dir),
        )
        .expect("baseline package must load");
        engine.register_policy(pkg, Some("active")).unwrap();
        engine.switch_profile("active").unwrap();
        engine
            .gestures
            .load_from_dir(&repo_root().join("data").join("gestures"))
            .expect("bundled 35 gestures must load");
        engine.enable_motors().unwrap();
        engine.tick_200hz(10_000);
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16(STANDING);
        engine
    }

    fn drive_to_completion(engine: &mut BrainEngine, start_us: u64, max_50hz_ticks: usize) -> u64 {
        let mut now_us = start_us;
        for _ in 0..(max_50hz_ticks * 4) {
            now_us += 5_000;
            engine.tick_200hz(now_us);
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        now_us
    }

    #[test]
    fn play_bow_returns_to_standing() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("play_bow").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);

        drive_to_completion(&mut engine, 20_000, 300);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.last_commanded_pose.0[WHEEL_START_INDEX..]
            .iter()
            .all(|v| v.abs() < 1e-12));
    }

    #[test]
    fn sit_and_lie_down_end_grounded() {
        for clip_name in ["sit", "lie_down"] {
            let mut engine = standing_engine("thunder_flat_v1_0_0");
            engine.play_gesture(clip_name).unwrap();
            assert_eq!(engine.fsm, FsmState::Transitioning);

            drive_to_completion(&mut engine, 20_000, 300);
            assert_eq!(
                engine.fsm,
                FsmState::Grounded,
                "{clip_name} must settle in Grounded"
            );
            let hold = engine
                .grounded_hold_pose
                .expect("grounded_hold_pose must be latched");
            assert!(
                hold.0[WHEEL_START_INDEX..].iter().all(|v| v.abs() < 1e-12),
                "{clip_name} grounded hold must brake all wheels to 0"
            );
        }
    }

    #[test]
    fn step_back_rolls_then_stops() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("step_back").unwrap();

        let mut saw_nonzero_wheel = false;
        let mut now_us = 20_000u64;
        for _ in 0..1200 {
            now_us += 5_000;
            engine.tick_200hz(now_us);
            if engine.fsm == FsmState::Transitioning
                && engine.last_commanded_pose.0[WHEEL_START_INDEX..]
                    .iter()
                    .any(|v| v.abs() > 0.5)
            {
                saw_nonzero_wheel = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_nonzero_wheel, "step_back must drive wheel velocity");
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(
            engine.last_commanded_pose.0[WHEEL_START_INDEX..]
                .iter()
                .all(|v| v.abs() < 1e-12),
            "step_back completion must zero wheels"
        );
    }

    #[test]
    fn refuses_stand_up_clips() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        for forbidden in ["stand_up", "wake_stand"] {
            engine
                .gestures
                .upsert(GestureClip {
                    name: forbidden.into(),
                    description: "forbidden".into(),
                    keeps_wheels: false,
                    start_pose: GesturePose::Standing,
                    end_pose: GesturePose::Standing,
                    duration_ms: None,
                    keyframes: vec![GestureKeyframe {
                        target_pose: STANDING,
                        counts: 5,
                    }],
                })
                .unwrap();
            let err = engine.play_gesture(forbidden).unwrap_err();
            assert!(err.to_string().contains("StandUp"));
        }
    }

    #[test]
    fn play_gesture_enforces_safety_guards() {
        // 1. Disabled motors refused even if FSM is Standing.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine
            .safety
            .disable_motors(engine.hal.as_mut(), false)
            .unwrap();
        let err = engine.play_gesture("play_bow").unwrap_err();
        assert!(err.to_string().contains("motors are disabled"));

        // 2. Yunzhuo remote ownership blocks gRPC gesture trigger.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.arbiter.preempt_yunzhuo(10_000);
        let err = engine.play_gesture("play_bow").unwrap_err();
        assert!(err.to_string().contains("YUNZHUO"));

        // 3. No active policy loaded is refused.
        let mut bare = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        bare.enable_motors().unwrap();
        bare.fsm = FsmState::Standing;
        let err = bare.play_gesture("bow").unwrap_err();
        assert!(err.to_string().contains("no active locomotion policy"));
    }

    #[test]
    fn height_mode_starts_handover_after_gesture() {
        let mut engine = standing_engine("thunder_height_v1_0_0");
        assert!(engine.height.supported);
        engine.height.clear_handover();
        assert!(!engine.height.is_handover_active());

        engine.play_gesture("play_bow").unwrap();
        drive_to_completion(&mut engine, 20_000, 300);

        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(
            engine.height.is_handover_active(),
            "height profile must smooth-handover after gesture finishes"
        );
    }

    #[test]
    fn sit_down_interrupts_running_gesture() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("dance").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);

        // Advance a few ticks mid-dance, then interrupt with SitDown.
        for i in 1..=20u64 {
            engine.tick_200hz(20_000 + i * 5_000);
        }
        assert_eq!(engine.fsm, FsmState::Transitioning);
        engine.sit_down().unwrap();
        // Must first recover to Standing (StandUp with pending_sit_down=true) before sitting!
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::StandUp {
                pending_sit_down: true,
                ..
            })
        ));
        // Duplicate L2 during recovery must NOT abort standing recovery.
        engine.sit_down().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::StandUp {
                pending_sit_down: true,
                ..
            })
        ));

        drive_to_completion(&mut engine, 200_000, 450);
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.grounded_hold_pose.is_some());
    }

    #[test]
    fn stand_up_interrupts_running_gesture() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("sit_greet").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);

        for i in 1..=20u64 {
            engine.tick_200hz(20_000 + i * 5_000);
        }
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::StandUp {
                pending_sit_down: false,
                ..
            })
        ));

        drive_to_completion(&mut engine, 200_000, 250);
        assert_eq!(engine.fsm, FsmState::Standing);
    }

    #[test]
    fn joystick_interrupts_running_gesture() {
        // 1. App / gRPC non-zero walk velocity immediately interrupts gesture into Walking.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("dance").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.transition_task.is_none());

        // 2. Yunzhuo physical joystick push also immediately interrupts gesture into Walking.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("dance").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        let proprio = engine.hal.sample_proprio(25_000);
        let pad = doso_core::RemotePadState {
            active: true,
            ly: 0.6,
            ..Default::default()
        };
        engine.step_with_inputs(proprio, pad, 25_000, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.transition_task.is_none());
    }

    #[test]
    fn gesture_skips_tilt_and_hard_disable_lock() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.play_gesture("play_bow").unwrap();

        // Inject extreme tilt AND a >3.14 rad joint reading across 8 consecutive 200Hz ticks
        // (covering both intermediate 200Hz ticks and 50Hz gesture policy ticks).
        let mut now_us = 20_000u64;
        for _ in 0..8 {
            now_us += 5_000;
            let mut tilted = doso_core::ProprioFrame::default();
            tilted.imu.online = true;
            tilted.imu.projected_gravity = [0.98, 0.0, -0.10];
            for j in &mut tilted.joints {
                j.online = true;
                j.vbus_v = 50.0;
                j.vbus_updated_us = now_us;
                j.status_code = 2;
            }
            tilted.joints[2].q = 3.25;
            engine.inject_sim_state(tilted);
            engine.tick_200hz(now_us);

            // Gesture playback must NOT soft-damp on tilt and must NOT hard-disable/latch fault!
            assert!(engine.safety.motor_output_enabled());
            assert!(engine.safety.latched_fault().is_none());
            assert_eq!(engine.fsm, FsmState::Transitioning);
        }
    }

    #[test]
    fn two_tier_low_voltage_warns_at_44_5v_and_gracefully_sits_and_locks_at_43_0v() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.set_low_voltage_config(LowVoltageConfig {
            warn_v: 44.5,
            warn_clear_v: 45.2,
            critical_v: 43.0,
            lockout_release_v: 44.2,
            warn_debounce_ticks: 4,
            clear_debounce_ticks: 3,
            critical_debounce_ticks: 3,
            sit_timeout_ticks: 400,
        });

        let make_frame = |vbus: f32, now_us: u64| {
            let mut p = doso_core::ProprioFrame::default();
            p.imu.online = true;
            p.imu.timestamp_us = now_us;
            p.imu.projected_gravity = [0.0, 0.0, -1.0];
            for j in &mut p.joints {
                j.online = true;
                j.last_seen_us = now_us;
                j.vbus_v = vbus;
                j.vbus_updated_us = now_us;
                j.status_code = 2;
            }
            p
        };

        let mut now_us = 20_000u64;
        // 1) Tier 1 warning (< 44.5V): triggers BatteryAlertLevel::Low without interrupting Standing.
        for _ in 0..4 {
            now_us += 20_000;
            let p = make_frame(44.2, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Low);
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());

        // Hysteresis: 44.8V (< 45.2V) keeps Low alert latched.
        for _ in 0..5 {
            now_us += 20_000;
            let p = make_frame(44.8, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Low);

        // 2) Tier 2 critical (< 43.0V): sets Critical telemetry alert WITHOUT SitDown, disable, or lockout.
        for _ in 0..3 {
            now_us += 20_000;
            let p = make_frame(42.8, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Critical);
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());

        // Recovery into [44.2, 44.5)V steps Critical down to Low cleanly after clear_debounce_ticks.
        for _ in 0..3 {
            now_us += 20_000;
            let p = make_frame(44.3, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Low);
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Standing);

        // Charging back above 45.2V restores Normal alert.
        for _ in 0..4 {
            now_us += 20_000;
            let p = make_frame(45.5, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Normal);
    }

    #[test]
    fn handstand_policy_r2_toggle_envelope_and_sitdown_interlock() {
        let yaml = r#"
schema_version: 2
name: handstand_mock_v1
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model:
  file: "mock.onnx"
  step_dt_s: 0.02
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    clip: [-100.0, 100.0]
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  lower_limits: [-0.39, -3.00, 0.02, -0.39, -0.60, -3.00, -0.39, -0.70, -3.00, -0.39, -3.00, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.60, 3.00, 0.39, 3.00, -0.02, 0.39, 3.00, -0.02, 0.39, 0.70, 3.00, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 1.0
  vy_max: 0.6
  yaw_max: 7.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 2.0
    yaw_ramp_s: 0.0
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let hal = Box::new(BenchNullHal::new(true));
        let mut engine = BrainEngine::new(
            hal,
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("flat")).unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(!engine.handstand_enabled());

        // 0. Even when external nav/lingtu continuously renews remote stick delegation,
        // a handstand policy must NOT block YunZhuo R2 or clamp sticks through external delegation.
        let deleg = engine.set_remote_stick_delegation(true, 1_500, 4_990_000);
        assert!(!deleg.delegated);

        // 1. Pressing R2 in Standing enters Walking with handstand=ON
        let mut p = engine.hal.sample_proprio(5_000_000);
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        let mut pad = doso_core::RemotePadState {
            active: true,
            r2: true,
            rx: -0.5, // full right-stick left -> with gain 2.0 reaches full +7.5 yaw
            ..Default::default()
        };
        engine.step_with_inputs(p, pad, 5_000_000, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.handstand_enabled());
        assert!((engine.walk_command().yaw - 7.5).abs() < 1e-6);

        // Verify obs[6..10] has vx=0, vy=0, yaw*0.25=1.875, handstand_cmd=1.0
        let obs = &engine.latest_history().unwrap().observation;
        assert_eq!(obs.len(), 540);
        assert!((obs[540 - 54 + 8] - 1.875).abs() < 1e-6);
        assert!((obs[540 - 54 + 9] - 1.0).abs() < 1e-6);

        // 2. Vertical 89-deg handstand gravity must NOT trip SafetyGate (50Hz + 200Hz ticks!)
        pad.r2 = false;
        pad.rx = 0.0;
        let mut hs_p = engine.hal.sample_proprio(5_005_000);
        hs_p.imu.projected_gravity = [0.999, 0.05, 0.02];
        engine.step_with_inputs(hs_p, pad, 5_005_000, false); // 200Hz intermediate tick
        engine.step_with_inputs(hs_p, pad, 5_020_000, true); // 50Hz policy tick
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.latched_fault().is_none());

        // 3. Pressing L2 while inverted must defer SitDown and command handstand=OFF landing first
        pad.l2 = true;
        engine.step_with_inputs(hs_p, pad, 5_040_000, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(!engine.handstand_enabled());

        // 4. Once back upright on 4 wheels, L2 initiates SitDown normally
        pad.l2 = false;
        let mut up_p = engine.hal.sample_proprio(5_060_000);
        up_p.imu.projected_gravity = [0.0, 0.0, -1.0];
        engine.step_with_inputs(up_p, pad, 5_060_000, true);
        pad.l2 = true;
        engine.step_with_inputs(up_p, pad, 5_080_000, true);
        assert_eq!(engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn handstand_v3_0_supports_t2_9_5_pose_d_11_875_and_smooth_wz_power_ramp() {
        let yaml = r#"
schema_version: 2
name: thunder_handstand_v3_0_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model:
  file: mock.onnx
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  leg_rate_limit_rad_s: 12.0
  lower_limits: [-0.39, -3.0, 0.02, -0.39, -0.6, -3.0, -0.39, -0.7, -3.0, -0.39, -3.0, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.6, 3.0, 0.39, 3.0, -0.02, 0.39, 3.0, -0.02, 0.39, 0.7, 3.0, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.6 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }
command_limits:
  vx_max: 1.2
  vy_max: 0.5
  yaw_max: 9.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 1.25
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let hal = Box::new(BenchNullHal::new(true));
        let mut engine = BrainEngine::new(
            hal,
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("handstand")).unwrap();
        engine.switch_profile("handstand").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. T2 four-wheel small gyro (handstand=0): full right-stick commands +9.5 rad/s,
        // and default 0.35s wz ramp shaves the step spike (1st tick ~0.543 rad/s -> converges in ~18 ticks).
        let mut now_us = 5_000_000u64;
        let mut p = engine.hal.sample_proprio(now_us);
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        let mut pad = doso_core::RemotePadState {
            active: true,
            rx: -1.0,
            ..Default::default()
        };
        engine.step_with_inputs(p, pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(!engine.handstand_enabled());
        assert!((engine.walk_command().yaw - 9.5).abs() < 1e-6);
        let first_obs_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            first_obs_yaw > 0.4 && first_obs_yaw < 0.7,
            "first tick wz must ramp gently (~0.54 rad/s), got {first_obs_yaw}"
        );
        for _ in 0..20 {
            now_us += 20_000;
            let mut step_p = engine.hal.sample_proprio(now_us);
            step_p.imu.projected_gravity = [0.0, 0.0, -1.0];
            engine.step_with_inputs(step_p, pad, now_us, true);
        }
        let steady_t2_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            (steady_t2_yaw - 9.5).abs() < 1e-6,
            "T2 spin must converge to 9.5 rad/s, got {steady_t2_yaw}"
        );

        // 2. R2 toggle -> Pose D' vertical gyro (handstand=1): full right-stick unlocks 9.5 * 1.25 = 11.875 rad/s.
        pad.r2 = true;
        now_us += 20_000;
        let mut hs_p = engine.hal.sample_proprio(now_us);
        hs_p.imu.projected_gravity = [0.99, 0.02, 0.02];
        engine.step_with_inputs(hs_p, pad, now_us, true);
        assert!(engine.handstand_enabled());
        assert!(
            (engine.walk_command().yaw - 11.875).abs() < 1e-6,
            "Pose D' full stick must reach 11.875 rad/s, got {}",
            engine.walk_command().yaw
        );
        pad.r2 = false;
        for _ in 0..10 {
            now_us += 20_000;
            let mut step_p = engine.hal.sample_proprio(now_us);
            step_p.imu.projected_gravity = [0.99, 0.02, 0.02];
            engine.step_with_inputs(step_p, pad, now_us, true);
        }
        let steady_pose_d_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            (steady_pose_d_yaw - 11.875).abs() < 1e-6,
            "Pose D' spin must ramp cleanly to 11.875 rad/s, got {steady_pose_d_yaw}"
        );

        // 3. R2 landing (handstand=0): target immediately re-clamps to 9.5 rad/s while ramp eases down smoothly.
        pad.r2 = true;
        now_us += 20_000;
        let mut land_p = engine.hal.sample_proprio(now_us);
        land_p.imu.projected_gravity = [0.0, 0.0, -1.0];
        engine.step_with_inputs(land_p, pad, now_us, true);
        assert!(!engine.handstand_enabled());
        assert!((engine.walk_command().yaw - 9.5).abs() < 1e-6);

        // 4. Damp resets ramped yaw immediately to 0.
        engine.enter_damp();
        assert_eq!(engine.handstand_ramped_yaw, 0.0);
    }

    #[test]
    fn handstand_v3_0_yunzhuo_full_right_stick_reaches_full_t2_and_pose_d_yaw() {
        let yaml = r#"
schema_version: 2
name: thunder_handstand_v3_0_yz_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model:
  file: mock.onnx
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  leg_rate_limit_rad_s: 12.0
  lower_limits: [-0.39, -3.0, 0.02, -0.39, -0.6, -3.0, -0.39, -0.7, -3.0, -0.39, -3.0, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.6, 3.0, 0.39, 3.0, -0.02, 0.39, 3.0, -0.02, 0.39, 0.7, 3.0, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.6 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }
command_limits:
  vx_max: 1.2
  vy_max: 0.5
  yaw_max: 9.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 1.25
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let hal = Box::new(BenchNullHal::new(true));
        let mut engine = BrainEngine::new(
            hal,
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("handstand")).unwrap();
        engine.switch_profile("handstand").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut now_us = 5_000_000u64;
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };

        // Arm direction with centered sticks and centered knob.
        let mut p = engine.hal.sample_proprio(now_us);
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap0 = machine.update(&yz, now_us);
        assert!(snap0.direction_armed);
        assert_eq!(snap0.pad.h_enabled, Some(true));
        engine.step_with_inputs(p, snap0.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Physical stick within 10% deadzone (|rx_raw| = 0.08 -> pad.rx = -0.08) stays Standing at 0 yaw.
        now_us += 20_000;
        yz.right_stick = [-0.08, 0.0];
        let mut p1 = engine.hal.sample_proprio(now_us);
        p1.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap1 = machine.update(&yz, now_us);
        assert!((snap1.pad.rx + 0.08).abs() < 1e-6);
        engine.step_with_inputs(p1, snap1.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.walk_command().yaw, 0.0);

        // 2. Physical 15% stick deflection (pad.rx = -0.15) wakes Walking proportionally.
        now_us += 20_000;
        yz.right_stick = [-0.15, 0.0];
        let mut p2 = engine.hal.sample_proprio(now_us);
        p2.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap2 = machine.update(&yz, now_us);
        assert!((snap2.pad.rx + 0.15).abs() < 1e-6);
        engine.step_with_inputs(p2, snap2.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        let expected_15pct = 9.5 * (0.15 - 0.10) / 0.90;
        assert!(
            (engine.walk_command().yaw - expected_15pct).abs() < 1e-6,
            "15% physical stick should command {expected_15pct}, got {}",
            engine.walk_command().yaw
        );

        // 3. Full right stick with centered knob (pad.rx = -1.0) hits full T2 9.5 rad/s and keeps 0.35s ramp.
        now_us += 20_000;
        yz.right_stick = [-1.0, 0.0];
        let mut p3 = engine.hal.sample_proprio(now_us);
        p3.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap3 = machine.update(&yz, now_us);
        assert!((snap3.pad.rx + 1.0).abs() < 1e-6);
        engine.step_with_inputs(p3, snap3.pad, now_us, true);
        assert!(!engine.handstand_enabled());
        assert!(
            (engine.walk_command().yaw - 9.5).abs() < 1e-6,
            "YunZhuo full right stick with centered knob must reach T2 9.5 rad/s, got {}",
            engine.walk_command().yaw
        );
        let ramped_obs_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            ramped_obs_yaw > 0.5 && ramped_obs_yaw < 2.0,
            "0.35s wz power ramp should stay active during ramp-up, got {ramped_obs_yaw}"
        );

        // 4. R2 toggle -> Pose D' (handstand=1) with full right stick alone (pad.rx = -1.0) hits full 11.875 rad/s.
        now_us += 20_000;
        yz.r2 = true;
        let mut p4 = engine.hal.sample_proprio(now_us);
        p4.imu.projected_gravity = [0.99, 0.02, 0.02];
        let snap4 = machine.update(&yz, now_us);
        assert!(snap4.pad.r2);
        engine.step_with_inputs(p4, snap4.pad, now_us, true);
        assert!(engine.handstand_enabled());
        assert!(
            (engine.walk_command().yaw - 11.875).abs() < 1e-6,
            "YunZhuo full right stick with centered knob must reach Pose D' 11.875 rad/s, got {}",
            engine.walk_command().yaw
        );

        // 5. Adding knob on top (still clamped to -1.0) remains safely clamped to 11.875 rad/s.
        now_us += 20_000;
        yz.r2 = false;
        yz.knob = -1.0;
        let mut p5 = engine.hal.sample_proprio(now_us);
        p5.imu.projected_gravity = [0.99, 0.02, 0.02];
        let snap5 = machine.update(&yz, now_us);
        assert!((snap5.pad.rx + 1.0).abs() < 1e-6);
        engine.step_with_inputs(p5, snap5.pad, now_us, true);
        assert!(
            (engine.walk_command().yaw - 11.875).abs() < 1e-6,
            "Right stick + knob must stay clamped at 11.875 rad/s, got {}",
            engine.walk_command().yaw
        );
    }

    fn jump_test_yaml() -> &'static str {
        r#"
schema_version: 2
name: motion_jump_mock_v2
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
model:
  file: "mock.onnx"
  step_dt_s: 0.02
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
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.5, 0.5, 0.5, 2.0]
  lower_limits: [-1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -12.5, -12.5, -12.5, -12.5]
  upper_limits: [1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 12.5, 12.5, 12.5, 12.5]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
  stand_kp: { hip: 200.0, thigh: 200.0, calf: 200.0 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 1.0 }
capabilities:
  motion_jump:
    num_goal_frames: 10
    goal_frame_stride: 5
    total_policy_steps: 4
    blend_steps: 3
    wheel_virtual_kp: 17.0
    max_abs_gravity_y: 0.75
    landing_min_upright_cos: 0.70
    ref_joint_pos:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_joint_vel:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_root_quat_w:
      - [1.0, 0.0, 0.0, 0.0]
      - [1.0, 0.0, 0.0, 0.0]
"#
    }

    fn settle_standing_with_jump(engine: &mut BrainEngine, start_us: u64) -> u64 {
        let mut now_us = start_us;
        for _ in 0..super::JUMP_REQUIRED_STABLE_TICKS {
            now_us += 20_000;
            let p = standing_proprio(now_us, 50.4, 30.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        now_us
    }

    fn standing_proprio(now_us: u64, vbus_v: f32, temp_c: f32) -> doso_core::ProprioFrame {
        let mut p = doso_core::ProprioFrame {
            monotonic_us: now_us,
            ..doso_core::ProprioFrame::default()
        };
        p.imu.online = true;
        p.imu.timestamp_us = now_us;
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        for (i, j) in p.joints.iter_mut().enumerate() {
            j.online = true;
            j.last_seen_us = now_us;
            j.vbus_v = vbus_v;
            j.vbus_updated_us = now_us;
            j.status_code = 2;
            j.temp_c = temp_c;
            j.q = STANDING[i];
        }
        p
    }

    fn register_mock_jump(engine: &mut BrainEngine) {
        let pkg = LoadedPolicyPackage::load_and_verify(
            jump_test_yaml(),
            b"mock-jump",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        // Also tests auto-binding "backflip" slot when slot == None
        engine.register_policy(pkg, None).unwrap();
    }

    #[test]
    fn motion_jump_preconditions_block_every_unsafe_state() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let active_before = engine.policies.active_name().to_string();
        register_mock_jump(&mut engine);
        assert_eq!(
            engine.jump_policy_name().as_deref(),
            Some("motion_jump_mock_v2")
        );
        // Registering `kind: custom` jump policy must NOT change active locomotion profile!
        assert_eq!(engine.policies.active_name(), active_before);

        // 1. Even before 25 settled ticks, jump is ready immediately and arm works if called.
        let mut now_us = 100_000;
        let st_early = engine.jump_status(now_us);
        assert!(
            st_early.ready_for_jump,
            "jump should be ready without 0.5s settle wait: {:?}",
            st_early.block_reasons
        );
        engine.set_jump_armed(true, now_us).unwrap();
        assert!(engine.jump_status(now_us).armed);

        // 2. Arm TTL (> 15s) expires armed indicator, yet unarmed HTTP trigger still succeeds directly.
        let expired_us = now_us + super::JUMP_ARM_TTL_US + 5_000;
        let mut p_exp = standing_proprio(expired_us, 50.4, 30.0);
        p_exp.imu.timestamp_us = expired_us;
        engine.step_with_inputs(
            p_exp,
            doso_core::RemotePadState::default(),
            expired_us,
            true,
        );
        assert!(!engine.jump_status(expired_us).armed);
        now_us = expired_us;

        // 3. Low battery (< 46.5V), overtemp (72C), tilted, moving wheels, and crouched pose do NOT block!
        let mut low_bat = standing_proprio(now_us + 20_000, 45.0, 30.0);
        low_bat.monotonic_us = now_us + 20_000;
        engine.record_proprio(low_bat);
        assert!(engine.jump_status(now_us + 20_000).ready_for_jump);

        let mut hot = standing_proprio(now_us + 40_000, 50.4, 72.0);
        hot.monotonic_us = now_us + 40_000;
        engine.record_proprio(hot);
        assert!(engine.jump_status(now_us + 40_000).ready_for_jump);

        let mut moving_wheel = standing_proprio(now_us + 60_000, 50.4, 30.0);
        moving_wheel.joints[12].dq = 0.6;
        engine.record_proprio(moving_wheel);
        assert!(engine.jump_status(now_us + 60_000).ready_for_jump);

        let mut crouched = standing_proprio(now_us + 80_000, 50.4, 30.0);
        crouched.joints[1].q -= 0.45;
        engine.record_proprio(crouched);
        assert!(engine.jump_status(now_us + 80_000).ready_for_jump);

        let mut tilted = standing_proprio(now_us + 100_000, 50.4, 30.0);
        tilted.imu.projected_gravity = [0.40, 0.0, -0.91];
        engine.record_proprio(tilted);
        assert!(engine.jump_status(now_us + 100_000).ready_for_jump);

        // 4. Real structural blockers (motors_disabled / fsm_not_standing) still refuse jump,
        //    and re-enabled Standing allows immediate unarmed trigger_jump(t, true).
        engine.disable_motors(false).unwrap();
        let dis_reasons = engine.jump_status(now_us + 120_000).block_reasons;
        assert!(dis_reasons.contains(&"motors_disabled".to_string()));
        assert!(dis_reasons.contains(&"fsm_not_standing".to_string()));
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let t_up = drive_to_completion(&mut engine, now_us + 140_000, 200);
        assert!(engine.trigger_jump(t_up, true).is_ok());

        // 5. Zero-command Walking (after exiting handstand) settles cleanly and allows R1 trigger,
        //    whereas active handstand blocks R1 and lets R2 (even with LT high!) toggle handstand=OFF.
        let mut hs_eng = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let hs_pkg = LoadedPolicyPackage::load_and_verify(
            r#"
schema_version: 2
name: hs_test_walk
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    history: { length: 10, layout: frame_major, order: oldest_first, padding: repeat_first }
    obs: [ang_vel, gravity, cmd_vel, cmd_handstand, dof_pos_12, dof_vel_16, last_action]
action_decode: { scale_per_group: [0.25, 0.5, 0.5, 8.0] }
gains: { kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }, kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 } }
capabilities:
  handstand: { max_abs_gravity_y: 0.65, min_gravity_x: -0.55, max_gravity_z: 0.45 }
"#,
            b"mock-hs",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        hs_eng.register_policy(hs_pkg, Some("flat")).unwrap();
        register_mock_jump(&mut hs_eng);
        hs_eng.enable_motors().unwrap();
        hs_eng.stand_up().unwrap();
        drive_to_completion(&mut hs_eng, 20_000, 200);
        let mut t = settle_standing_with_jump(&mut hs_eng, 200_000);

        // Press R2 -> enters Walking with handstand=true
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                r2: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert!(hs_eng.handstand_enabled());
        assert!(!hs_eng.jump_status(t).ready_for_jump);

        // Press R1 while handstand active -> refused (stays Walking handstand)
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                r1: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert_eq!(hs_eng.fsm, FsmState::Walking);
        assert!(hs_eng.handstand_enabled());

        // Press R2 (even with lt=true!) -> NEVER hijacked by jump, exits handstand cleanly!
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                lt: true,
                r2: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert_eq!(hs_eng.fsm, FsmState::Walking);
        assert!(!hs_eng.handstand_enabled());

        // Settle 0.5s in zero-command upright Walking -> ready_for_jump becomes true & single R1 triggers jump!
        let mut t = settle_standing_with_jump(&mut hs_eng, t);
        assert!(
            hs_eng.jump_status(t).ready_for_jump,
            "zero-cmd walking must become jump-ready: {:?}",
            hs_eng.jump_status(t).block_reasons
        );
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                r1: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert_eq!(hs_eng.fsm, FsmState::Transitioning);
        assert!(hs_eng.jump_status(t).active);
    }

    #[test]
    fn motion_jump_200hz_wheel_integration_survives_inverted_and_blends_to_standing() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let active_before = engine.policies.active_name().to_string();
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);

        // Step 0 armed trigger succeeds and clears armed flag (single-shot)
        engine.set_jump_armed(true, now_us).unwrap();
        let launched = engine.trigger_jump(now_us, true).unwrap();
        assert_eq!(launched, "motion_jump_mock_v2");
        assert!(!engine.jump_status(now_us).armed);
        assert_eq!(engine.fsm, FsmState::Transitioning);

        // Execute 4 policy steps (x 4 200Hz ticks = 16 ticks), including fully inverted upside-down pg=[0, 0, +1]!
        // Give wheel 12 constant velocity dq = 2.0 rad/s on 200Hz ticks so trapezoidal integration accumulates wheel_q_rel
        // and drives intermediate 200Hz wheel dq_cmd changes.
        let mut wheel12_dq_200hz = Vec::new();
        for tick in 0..16u64 {
            now_us += 5_000;
            let is_pol = tick % 4 == 0;
            let mut p = standing_proprio(now_us, 50.4, 32.0);
            p.imu.projected_gravity = if (4..12).contains(&tick) {
                [0.0, 0.0, 1.0] // completely inverted mid-flip!
            } else {
                [0.0, 0.0, -1.0]
            };
            p.imu.gyro_rad_s = [0.0, -8.0, 0.0];
            p.joints[12].dq = 2.0;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_pol);
            assert!(
                engine.safety.latched_fault().is_none(),
                "backflip pitch must never trip SafetyGate"
            );
            assert_eq!(engine.fsm, FsmState::Transitioning);
            let st = engine.jump_status(now_us);
            assert!(st.active);
            if !is_pol && !st.in_blend {
                wheel12_dq_200hz.push(engine.last_active_mit.unwrap().0 .0[12].dq);
            }
        }
        // Verify 200Hz non-policy ticks actively update wheel dq_cmd as wheel_q_rel integrates (-17 * q_rel)
        assert!(wheel12_dq_200hz.len() >= 6);
        assert!(
            wheel12_dq_200hz[1] < wheel12_dq_200hz[0] && wheel12_dq_200hz[2] < wheel12_dq_200hz[1],
            "200Hz ticks must refresh wheel dq_cmd monotonically: {:?}",
            wheel12_dq_200hz
        );
        // After step 4 finished upright, `in_blend` should be active
        assert!(engine.jump_status(now_us).in_blend);
        assert!((engine.jump_status(now_us).min_upright_cos + 1.0).abs() < 1e-6);

        // Finish 4 blend ticks @ 50Hz -> smoothly returns to Standing with active profile preserved!
        for _ in 0..4 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 50.4, 32.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.policies.active_name(), active_before);
        let done = engine.jump_status(now_us);
        assert!(!done.active);
        assert_eq!(done.last_outcome, "completed");

        // Zero cooldown: immediately ready for single-button YunZhuo R1 re-jump without waiting!
        let mut t_r1 = settle_standing_with_jump(&mut engine, now_us + 20_000);
        assert!(engine.jump_status(t_r1).ready_for_jump);
        t_r1 += 20_000;
        let r1_pad = doso_core::RemotePadState {
            active: true,
            r1: true,
            ..Default::default()
        };
        let r1_p = standing_proprio(t_r1, 50.4, 32.0);
        engine.step_with_inputs(r1_p, r1_pad, t_r1, true);
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.jump_status(t_r1).active);
    }

    #[test]
    fn motion_jump_landing_grace_and_non_collapsing_recovery() {
        // 1. Mid-flip lateral roll does NOT trip SafetyGate (keeps Transitioning until post-landing check)
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        engine.set_jump_armed(true, now_us).unwrap();
        engine.trigger_jump(now_us, true).unwrap();

        now_us += 20_000;
        let mut rolled = standing_proprio(now_us, 50.4, 30.0);
        rolled.imu.projected_gravity = [0.0, 0.85, 0.0];
        engine.step_with_inputs(rolled, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.safety.latched_fault().is_none());

        // 2. Momentary deep tilt (cos=0.20 < 0.35) gets full 1.0s grace window instead of instant drop,
        //    and blends cleanly to Standing once upright recovers.
        let mut engine2 = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine2);
        let mut t2 = settle_standing_with_jump(&mut engine2, 100_000);
        engine2.set_jump_armed(true, t2).unwrap();
        engine2.trigger_jump(t2, true).unwrap();
        for step in 0..4 {
            t2 += 20_000;
            let mut p = standing_proprio(t2, 50.4, 30.0);
            if step == 3 {
                p.imu.projected_gravity = [0.98, 0.0, -0.20]; // deep transient tilt cos=0.20
            }
            engine2.step_with_inputs(p, doso_core::RemotePadState::default(), t2, true);
        }
        assert_eq!(engine2.fsm, FsmState::Transitioning);
        assert!(engine2.jump_status(t2).active);
        assert!(!engine2.jump_status(t2).in_blend);
        t2 += 20_000;
        engine2.step_with_inputs(
            standing_proprio(t2, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            t2,
            true,
        );
        assert_eq!(engine2.fsm, FsmState::Transitioning);
        assert!(engine2.jump_status(t2).in_blend);

        // 3. Sustained tilt (cos=0.52) past 1.0s grace window hands over to active Walking balance recovery (never Damping).
        let mut engine3 = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine3);
        let mut t3 = settle_standing_with_jump(&mut engine3, 100_000);
        engine3.set_jump_armed(true, t3).unwrap();
        engine3.trigger_jump(t3, true).unwrap();
        for step in 0..(4 + super::MOTION_JUMP_LANDING_GRACE_TICKS) {
            t3 += 20_000;
            let mut p = standing_proprio(t3, 50.4, 30.0);
            if step >= 3 {
                p.imu.projected_gravity = [0.85, 0.0, -0.52];
            }
            engine3.step_with_inputs(p, doso_core::RemotePadState::default(), t3, true);
            assert_ne!(engine3.fsm, FsmState::Damping);
        }
        assert_eq!(engine3.fsm, FsmState::Walking);
        assert!(engine3.safety.motor_output_enabled());
        assert_eq!(engine3.walk_command(), doso_core::WalkCommand::default());
        assert!(engine3
            .jump_status(t3)
            .last_outcome
            .starts_with("landed_tilted_walk_recover"));

        // 4. Sustained inverted landing (cos=-0.80) past grace blends into stiff Standing hold (never Damping).
        let mut engine4 = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine4);
        let mut t4 = settle_standing_with_jump(&mut engine4, 100_000);
        engine4.set_jump_armed(true, t4).unwrap();
        engine4.trigger_jump(t4, true).unwrap();
        for step in 0..(4 + super::MOTION_JUMP_LANDING_GRACE_TICKS) {
            t4 += 20_000;
            let mut p = standing_proprio(t4, 50.4, 30.0);
            if step >= 3 {
                p.imu.projected_gravity = [0.60, 0.0, 0.80]; // upside-down cos = -0.80
            }
            engine4.step_with_inputs(p, doso_core::RemotePadState::default(), t4, true);
            assert_ne!(engine4.fsm, FsmState::Damping);
        }
        assert_eq!(engine4.fsm, FsmState::Transitioning);
        assert!(engine4.jump_status(t4).in_blend);
        assert!(engine4
            .jump_status(t4)
            .last_outcome
            .starts_with("landed_inverted_hold"));
        for _ in 0..4 {
            t4 += 20_000;
            let mut p = standing_proprio(t4, 50.4, 30.0);
            p.imu.projected_gravity = [0.60, 0.0, 0.80];
            engine4.step_with_inputs(p, doso_core::RemotePadState::default(), t4, true);
            assert_ne!(engine4.fsm, FsmState::Damping);
        }
        assert_eq!(engine4.fsm, FsmState::Standing);
        assert!(engine4.safety.motor_output_enabled());
        assert!(engine4.last_commanded_kp.0[0] > 150.0);
        assert!(engine4
            .jump_status(t4)
            .last_outcome
            .starts_with("landed_inverted_hold"));
    }

    #[test]
    fn motion_jump_records_blackbox_trace_across_200hz_and_blend() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        engine.set_jump_armed(true, now_us).unwrap();
        engine.trigger_jump(now_us, true).unwrap();
        assert!(engine.jump_trace.is_empty());

        for tick in 0..13u64 {
            now_us += 5_000;
            let mut p = standing_proprio(now_us, 52.3, 31.0);
            p.joints[1].dq = -4.0;
            p.joints[1].tau = 40.0; // -160 W regenerative braking on FR thigh
            engine.step_with_inputs(
                p,
                doso_core::RemotePadState::default(),
                now_us,
                tick % 4 == 0,
            );
        }
        assert_eq!(engine.jump_trace.len(), 13);
        assert!(engine.jump_trace.iter().all(|s| s.in_blend == 0));
        assert!((engine.jump_trace[0].p_net_w + 160.0).abs() < 1e-2);
        assert!((engine.jump_trace[0].p_regen_w - 160.0).abs() < 1e-2);
        assert!((engine.jump_trace[0].vbus_max - 52.3).abs() < 1e-2);

        let csv = super::format_jump_trace_csv(&engine.jump_trace);
        assert!(csv.starts_with("t_ms,step,in_blend,vbus_min,vbus_max,p_net_w,p_regen_w"));
        assert!(csv.contains(",qdes15\n"));

        // Finish blend ticks and confirm trace stays capped and clears cleanly on re-trigger
        for _ in 0..4 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 52.3, 31.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.jump_trace.len(), 17);
        assert_eq!(engine.jump_trace.last().unwrap().in_blend, 1);

        let t_next = settle_standing_with_jump(&mut engine, now_us + 20_000);
        engine.trigger_jump(t_next, true).unwrap();
        assert!(engine.jump_trace.is_empty());
    }

    #[test]
    fn joystick_broadjump_settle_phase_ellipse_and_cooldown() {
        let yaml = r#"
schema_version: 2
name: thunder_jump_v0_0_9_unit
kind: locomotion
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
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - cmd_joystick_jump
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.60
    max_dx_m: 0.70
    max_dy_m: 0.45
    cooldown_s: 1.50
    entry_settle_ticks: 5
"#;
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        assert_eq!(pkg.graph.manifest().inputs[0].total_dim(), 255);
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();

        let mut now_us = 1_000_000;
        let p0 = standing_proprio(now_us, 52.0, 35.0);
        engine.step_with_inputs(p0, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Trigger with out-of-ellipse command (1.4, 0.9) -> must clamp onto (0.70, 0.45) ellipse!
        let st = engine.trigger_broadjump(1.4, 0.9, now_us).unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        assert_eq!(st.pending_settle_ticks, 5);
        let ellipse = (st.cmd_dx / 0.70).powi(2) + (st.cmd_dy / 0.45).powi(2);
        assert!((ellipse - 1.0).abs() < 1e-6);

        // 5 settle ticks feed [0,0,0,0,0]
        for _ in 0..5 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 52.0, 35.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            let obs = &engine.latest_history().unwrap().observation;
            assert_eq!(obs.len(), 255);
            assert_eq!(&obs[250..255], &[0.0, 0.0, 0.0, 0.0, 0.0]);
        }
        // Next 80 ticks feed active phase 0 -> 1
        for k in 0..80 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 52.0, 35.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            let obs = &engine.latest_history().unwrap().observation;
            let ph = k as f64 / 80.0;
            assert!((obs[252] - 1.0).abs() < 1e-9);
            assert!((obs[253] - ph).abs() < 1e-9);
            assert!((obs[254] - (std::f64::consts::PI * ph).sin()).abs() < 1e-9);
        }
        // Completed -> back to idle and immediately ready for re-trigger with 0 settle delay in Walking!
        assert!(!engine.is_broadjump_active());
        let st2 = engine.trigger_broadjump(0.0, 0.0, now_us + 20_000).unwrap();
        assert_eq!(st2.pending_settle_ticks, 0);
        assert!(st2.active);
    }

    fn make_mock_locomotion_pkg(name: &str, stand_pose12: &[f64; 12]) -> LoadedPolicyPackage {
        let pose_str = format!(
            "[{}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, 0.0, 0.0, 0.0, 0.0]",
            stand_pose12[0],
            stand_pose12[1],
            stand_pose12[2],
            stand_pose12[3],
            stand_pose12[4],
            stand_pose12[5],
            stand_pose12[6],
            stand_pose12[7],
            stand_pose12[8],
            stand_pose12[9],
            stand_pose12[10],
            stand_pose12[11],
        );
        let yaml = format!(
            r#"
schema_version: 2
name: {name}
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: {pose_str}
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-0.41, -3.14, 0.0, -0.41, -3.14, -3.14, -0.41, -3.14, -6.28, -0.41, -3.14, 0.0, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [0.41, 3.14, 3.14, 0.41, 3.14, 0.0, 0.41, 3.14, 0.0, 0.41, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: {{ hip: 90.0, thigh: 90.0, calf: 90.0 }}
  kd: {{ hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }}
  stand_kd: {{ hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }}
"#
        );
        LoadedPolicyPackage::load_and_verify(
            &yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap()
    }

    fn pose_proprio(now_us: u64, q12: &[f64; 12]) -> doso_core::ProprioFrame {
        let mut p = standing_proprio(now_us, 50.0, 32.0);
        for (k, &q) in q12.iter().enumerate() {
            p.joints[k].q = q;
        }
        p
    }

    #[test]
    fn safe_elbow_full_lifecycle_never_exceeds_5_5_and_parks_at_zero() {
        use crate::stance_transition::{is_all_elbow_pose, E_POSE, X_POSE, X_SIT_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        engine.switch_profile("elbow").unwrap();

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_SIT_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();

        // 1. Grounded [0;12] + elbow active -> stand_up() chains X StandUp -> XToElbow StanceFlip -> Standing(E_POSE)
        engine.stand_up().unwrap();
        let mut saw_x2e = false;
        let mut max_abs_rear_calf = 0.0_f64;
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            max_abs_rear_calf = max_abs_rear_calf
                .max(q_track[8].abs())
                .max(q_track[11].abs());
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "stance_x_to_elbow" {
                saw_x2e = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_x2e);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // 2. Standing in All-Elbow -> sit_down() MUST chain ElbowToX StanceFlip -> X SitDown -> Grounded [0;12]!
        engine.sit_down().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert_eq!(
            engine.status_snapshot(now_us).gesture_name,
            "stance_elbow_to_x"
        );
        let mut saw_e2x = false;
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            max_abs_rear_calf = max_abs_rear_calf
                .max(q_track[8].abs())
                .max(q_track[11].abs());
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "stance_elbow_to_x" {
                saw_e2x = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_e2x);
        assert_eq!(engine.fsm, FsmState::Grounded);
        let hold = engine.grounded_hold_pose.expect("parked at X zero");
        assert!(
            hold.0[..12].iter().all(|v| v.abs() < 1e-3),
            "All-Elbow SitDown must ALWAYS park at [0;12] (got {:?})",
            &hold.0[..12]
        );
        assert!(
            max_abs_rear_calf < 4.90,
            "Rear calves must never approach -6.18 (peak={max_abs_rear_calf:.3})"
        );
    }

    #[test]
    fn stance_flip_enforces_level_ground_interlock_and_refuses_slumped_elbow_standup() {
        use crate::stance_transition::{is_all_elbow_pose, E_POSE, X_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        // 1. Standing switch on +5 deg slope succeeds without overly defensive slope refusal,
        //    switching cleanly to mock_elbow on E_POSE, then back to mock_x.
        let mut tilted = pose_proprio(now_us, &X_POSE);
        tilted.imu.projected_gravity = [-0.09, 0.0, -0.996];
        engine.step_with_inputs(tilted, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = crate::stance_transition::leg12_to_joint16(&X_POSE);
        engine.switch_profile("elbow").unwrap();
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            let mut p = pose_proprio(now_us, &q_track);
            p.imu.projected_gravity = [-0.09, 0.0, -0.996];
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_50);
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.policies.active_name(), "mock_elbow");
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // Reset back onto X_POSE on mock_x for Walking X -> elbow verification.
        engine.disable_motors(false).unwrap();
        engine.switch_profile("stairs").unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.last_commanded_pose = crate::stance_transition::leg12_to_joint16(&X_POSE);

        // 2. On level ground, stationary Walking X -> elbow settles and runs StanceFlip -> E_POSE
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.fsm = FsmState::Walking;
        engine.walk_cmd = doso_core::WalkCommand::default();
        engine.switch_profile("elbow").unwrap();
        let mut saw_x2e = false;
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "stance_x_to_elbow" {
                saw_x2e = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_x2e);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // 3. If slumped on belly in Grounded with rear calves still on All-Elbow branch, refuse StandUp!
        engine.disable_motors(false).unwrap();
        now_us += 20_000;
        let slumped = [
            0.0, -0.5, 1.0, 0.0, 0.5, -1.0, 0.0, 2.2, -4.8, 0.0, -2.2, 4.8,
        ];
        engine.step_with_inputs(
            pose_proprio(now_us, &slumped),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        let err = engine.stand_up().unwrap_err();
        assert!(err.to_string().contains("X-zero"), "err={err}");
    }

    #[test]
    fn motion_jump_590d_feeds_200hz_gyro_gravity_even_if_imu_pg_frozen() {
        let yaml_590 = r#"
schema_version: 2
name: motion_jump_gyro_590_mock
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
model:
  file: "mock.onnx"
  step_dt_s: 0.02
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
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.5, 0.5, 0.5, 2.0]
  lower_limits: [-1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -12.5, -12.5, -12.5, -12.5]
  upper_limits: [1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 12.5, 12.5, 12.5, 12.5]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  motion_jump:
    num_goal_frames: 10
    goal_frame_stride: 5
    total_policy_steps: 20
    blend_steps: 5
    ref_joint_pos:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_joint_vel:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_root_quat_w:
      - [1.0, 0.0, 0.0, 0.0]
"#;
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_590,
            b"mock-jump-590",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, None).unwrap();

        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        engine.set_jump_armed(true, now_us).unwrap();
        let launched = engine.trigger_jump(now_us, true).unwrap();
        assert_eq!(launched, "motion_jump_gyro_590_mock");

        // Feed ~90 deg nose-up rotation (~pi/2 over 0.16s at -9.817 rad/s) while imu.projected_gravity stays frozen!
        for tick in 0..33u64 {
            now_us += 5_000;
            let is_pol = tick % 4 == 0;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.imu.projected_gravity = [0.0, 0.0, -1.0]; // intentionally frozen!
            p.imu.gyro_rad_s = [0.0, -9.817_477_042, 0.0];
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_pol);
        }
        let packed = engine
            .policies
            .get("motion_jump_gyro_590_mock")
            .unwrap()
            .graph
            .packed_input_f64(0);
        assert_eq!(packed.len(), 590);
        // Latest frame (k=4) gyro_gravity term indices in term_major layout: [4*3..4*3+3] -> [12, 13, 14]
        let gx = packed[12];
        let gz = packed[14];
        assert!(
            gx < -0.90 && gz.abs() < 0.25,
            "expected rotated gyro_gravity near [-1,0,0] even when imu_pg is frozen, got [{gx}, {}, {gz}]",
            packed[13]
        );
    }

    #[test]
    fn broadjump_hw_guard_dynamic_impedance_half_load_and_bounds() {
        let mut p = standing_proprio(1_000_000, 52.0, 35.0);
        let mut cmd = doso_core::MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd.0[i] = doso_core::MitTarget {
                q: p.joints[i].q + 1.2,
                dq: 0.0,
                kp: 90.0,
                kd: 6.93,
                tau: 0.0,
            };
            p.joints[i].dq = -10.0;
        }
        let spec = doso_policy::JoystickJumpSpec {
            dynamic_landing_impedance: true,
            axis_torque_caps_nm: Some([45.0, 65.0, 65.0]),
            regen_power_cap_w: 1_550.0,
            regen_joint_cap_w: 480.0,
            ..doso_policy::JoystickJumpSpec::default()
        };
        let low = [
            -0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4, -35.0,
            -35.0, -35.0, -35.0,
        ];
        let high = [
            0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85, 35.0, 35.0, 35.0,
            35.0,
        ];

        // 1a. Normal soft-landing window (phase = 0.48, mild dq=-1.5): exact dynamic Kp/Kd targets
        let mut p_mild = standing_proprio(1_000_000, 52.0, 35.0);
        let mut cmd_mild = doso_core::MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd_mild.0[i] = doso_core::MitTarget {
                q: p_mild.joints[i].q + 0.10,
                dq: 0.0,
                kp: 90.0,
                kd: 6.93,
                tau: 0.0,
            };
            p_mild.joints[i].dq = -1.5;
        }
        let mild_land = BrainEngine::apply_broadjump_hw_guard(
            &cmd_mild,
            &p_mild,
            spec,
            true,
            0.48,
            Some((&low, &high)),
        );
        assert!((mild_land.0[0].kp - 68.0).abs() < 1e-6);
        assert!((mild_land.0[0].kd - 8.5).abs() < 1e-6);
        assert!((mild_land.0[1].kp - 44.0).abs() < 1e-6);
        assert!((mild_land.0[1].kd - 9.8).abs() < 1e-6);

        // 1b. Harsh landing window (phase = 0.48, dq=-10.0 saturating leg_bounds):
        //     keeps dynamic landing Kp/Kd targets and leg_bounds clamp without torque/regen reduction!
        let safe_land =
            BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.48, Some((&low, &high)));
        assert!((safe_land.0[0].kp - 68.0).abs() < 1e-6);
        assert!((safe_land.0[1].kp - 44.0).abs() < 1e-6);
        assert!((safe_land.0[0].kd - 8.5).abs() < 1e-6);
        assert!((safe_land.0[1].kd - 9.8).abs() < 1e-6);
        for i in 0..WHEEL_START_INDEX {
            assert!(
                safe_land.0[i].q >= low[i] - 1e-9 && safe_land.0[i].q <= high[i] + 1e-9,
                "joint {i} q={} out of leg bounds [{}, {}]",
                safe_land.0[i].q,
                low[i],
                high[i]
            );
        }

        // 2. Motoring takeoff (phase = 0.20): full Kp=90, NO artificial axis torque/power caps!
        let mut p_takeoff = standing_proprio(1_000_000, 52.0, 35.0);
        for i in 0..WHEEL_START_INDEX {
            p_takeoff.joints[i].dq = 4.0;
        }
        let spec_mot = doso_policy::JoystickJumpSpec {
            motor_power_cap_w: Some(1_400.0),
            ..spec
        };
        let safe_mot = BrainEngine::apply_broadjump_hw_guard(
            &cmd,
            &p_takeoff,
            spec_mot,
            true,
            0.20,
            Some((&low, &high)),
        );
        assert!((safe_mot.0[1].kp - 90.0).abs() < 1e-6);
        let mut p_pos_after = 0.0;
        for i in 0..WHEEL_START_INDEX {
            let tau_i = safe_mot.0[i].kp * (safe_mot.0[i].q - p_takeoff.joints[i].q)
                - safe_mot.0[i].kd * p_takeoff.joints[i].dq;
            p_pos_after += (tau_i * p_takeoff.joints[i].dq).max(0.0);
        }
        assert!(
            p_pos_after > 1_400.5,
            "motoring takeoff must not be artificially capped: {p_pos_after}"
        );

        // 4. Custom configurable landing_kp / landing_kd / landing_phase_window in policy.yaml
        //    with non-90 nominal gains (kp=80, kd=5.0) must smoothly blend to exact custom targets.
        let mut cmd_custom = doso_core::MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd_custom.0[i] = doso_core::MitTarget {
                q: p_mild.joints[i].q + 0.05,
                dq: 0.0,
                kp: 80.0,
                kd: 5.0,
                tau: 0.0,
            };
        }
        let spec_custom = doso_policy::JoystickJumpSpec {
            dynamic_landing_impedance: true,
            landing_kp: [60.0, 36.0, 38.0],
            landing_kd: [9.0, 11.2, 10.5],
            landing_phase_window: [0.20, 0.30, 0.50, 0.65],
            ..spec
        };
        let custom_hold = BrainEngine::apply_broadjump_hw_guard(
            &cmd_custom,
            &p_mild,
            spec_custom,
            true,
            0.40,
            Some((&low, &high)),
        );
        assert!((custom_hold.0[0].kp - 60.0).abs() < 1e-6);
        assert!((custom_hold.0[1].kp - 36.0).abs() < 1e-6);
        assert!((custom_hold.0[2].kp - 38.0).abs() < 1e-6);
        assert!((custom_hold.0[0].kd - 9.0).abs() < 1e-6);
        assert!((custom_hold.0[1].kd - 11.2).abs() < 1e-6);
        assert!((custom_hold.0[2].kd - 10.5).abs() < 1e-6);
        let custom_outside = BrainEngine::apply_broadjump_hw_guard(
            &cmd_custom,
            &p_mild,
            spec_custom,
            true,
            0.70,
            Some((&low, &high)),
        );
        assert!((custom_outside.0[1].kp - 80.0).abs() < 1e-6);
        assert!((custom_outside.0[1].kd - 5.0).abs() < 1e-6);
    }

    #[test]
    fn runjump_slot_cruises_live_vx_leaps_instantly_and_coexists_with_broadjump() {
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_v0_0_17_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  stand_up_counts: 10
  sit_down_counts: 10
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.40
    cooldown_s: 1.5
    entry_settle_ticks: 5
    dynamic_landing_impedance: true
    axis_torque_caps_nm: [45.0, 65.0, 65.0]
    regen_power_cap_w: 1550.0
    regen_joint_cap_w: 480.0
"#;
        let yaml_rj = r#"
schema_version: 2
name: thunder_runjump_v0_0_18_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  stand_up_counts: 10
  sit_down_counts: 10
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 2.0
  vy_max: 0.4
  yaw_max: 1.0
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 2.0
    max_dy_m: 0.20
    cooldown_s: 1.2
    entry_settle_ticks: 5
    rolling_cruise: true
    dynamic_landing_impedance: true
    axis_torque_caps_nm: [45.0, 65.0, 65.0]
    regen_power_cap_w: 1550.0
    regen_joint_cap_w: 480.0
"#;
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg_bj = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let pkg_rj = LoadedPolicyPackage::load_and_verify(
            yaml_rj,
            b"mock-rj",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg_bj, Some("broadjump")).unwrap();
        engine.register_policy(pkg_rj, Some("runjump")).unwrap();
        assert_eq!(
            engine.policies.slots().get("broadjump").map(String::as_str),
            Some("thunder_jump_v0_0_17_mock")
        );
        assert_eq!(
            engine.policies.slots().get("runjump").map(String::as_str),
            Some("thunder_runjump_v0_0_18_mock")
        );

        engine.switch_profile("runjump").unwrap();
        let mut now_us = 1_000_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 100);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Push forward walk velocity -> enters Walking and ramps smoothly into obs[250]=1.60 while active=0
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 1.6,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        for _ in 0..20 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        let obs_cruise = &engine.latest_history().unwrap().observation;
        assert!((obs_cruise[250] - 1.6).abs() < 1e-9);
        assert_eq!(&obs_cruise[251..255], &[0.0, 0.0, 0.0, 0.0]);

        // P0-3: peek_broadjump_cmd tracks ramped_walk_cmd.vx (not raw target) and respects force_wheel_stop.
        engine.walk_cmd.vx = 0.0;
        assert!((engine.peek_broadjump_cmd()[0] - 1.6).abs() < 1e-9);
        engine.force_wheel_stop = true;
        assert_eq!(engine.peek_broadjump_cmd()[0], 0.0);
        engine.force_wheel_stop = false;
        engine.walk_cmd.vx = 1.6;

        // Trigger leap mid-run with dx=0.0 -> inherits live walk_cmd.vx=1.60 and fires with 0 settle ticks!
        let st = engine.trigger_broadjump(0.0, 0.35, now_us).unwrap();
        assert_eq!(st.pending_settle_ticks, 0);
        assert!(st.active);
        assert!((st.cmd_dx - 1.6).abs() < 1e-9);
        assert!((st.cmd_dy - 0.20).abs() < 1e-9);

        // Complete all 80 leap ticks, then verify next idle tick seamlessly resumes cruising at vx=1.60
        for _ in 0..80 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(!engine.is_broadjump_active());
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs_post = &engine.latest_history().unwrap().observation;
        assert!((obs_post[250] - 1.6).abs() < 1e-9);
        assert_eq!(obs_post[252], 0.0);

        // Negative forward speed must clamp to 0.0 (no reverse leap)
        let st_neg = engine
            .trigger_broadjump(-1.2, -0.5, now_us + 1_500_000)
            .unwrap();
        assert_eq!(st_neg.cmd_dx, 0.0);
        assert!((st_neg.cmd_dy + 0.20).abs() < 1e-9);
    }

    #[test]
    fn locomotion_v0_0_8b_full_speed_and_yunzhuo_full_right_stick_yaw() {
        let yaml_v8b = r#"
schema_version: 2
name: thunder_locomotion_v0_0_8b_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 10, layout: frame_major, order: oldest_first, padding: repeat_first }
    obs: [ang_vel, gravity, cmd_vel, dof_pos_12, dof_vel_16, last_action]
outputs: { action_tensor: actions }
action_decode: { scale_per_group: [0.125, 0.25, 0.25, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 3.8
  vy_max: 1.0
  yaw_max: 1.7
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
"#;
        let yaml_bj = r#"
schema_version: 2
name: thunder_bj_speed_guard_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode: { scale_per_group: [0.15, 0.5, 0.5, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 0.66
  vy_max: 0.4
  yaw_max: 1.0
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.4
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg_v8b = LoadedPolicyPackage::load_and_verify(
            yaml_v8b,
            b"mock-v8b",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let pkg_bj = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj-guard",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg_v8b, Some("flat")).unwrap();
        engine.register_policy(pkg_bj, Some("broadjump")).unwrap();
        engine.switch_profile("flat").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };
        now_us += 20_000;
        let snap0 = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap0.pad,
            now_us,
            true,
        );

        // Full left & right sticks under Normal mode reach full 3.8 m/s & 1.7 rad/s directly
        now_us += 20_000;
        yz.left_stick = [0.0, 1.0];
        yz.right_stick = [-1.0, 0.0];
        let snap1 = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap1.pad,
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.7).abs() < 1e-6);

        // SpeedMode::High preserves vx_max 3.8 m/s instead of capping down to 2.5 m/s
        engine.set_speed_mode(super::SpeedMode::High);
        now_us += 20_000;
        let snap2 = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap2.pad,
            now_us,
            true,
        );
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 4.2,
                vy: 0.5,
                yaw: 1.5,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);

        // Stop and switch to broadjump while YunZhuo stays healthy and SpeedMode::High remains active:
        // joystick_jump xy limits MUST NOT inflate to 2.5!
        yz.left_stick = [0.0, 0.0];
        yz.right_stick = [0.0, 0.0];
        now_us += 20_000;
        let snap_stop = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap_stop.pad,
            now_us,
            true,
        );
        assert!(engine.walk_command().is_zero());
        engine.switch_profile("broadjump").unwrap();
        for _ in 0..80 {
            now_us += 20_000;
            let snap_wait = machine.update(&yz, now_us);
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                snap_wait.pad,
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: -1.5,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 0.66).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.4).abs() < 1e-6);
    }

    #[test]
    fn climb_allows_steep_pitch_roll_and_inversion_without_tilt_trip() {
        let yaml_climb = r#"
schema_version: 2
name: thunder_climb_v2_7c_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 10, layout: frame_major, order: oldest_first, padding: repeat_first }
    obs: [ang_vel, gravity, cmd_vel, dof_pos_12, dof_vel_16, last_action]
outputs: { action_tensor: actions }
action_decode: { scale_per_group: [0.125, 0.25, 0.25, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  climb:
    max_abs_gravity_y: 0.55
    max_gravity_z: 0.35
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_climb,
            b"mock-climb",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("climb")).unwrap();
        engine.switch_profile("climb").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();

        for pg in [
            [-0.996, 0.05, -0.087], // ~85 deg nose-up platform climb
            [-0.985, 0.05, 0.174],  // ~100 deg steep nose-up pitch
            [0.996, -0.05, -0.087], // ~85 deg nose-down descent
            [0.0, 0.62, -0.78],     // lateral roll past legacy envelope
            [0.0, 0.0, 0.85],       // upside-down gravity projection
        ] {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.imu.projected_gravity = pg;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Walking);
            assert!(engine.safety.latched_fault().is_none());
            assert!(engine.safety.motor_output_enabled());
        }
    }

    #[test]
    fn backflip_auto_slot_does_not_collide_with_locomotion_jump_slot() {
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_loco_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode: { scale_per_group: [0.15, 0.5, 0.5, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump: { duration_s: 1.6, max_dx_m: 0.66, max_dy_m: 0.4 }
"#;
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let pkg_bj = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-loco-jump",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg_bj, Some("jump")).unwrap();
        register_mock_jump(&mut engine);

        assert_eq!(
            engine.policies.slots().get("jump").map(String::as_str),
            Some("thunder_jump_loco_mock")
        );
        assert_eq!(
            engine.policies.slots().get("backflip").map(String::as_str),
            Some("motion_jump_mock_v2")
        );
        assert_eq!(
            engine.jump_policy_name().as_deref(),
            Some("motion_jump_mock_v2")
        );
    }

    #[test]
    fn broadjump_200hz_subtick_preserves_leg_bounds_clamping() {
        let lower = [
            -0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4, -35.0,
            -35.0, -35.0, -35.0,
        ];
        let upper = [
            0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85, 35.0, 35.0, 35.0,
            35.0,
        ];
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_200hz_bounds_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  lower_limits: [-0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.4
    entry_settle_ticks: 0
    axis_torque_caps_nm: [45.0, 65.0, 65.0]
    regen_power_cap_w: 1550.0
    regen_joint_cap_w: 480.0
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj-200hz",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();

        // 50Hz tick records Normal { leg_bounds: Some((lower, upper)), .. }
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(matches!(
            engine.last_active_mit,
            Some((
                _,
                super::MitDispatchMode::Normal {
                    leg_bounds: Some(_),
                    ..
                }
            ))
        ));

        // 200Hz sub-tick with high joint speed near upper hip bound must clamp within [lower, upper]
        let trace_before = engine.jump_trace.len();
        now_us += 5_000;
        let mut p_fast = standing_proprio(now_us, 52.0, 35.0);
        p_fast.joints[0].q = 0.94;
        p_fast.joints[0].dq = -12.0;
        engine.step_with_inputs(p_fast, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.latched_fault().is_none());
        assert_eq!(engine.jump_trace.len(), trace_before + 1);
        let last_sample = engine.jump_trace.last().unwrap();
        for i in 0..WHEEL_START_INDEX {
            assert!(
                last_sample.q_des[i] >= lower[i] - 1e-9 && last_sample.q_des[i] <= upper[i] + 1e-9,
                "200Hz sub-tick leg {i} target {} out of bounds [{}, {}]",
                last_sample.q_des[i],
                lower[i],
                upper[i]
            );
        }
    }

    #[test]
    fn height_mode_speed_limits_are_independent_of_global_speed_mode() {
        let pkg_dir = repo_root().join("models").join("packages");
        let pkg_v8b =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_stairs_v0_0_13")).unwrap();
        let pkg_height =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_height_v1_0_0")).unwrap();
        let pkg_bj =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_broadjump_v0_0_19")).unwrap();
        let pkg_rj =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_runjump_v0_0_19")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg_v8b, Some("stairs")).unwrap();
        engine.register_policy(pkg_height, Some("height")).unwrap();
        engine.register_policy(pkg_bj, Some("broadjump")).unwrap();
        engine.register_policy(pkg_rj, Some("runjump")).unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Enable global SpeedMode::High and verify stairs stays strictly within (3.8, 1.0, 1.7)
        engine.set_speed_mode(super::SpeedMode::High);
        assert_eq!(engine.speed_mode(), super::SpeedMode::High);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 4.5,
                vy: -2.5,
                yaw: 2.5,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
        assert!((engine.walk_command().vy + 1.0).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.7).abs() < 1e-6);

        // Stop motion cleanly before switching to height_th3f11 while SpeedMode::High stays active
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        engine.switch_profile("height").unwrap();
        for _ in 0..50 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.speed_mode(), super::SpeedMode::High);

        // gRPC / direct velocity command must clamp strictly to height_th3f11 bounds (1.5, 0.6, 1.0)
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.5,
                vy: -2.0,
                yaw: 2.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 1.5).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.6).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.0).abs() < 1e-6);

        // YunZhuo full stick under global SpeedMode::High must also clamp strictly to (1.5, -0.6, 1.0)
        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };
        now_us += 20_000;
        let s0 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s0.pad, now_us, true);
        now_us += 20_000;
        yz.left_stick = [1.0, 1.0];
        yz.right_stick = [-1.0, 0.0];
        let s1 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s1.pad, now_us, true);
        assert!((engine.walk_command().vx - 1.5).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.6).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.0).abs() < 1e-6);

        // Zero sticks and step stationary frames before switching to broadjump / runjump
        yz.left_stick = [0.0, 0.0];
        yz.right_stick = [0.0, 0.0];
        for _ in 0..20 {
            now_us += 20_000;
            let sw = machine.update(&yz, now_us);
            engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), sw.pad, now_us, true);
        }

        for (slot, exp_vx) in [("broadjump", 0.66_f64), ("runjump", 2.2_f64)] {
            engine.switch_profile(slot).unwrap();
            for _ in 0..100 {
                now_us += 20_000;
                let sw = machine.update(&yz, now_us);
                engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), sw.pad, now_us, true);
                if engine.fsm == FsmState::Standing {
                    break;
                }
            }
            engine
                .set_walk_velocity(doso_core::WalkCommand {
                    vx: 3.0,
                    vy: -2.0,
                    yaw: 2.5,
                })
                .unwrap();
            assert!(
                (engine.walk_command().vx - exp_vx).abs() < 1e-6,
                "{slot} vx expected {exp_vx}, got {}",
                engine.walk_command().vx
            );
            assert!(
                (engine.walk_command().vy + 0.4).abs() < 1e-6,
                "{slot} vy expected -0.4, got {}",
                engine.walk_command().vy
            );
            assert!(
                (engine.walk_command().yaw - 1.0).abs() < 1e-6,
                "{slot} yaw must remain capped at 1.0 under SpeedMode::High, got {}",
                engine.walk_command().yaw
            );
            engine
                .set_walk_velocity(doso_core::WalkCommand::default())
                .unwrap();
        }

        // Verify platform, elbow, handstand, and flat also stay strictly bound to policy.yaml under SpeedMode::High
        for (pkg_name, slot, exp_vx, exp_vy, exp_yaw) in [
            ("thunder_flat_v1_0_0", "flat", 2.5_f64, 1.0_f64, 1.0_f64),
            ("thunder_platform_v2_8_0", "platform", 1.8, 0.5, 0.9),
            ("thunder_elbow_v0_6_5", "elbow", 2.2, 1.0, 1.7),
            ("thunder_handstand_v3_0_0", "handstand", 1.2, 0.5, 9.5),
        ] {
            let pkg = LoadedPolicyPackage::load_from_dir(pkg_dir.join(pkg_name)).unwrap();
            engine.register_policy(pkg, Some(slot)).unwrap();
            engine.disable_motors(false).unwrap();
            engine.switch_profile(slot).unwrap();
            engine.enable_motors().unwrap();
            engine.fsm = FsmState::Standing;
            engine
                .set_walk_velocity(doso_core::WalkCommand {
                    vx: 5.0,
                    vy: -5.0,
                    yaw: 15.0,
                })
                .unwrap();
            assert!(
                (engine.walk_command().vx - exp_vx).abs() < 1e-6,
                "{slot} vx under High expected {exp_vx}, got {}",
                engine.walk_command().vx
            );
            assert!(
                (engine.walk_command().vy + exp_vy).abs() < 1e-6,
                "{slot} vy under High expected -{exp_vy}, got {}",
                engine.walk_command().vy
            );
            assert!(
                (engine.walk_command().yaw - exp_yaw).abs() < 1e-6,
                "{slot} yaw under High expected {exp_yaw}, got {}",
                engine.walk_command().yaw
            );
            engine
                .set_walk_velocity(doso_core::WalkCommand::default())
                .unwrap();
        }
    }

    #[test]
    fn recovery_v0_0_13_seeds_rate_limit_from_fallen_pose_and_enables_wheel_assist() {
        let pkg_dir = repo_root().join("models").join("packages");
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();
        let flat_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();

        let fallen_q: [f64; NUM_JOINTS] = [
            -0.05, -1.35, 2.65, 0.05, 1.35, -2.65, 0.05, 1.35, -2.65, -0.05, -1.35, 2.65, 0.0, 0.0,
            0.0, 0.0,
        ];
        let make_fallen_proprio = |ts_us: u64| {
            let mut p = standing_proprio(ts_us, 50.4, 30.0);
            p.imu.projected_gravity = [0.0, 0.0, 1.0];
            for (i, &q) in fallen_q.iter().enumerate() {
                p.joints[i].q = q;
            }
            p
        };
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            make_fallen_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );

        let tok = engine
            .recovery
            .enter("test_rec_v002", true, now_us)
            .unwrap();
        engine.enable_motors().unwrap();
        engine
            .recovery
            .enable(&tok, JointVec16(fallen_q), now_us)
            .unwrap();
        {
            let rec_name = engine.recovery.policy_name().unwrap().to_owned();
            let pkg = engine.policies.get_mut(&rec_name).unwrap();
            engine
                .recovery
                .start(&tok, "test_rec_v002", pkg, now_us)
                .unwrap();
        }

        // Tick 0 @ 50Hz: leg targets must slew from fallen_q (max delta <= 7.4 * 0.02 = 0.148 rad)
        // and wheel targets must enable L2R assist in +-8.0 rad/s (not forced to zero).
        now_us += 20_000;
        engine.step_with_inputs(
            make_fallen_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let cmd_pose = engine.last_commanded_pose;
        let max_leg_step = 7.4 * 0.02 + 1e-6;
        for (i, (&cmd_q, &fq)) in cmd_pose
            .0
            .iter()
            .zip(fallen_q.iter())
            .take(WHEEL_START_INDEX)
            .enumerate()
        {
            assert!(
                (cmd_q - fq).abs() <= max_leg_step,
                "tick-0 recovery leg {i} jumped from {fq} to {cmd_q} (delta {} > {max_leg_step})",
                (cmd_q - fq).abs()
            );
        }
        let max_wheel = cmd_pose.0[WHEEL_START_INDEX..]
            .iter()
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            max_wheel > 1e-3 && max_wheel <= 8.0 + 1e-6,
            "expected non-zero L2R wheel assist within +-8.0 rad/s, got {:?}",
            &cmd_pose.0[WHEEL_START_INDEX..]
        );
    }

    #[test]
    fn single_motor_stale_vbus_sag_ignored_by_pack_median() {
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // One motor reporting 10.0V sag/stale packet must be ignored by pack median (other 15 at 50.4V).
        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.joints[0].vbus_v = 10.0;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(engine.safety.motor_output_enabled());
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.battery_alert, BatteryAlertLevel::Normal);
        assert_eq!(engine.fsm, FsmState::Standing);

        // True pack-wide drop below 43.0V sets Critical alert WITHOUT forced SitDown, disable, or lockout.
        for _ in 0..155 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 41.5, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.battery_alert, BatteryAlertLevel::Critical);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());
    }

    #[test]
    fn broadjump_hw_guard_clamps_wheel_dq_within_rs02_44_rad_s() {
        let now_us = 1_000_000u64;
        let mut p = standing_proprio(now_us, 50.4, 30.0);
        p.joints[12].dq = 43.5;

        let mut cmd = doso_core::MitCmd16::default();
        for (dst, &q) in cmd.0[..WHEEL_START_INDEX].iter_mut().zip(STANDING.iter()) {
            dst.q = q;
            dst.kp = 90.0;
            dst.kd = 6.93;
        }
        cmd.0[12].dq = 50.0;
        cmd.0[12].kd = 1.0;

        let spec = super::JoystickJumpSpec {
            motor_power_cap_w: Some(200.0),
            ..super::JoystickJumpSpec::default()
        };

        let out_none = BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.5, None);
        assert!(
            out_none.0[12].dq.abs() <= 44.0 + 1e-9,
            "unbounded fallback must clamp wheel dq within RS02 ±44.0 rad/s, got {}",
            out_none.0[12].dq
        );
        assert!((out_none.0[12].dq - 44.0).abs() < 1e-9);

        let low = [
            -0.41, -3.0, -6.0, -0.41, -3.0, -6.0, -0.41, -3.0, -6.0, -0.41, -3.0, -6.0, -37.69,
            -37.69, -37.69, -37.69,
        ];
        let high = [
            0.41, 3.0, 6.0, 0.41, 3.0, 6.0, 0.41, 3.0, 6.0, 0.41, 3.0, 6.0, 37.69, 37.69, 37.69,
            37.69,
        ];
        let out_bounded =
            BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.5, Some((&low, &high)));
        assert!((out_bounded.0[12].dq - 37.69).abs() < 1e-9);

        // Both outputs must pass SafetyGate MIT range validation without HardwareLimitExceeded.
        let mut hal = BenchNullHal::new(true);
        let mut gate = doso_safety::SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        gate.filter_and_dispatch(&mut hal, &p, now_us, None, &out_none)
            .unwrap();
        gate.filter_and_dispatch(&mut hal, &p, now_us, Some((&low, &high)), &out_bounded)
            .unwrap();
    }

    #[test]
    fn height_handover_clamps_out_of_bound_entry_pose_without_profile_bound_trip() {
        let make_pkg = |name: &str, hip_lim: f64, stand12: &[f64; 12]| {
            let pose_str = format!(
                "[{}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, 0.0, 0.0, 0.0, 0.0]",
                stand12[0],
                stand12[1],
                stand12[2],
                stand12[3],
                stand12[4],
                stand12[5],
                stand12[6],
                stand12[7],
                stand12[8],
                stand12[9],
                stand12[10],
                stand12[11],
            );
            let yaml = format!(
                r#"
schema_version: 2
name: {name}
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: {pose_str}
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-{hip_lim}, -3.14, -6.28, -{hip_lim}, -3.14, -6.28, -{hip_lim}, -3.14, -6.28, -{hip_lim}, -3.14, -6.28, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [{hip_lim}, 3.14, 6.28, {hip_lim}, 3.14, 6.28, {hip_lim}, 3.14, 6.28, {hip_lim}, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: {{ hip: 90.0, thigh: 90.0, calf: 90.0 }}
  kd: {{ hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }}
  stand_kd: {{ hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }}
"#
            );
            LoadedPolicyPackage::load_and_verify(
                &yaml,
                b"mock",
                None,
                Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
            )
            .unwrap()
        };

        let wide_pose: [f64; 12] = [
            0.405, -0.55, 1.1, -0.405, -0.55, 1.1, 0.405, -0.55, 1.1, -0.405, -0.55, 1.1,
        ];
        let tight_pose: [f64; 12] = [
            0.0, -0.55, 1.1, 0.0, -0.55, 1.1, 0.0, -0.55, 1.1, 0.0, -0.55, 1.1,
        ];
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_pkg("wide_walk", 0.41, &wide_pose), Some("stairs"))
            .unwrap();
        engine
            .register_policy(make_pkg("tight_walk", 0.39, &tight_pose), Some("tight"))
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &wide_pose),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        for _ in 0..100 {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &wide_pose),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);

        // Online switch from 0.405 hip pose into +/-0.39 tight bounds must clamp entry pose cleanly.
        engine.switch_profile("tight").unwrap();
        for _ in 0..(super::PROFILE_SWITCH_BLEND_FRAMES + 15) {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &wide_pose),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(engine.fsm, FsmState::Standing);
    }

    #[test]
    fn standing_extreme_angle_and_tilt_keep_running_while_stale_proprio_soft_damps() {
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        let make_standing = || -> (BrainEngine, u64) {
            let mut engine = BrainEngine::new(
                Box::new(BenchNullHal::new(true)),
                SafetyConfig {
                    allow_motor_enable: true,
                    ..SafetyConfig::default()
                },
            );
            engine
                .register_policy(
                    make_mock_locomotion_pkg("mock_walk", &stand12),
                    Some("stairs"),
                )
                .unwrap();
            engine.switch_profile("stairs").unwrap();
            let mut now_us = 1_000_000u64;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            engine.enable_motors().unwrap();
            engine.stand_up().unwrap();
            now_us = drive_to_completion(&mut engine, now_us, 200);
            assert_eq!(engine.fsm, FsmState::Standing);
            (engine, now_us)
        };

        // Case A: Standing extreme leg angles and arbitrary tilt do NOT trip or drop control.
        {
            let (mut engine, mut now_us) = make_standing();
            for (q_leg, pg) in [(-4.50, [1.0, 0.0, 0.0]), (-6.00, [0.0, 0.0, 1.0])] {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[1].q = q_leg;
                p.imu.projected_gravity = pg;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                assert_eq!(engine.fsm, FsmState::Standing);
                assert!(engine.safety.motor_output_enabled());
                assert_eq!(engine.safety.latched_fault(), None);
            }
        }

        // Case B1: Standing upright single-joint StaleProprioception triggers Controlled Fault SitDown
        // (smoothly lowers robot onto floor instead of dropping kp=0) and disables motors upon Grounded.
        {
            let (mut engine, mut now_us) = make_standing();
            for _ in 0..5 {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[3].online = false;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                assert_eq!(engine.fsm, FsmState::Transitioning);
                assert!(engine.controlled_fault_sit());
                assert!(engine.pending_disable_after_sit());
                assert!(engine.safety.motor_output_enabled());
                assert_eq!(
                    engine.safety.latched_fault(),
                    Some(doso_safety::SafetyTripReason::StaleProprioception)
                );
            }
            for _ in 0..200 {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[3].online = false;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                    break;
                }
            }
            assert_eq!(engine.fsm, FsmState::Grounded);
            assert!(!engine.safety.motor_output_enabled());
            assert_eq!(
                engine.safety.latched_fault(),
                Some(doso_safety::SafetyTripReason::StaleProprioception)
            );
        }

        // Case B2: Tilted (non-upright) single-joint StaleProprioception falls back to slow progressive Damping.
        {
            let (mut engine, mut now_us) = make_standing();
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.imu.projected_gravity = [1.0, 0.0, 0.0];
            p.joints[3].online = false;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Damping);
            assert!(engine.safety.motor_output_enabled());
            for _ in 0..120 {
                now_us += 20_000;
                let mut p_settle = standing_proprio(now_us, 50.4, 30.0);
                p_settle.imu.projected_gravity = [1.0, 0.0, 0.0];
                p_settle.joints[3].online = false;
                engine.step_with_inputs(
                    p_settle,
                    doso_core::RemotePadState::default(),
                    now_us,
                    true,
                );
                if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                    break;
                }
            }
            assert_eq!(engine.fsm, FsmState::Grounded);
            assert!(!engine.safety.motor_output_enabled());
        }
    }

    struct CaptureHal {
        inner: BenchNullHal,
        last_cmd: std::sync::Arc<std::sync::Mutex<doso_core::MitCmd16>>,
    }

    impl CaptureHal {
        fn new(last_cmd: std::sync::Arc<std::sync::Mutex<doso_core::MitCmd16>>) -> Self {
            Self {
                inner: BenchNullHal::new(true),
                last_cmd,
            }
        }
    }

    impl doso_hal::HalBackend for CaptureHal {
        fn name(&self) -> &'static str {
            self.inner.name()
        }

        fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
            self.inner.sample_proprio(now_us)
        }

        fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
            self.inner.sample_remote(now_us)
        }

        fn set_tx_enabled(&mut self, enabled: bool) {
            self.inner.set_tx_enabled(enabled);
        }

        fn tx_enabled(&self) -> bool {
            self.inner.tx_enabled()
        }

        fn enable_motors(&mut self) -> anyhow::Result<()> {
            self.inner.enable_motors()
        }

        fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
            self.inner.disable_motors(clear_errors)
        }

        fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
            *self.last_cmd.lock().unwrap() = *cmd;
            self.inner.send_mit_verified(cmd)
        }

        fn diagnostics(&self) -> doso_hal::HalDiagnostics {
            self.inner.diagnostics()
        }
    }

    fn total_and_max_regen_w(cmd: &doso_core::MitCmd16, p: &doso_core::ProprioFrame) -> (f64, f64) {
        let mut p_tot = 0.0_f64;
        let mut p_max = 0.0_f64;
        for i in 0..NUM_JOINTS {
            let tau = if i < WHEEL_START_INDEX {
                (cmd.0[i].kp * (cmd.0[i].q - p.joints[i].q) - cmd.0[i].kd * p.joints[i].dq)
                    .clamp(-120.0, 120.0)
            } else {
                (cmd.0[i].kd * (cmd.0[i].dq - p.joints[i].dq)).clamp(-17.0, 17.0)
            };
            let pn = (-tau * p.joints[i].dq).max(0.0);
            p_tot += pn;
            p_max = p_max.max(pn);
        }
        (p_tot, p_max)
    }

    #[test]
    fn walking_regen_limiter_caps_nominal_and_derates_at_high_vbus() {
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.enable_motors().unwrap();
        engine.tick_200hz(10_000);
        engine.fsm = FsmState::Walking;
        engine.last_commanded_pose = JointVec16(STANDING);

        let mut raw_cmd = doso_core::MitCmd16::default();
        for (i, &q) in STANDING.iter().enumerate().take(WHEEL_START_INDEX) {
            raw_cmd.0[i] = doso_core::MitTarget::leg_pd(q, 90.0, 6.93);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            raw_cmd.0[w] = doso_core::MitTarget::wheel_vel(0.0, 5.0);
        }

        // At both 50.4V and 58.0V with wheels braking from 38 rad/s, walking dispatches un-derated cmd.
        let mut p_low = standing_proprio(20_000, 50.4, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_low.joints[w].dq = 38.0;
        }
        engine
            .dispatch_mit_checked(&p_low, 20_000, None, &raw_cmd)
            .unwrap();
        let sent_low = *captured.lock().unwrap();
        let (tot_low, _) = total_and_max_regen_w(&sent_low, &p_low);
        assert!(tot_low > 2_000.0, "walking must not regen-cap: {tot_low}");
        assert_eq!(engine.last_active_mit.unwrap().0, raw_cmd);

        let mut p_high = standing_proprio(25_000, 58.0, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_high.joints[w].dq = 38.0;
        }
        engine.step_with_inputs(p_high, doso_core::RemotePadState::default(), 25_000, false);
        let sent_high = *captured.lock().unwrap();
        assert_eq!(sent_high, raw_cmd);
    }

    #[test]
    fn protective_damp_regen_guard_scales_kd_purely_at_high_wheel_speed() {
        use std::sync::{Arc, Mutex};

        // End-to-end ProtectiveDamp via CaptureHal after StaleProprioception soft-trip passes kd=3.0 un-derated.
        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        now_us += 20_000;
        let mut p_trip = standing_proprio(now_us, 50.4, 30.0);
        // Non-upright orientation exercises ProtectiveDamp fallback path directly.
        p_trip.imu.projected_gravity = [1.0, 0.0, 0.0];
        p_trip.joints[3].online = false;
        engine.step_with_inputs(p_trip, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.fsm, FsmState::Damping);

        // Advance through the 0.50s (25-tick) progressive damp ramp while wheels spin fast (38 rad/s).
        for _ in 0..super::DAMP_RAMP_COUNTS {
            now_us += 20_000;
            let mut p_spin = standing_proprio(now_us, 50.4, 30.0);
            p_spin.imu.projected_gravity = [1.0, 0.0, 0.0];
            p_spin.joints[3].online = false;
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p_spin.joints[w].dq = 38.0;
            }
            engine.step_with_inputs(p_spin, doso_core::RemotePadState::default(), now_us, true);
        }
        now_us += 5_000;
        let mut p_spin = standing_proprio(now_us, 50.4, 30.0);
        p_spin.imu.projected_gravity = [1.0, 0.0, 0.0];
        p_spin.joints[3].online = false;
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_spin.joints[w].dq = 38.0;
        }
        engine.step_with_inputs(p_spin, doso_core::RemotePadState::default(), now_us, false);
        let sent = *captured.lock().unwrap();
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            assert_eq!(sent.0[w].kp, 0.0);
            assert_eq!(sent.0[w].dq, 0.0);
            assert!((sent.0[w].kd - 3.0).abs() < 1e-9);
        }
    }

    #[test]
    fn walk_cmd_constant_decel_preserves_low_speed_crispness_and_is_vbus_invariant() {
        let yaml = r#"
schema_version: 2
name: walk_ramp_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-0.41, -3.14, 0.0, -0.41, -3.14, -3.14, -0.41, -3.14, -6.28, -0.41, -3.14, 0.0, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [0.41, 3.14, 3.14, 0.41, 3.14, 0.0, 0.41, 3.14, 0.0, 0.41, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 3.8
  vy_max: 1.0
  yaw_max: 2.0
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("stairs")).unwrap();
        engine.switch_profile("stairs").unwrap();
        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 100);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Low-speed zone (|vx|<=0.50, |vy|<=0.25, |yaw|<=0.40) updates instantaneously.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.45,
                vy: -0.20,
                yaw: 0.35,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs1 = &engine.latest_history().unwrap().observation;
        assert!((obs1[6] - 0.45).abs() < 1e-6);
        assert!((obs1[7] + 0.20).abs() < 1e-6);
        assert!((obs1[8] - 0.35).abs() < 1e-6);

        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs2 = &engine.latest_history().unwrap().observation;
        assert!(obs2[6].abs() < 1e-6);
        assert!(obs2[7].abs() < 1e-6);
        assert!(obs2[8].abs() < 1e-6);

        // 2. High-speed hard brake (-2.8 -> 0.0) uses constant 4.0 m/s^2 regardless of Vbus.
        engine.set_speed_mode(super::SpeedMode::High);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -2.8,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx + 2.8).abs() < 1e-6);

        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let vx_after_50v_brake = engine.ramped_walk_cmd.vx;
        let decel_step_50v = (-2.8 - vx_after_50v_brake).abs();
        assert!(
            (decel_step_50v - 0.08).abs() < 1e-6,
            "constant 4.0 m/s^2 brake must step 0.08 m/s per 20ms tick, got {decel_step_50v}"
        );

        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -2.8,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..5 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx + 2.8).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 58.5, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let decel_step_58v = (-2.8 - engine.ramped_walk_cmd.vx).abs();
        assert!(
            (decel_step_58v - decel_step_50v).abs() < 1e-9,
            "constant decel at 58.5V ({decel_step_58v}) must match 50.4V ({decel_step_50v})"
        );
        for _ in 0..60 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.is_zero());

        // 3. High-speed reversal (+2.0 -> -2.0) uses 0.85x decel + 80ms (4-tick) zero-crossing pause.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..25 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx - 2.0).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        let mut zero_ticks = 0usize;
        let mut saw_negative = false;
        for _ in 0..40 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            let vx = engine.latest_history().unwrap().observation[6];
            if vx.abs() < 1e-9 {
                zero_ticks += 1;
            } else if vx < -1e-4 {
                saw_negative = true;
                break;
            }
        }
        assert!(saw_negative);
        assert!(
            zero_ticks >= usize::from(super::WALK_VX_REVERSAL_PAUSE_TICKS),
            "expected >= 4 ticks (80ms) zero-crossing pause on +2.0 -> -2.0 reversal, got {zero_ticks}"
        );

        // 4. Arbiter lease expiry decays ramped_walk_cmd smoothly rather than snapping to zero.
        engine.arbiter.acquire_grpc("test-client", now_us).unwrap();
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..45 {
            now_us += 20_000;
            let _ = engine.arbiter.renew_grpc("test-client", now_us);
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx - 2.0).abs() < 1e-6);
        now_us += 2_000_000; // exceed default lease timeout
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(
            engine.ramped_walk_cmd.vx > 1.8 && engine.ramped_walk_cmd.vx < 2.0,
            "lease expiry must ramp smoothly instead of 1-tick zeroing, got {}",
            engine.ramped_walk_cmd.vx
        );

        // 5. High-speed SitDown enters WalkBrakeThen before StandUp->SitDown->Grounded.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.vx > 2.0);
        engine.sit_down().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen {
                target_after: super::WalkBrakeTarget::SitDown,
                ..
            })
        ));
        for _ in 0..160 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Grounded {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
    }

    #[test]
    fn yunzhuo_remote_loss_in_handstand_lands_upright_before_sitting_down() {
        let yaml = r#"
schema_version: 2
name: handstand_remote_loss_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  lower_limits: [-0.39, -3.00, 0.02, -0.39, -0.60, -3.00, -0.39, -0.70, -3.00, -0.39, -3.00, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.60, 3.00, 0.39, 3.00, -0.02, 0.39, 3.00, -0.02, 0.39, 0.70, 3.00, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 1.0
  vy_max: 0.6
  yaw_max: 7.5
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 1.25
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("flat")).unwrap();

        let mut now_us = 100_000u64;
        // Connect YunZhuo with H low -> high to arm signal-loss tracker, L1 stand up, R2 handstand=ON.
        let h_low = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(false),
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), h_low, now_us, true);
        now_us += 20_000;
        let mut pad = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(true),
            l1: true,
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad, now_us, true);
        assert!(engine.safety.motor_output_enabled());

        pad.l1 = false;
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad, now_us, true);
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);

        now_us += 20_000;
        pad.r2 = true;
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.handstand_enabled());

        // Lose YunZhuo link while vertically inverted in Handstand (pg = [0.998, 0.0, -0.06]).
        for _ in 0..60 {
            now_us += 20_000;
            let mut inv = standing_proprio(now_us, 52.0, 30.0);
            inv.imu.projected_gravity = [0.998, 0.0, -0.06];
            engine.step_with_inputs(inv, doso_core::RemotePadState::default(), now_us, true);
            assert!(!engine.handstand_enabled());
            assert_eq!(engine.walk_command(), doso_core::WalkCommand::default());
            assert_eq!(
                engine.fsm,
                FsmState::Walking,
                "must stay in Walking policy until robot lands on 4 wheels"
            );
            assert!(engine.safety.motor_output_enabled());
        }

        // Robot returns onto 4 wheels: stays upright in Walking with motors enabled and zero velocity (no forced SitDown or disable).
        for _ in 0..60 {
            now_us += 20_000;
            let up = standing_proprio(now_us, 52.0, 30.0);
            engine.step_with_inputs(up, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Walking);
            assert!(engine.safety.motor_output_enabled());
            assert!(!engine.handstand_enabled());
            assert_eq!(engine.walk_command(), doso_core::WalkCommand::default());
        }
    }

    #[test]
    fn recovery_enable_motors_energizes_hardware_and_rejects_bad_token() {
        let yaml = r#"
schema_version: 2
name: recovery_mock
kind: recovery
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 1.0]
gains:
  kp: { hip: 65.0, thigh: 65.0, calf: 65.0 }
  kd: { hip: 5.5, thigh: 5.5, calf: 5.5, wheel: 1.2 }
"#;
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock-rec",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("recovery")).unwrap();
        engine
            .recovery
            .set_policy("recovery_mock".to_string(), true);

        let now_us = 10_000u64;
        let p = standing_proprio(now_us, 51.0, 30.0);
        engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        let tok = engine.recovery.enter("op-rec-01", true, now_us).unwrap();

        assert!(engine.recovery_enable_motors("wrong-tok", now_us).is_err());
        assert!(!engine.safety.motor_output_enabled());

        engine.recovery_enable_motors(&tok, now_us).unwrap();
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Recovery);
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Waiting
        );
    }

    #[test]
    fn graceful_shutdown_retries_sit_down_after_handstand_settles() {
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 200_000u64;
        let p0 = standing_proprio(now_us, 52.0, 30.0);
        engine.step_with_inputs(p0, doso_core::RemotePadState::default(), now_us, true);
        engine.set_handstand_cmd(true).unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);

        assert!(engine.begin_graceful_shutdown());
        // Inverted on first sit_down -> deferred, stays Walking without dropping power.
        let mut inverted = standing_proprio(now_us + 20_000, 52.0, 30.0);
        inverted.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.step_with_inputs(
            inverted,
            doso_core::RemotePadState::default(),
            now_us + 20_000,
            true,
        );
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(engine.fsm, FsmState::Walking);

        // Once back upright on 4 wheels, poll_graceful_shutdown_sit_down initiates SitDown transition.
        now_us += 40_000;
        let upright = standing_proprio(now_us, 52.0, 30.0);
        engine.step_with_inputs(upright, doso_core::RemotePadState::default(), now_us, true);
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn pack_vbus_v_uses_median_and_enable_allows_transient_bus_voltage() {
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let flat_pkg = LoadedPolicyPackage::load_from_dir(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../models/packages/thunder_flat_v1_0_0"),
        )
        .unwrap();
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.switch_profile("flat").unwrap();

        let now_us = 10_000u64;
        let mut p = standing_proprio(now_us, 51.2, 32.0);
        p.joints[0].vbus_v = 9.5; // Single stale low outlier
        p.joints[1].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p.joints[1].error_bits = 0x40;
        assert!((BrainEngine::pack_vbus_v(&p).unwrap() - 51.2).abs() < 1e-4);

        engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        engine
            .enable_motors()
            .expect("transient bus voltage flag must not block EnableMotors");

        // Real hard fault (e.g., overTemperature 0x04) must still block EnableMotors.
        engine.disable_motors(false).unwrap();
        p.joints[1].fault_bits = 0;
        p.joints[1].error_bits = 0x04;
        engine.step_with_inputs(
            p,
            doso_core::RemotePadState::default(),
            now_us + 20_000,
            true,
        );
        assert!(engine.enable_motors().is_err());
    }

    #[test]
    fn audit_regression_guards_for_tokens_freshness_profile_switch_and_shutdown() {
        // 1. Stale proprio refused by enable_motors_at / stand_up_at, plus headless handstand + jump_armed preserved.
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.set_handstand_cmd(true).unwrap();
        // Stepping with no remote active must NOT clear HTTP handstand_cmd.
        engine.step_with_inputs(
            standing_proprio(now_us + 20_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 20_000,
            true,
        );
        assert!(engine.handstand_enabled());
        // No-op switch_profile while already active refuses handstand only if not same? Handstand refuses switch_profile.
        assert!(engine.switch_profile("handstand").is_err());

        // SetWalkVelocity non-zero refused when Grounded.
        engine.disable_motors(false).unwrap();
        assert!(engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.2,
                vy: 0.0,
                yaw: 0.0
            })
            .is_err());
        assert!(
            engine.enable_motors_at(now_us + 2_000_000).is_err(),
            "stale proprio > timeout must fail enable_motors_at"
        );
        engine.enable_motors_at(now_us + 30_000).unwrap();
        assert!(
            engine.stand_up_at(now_us + 2_000_000).is_err(),
            "stale proprio > timeout must fail stand_up_at"
        );

        // 2. ExternalSessionState generates distinct secret session_token != session_id and updates pose on every 200Hz sub-tick.
        engine.disable_motors(false).unwrap();
        engine
            .external_enter("pub-shm-id", now_us + 40_000)
            .unwrap();
        assert_eq!(engine.external.session_id, "pub-shm-id");
        assert!(!engine.external.session_token.is_empty());
        assert_ne!(engine.external.session_token, "pub-shm-id");
        assert!(engine.verify_external_token("pub-shm-id").is_err());
        let tok = engine.external.session_token.clone();
        assert!(engine.verify_external_token(&tok).is_ok());
        engine.external_enable_motors().unwrap();
        let mut cmd = doso_core::MitCmd16::default();
        cmd.0[0] = doso_core::MitTarget::leg_pd(0.15, 90.0, 6.0);
        engine
            .external_submit_frame(1, cmd, now_us + 50_000)
            .unwrap();
        engine.step_with_inputs(
            standing_proprio(now_us + 55_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 55_000,
            false,
        );
        assert!((engine.last_commanded_pose.0[0] - 0.15).abs() < 1e-6);
        engine.external_exit().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.pending_disable_after_sit());
        let mut t_ext_exit = now_us + 55_000;
        for _ in 0..300 {
            t_ext_exit += 5_000;
            engine.step_with_inputs(
                standing_proprio(t_ext_exit, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                t_ext_exit,
                true,
            );
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // 3. Recovery exit/cancel verify token BEFORE disabling motors; asymmetric rear knee blocks stand_up.
        let rec_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_recovery_v0_0_13"),
        )
        .unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        let rtok = engine
            .recovery_enter("op-check", t_ext_exit + 5_000)
            .unwrap();
        engine
            .recovery_enable_motors(&rtok, t_ext_exit + 10_000)
            .unwrap();
        assert!(engine.recovery_exit("wrong-token").is_err());
        assert!(engine.recovery_cancel("wrong-token").is_err());
        assert!(engine.safety.motor_output_enabled());
        engine.recovery_exit(&rtok).unwrap();
        assert!(!engine.safety.motor_output_enabled());

        let mut asym = standing_proprio(t_ext_exit + 20_000, 52.0, 30.0);
        asym.joints[8].q = -4.0; // RR on elbow branch, RL remains X (+1.96)
        engine.step_with_inputs(
            asym,
            doso_core::RemotePadState::default(),
            t_ext_exit + 20_000,
            true,
        );
        engine.enable_motors().unwrap();
        assert!(engine.stand_up().is_err());

        // 4. Graceful shutdown timeout past 3s escalates to Damping.
        engine.disable_motors(false).unwrap();
        engine.step_with_inputs(
            standing_proprio(t_ext_exit + 30_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_ext_exit + 30_000,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let t_stand = drive_to_completion(&mut engine, t_ext_exit + 30_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);
        engine.handstand_cmd = true; // Force initial sit_down deferral inside Walking after toggling
        engine.fsm = FsmState::Walking;
        assert!(engine.begin_graceful_shutdown());
        // Simulate inverted hold past 3s so poll_graceful_shutdown_sit_down hits 3s timeout -> Damping.
        let mut inverted = standing_proprio(t_stand + 3_200_000, 52.0, 30.0);
        inverted.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.handstand_cmd = true;
        engine.step_with_inputs(
            inverted,
            doso_core::RemotePadState::default(),
            t_stand + 3_200_000,
            true,
        );
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(engine.fsm, FsmState::Damping);
    }

    #[test]
    fn graceful_shutdown_preserves_active_sit_down_and_stance_flip_past_3s() {
        // 1. Active SitDown is never aborted to Damping at 3s while transition_task is active.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(engine.begin_graceful_shutdown());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.transition_task.is_some());

        engine.step_with_inputs(
            standing_proprio(now_us + 3_500_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 3_500_000,
            true,
        );
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_ne!(engine.fsm, FsmState::Damping);

        let t_done = drive_to_completion(&mut engine, now_us + 3_500_000, 300);
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.poll_graceful_shutdown_sit_down());
        let _ = t_done;

        // 2. Active StanceFlip is also preserved past 3s until it finishes flipping and sitting.
        let mut flip_engine = standing_engine("thunder_flat_v1_0_0");
        let elbow_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_elbow_v0_6_5"),
        )
        .unwrap();
        flip_engine
            .register_policy(elbow_pkg, Some("elbow"))
            .unwrap();
        let t_flip = 200_000u64;
        flip_engine.step_with_inputs(
            standing_proprio(t_flip, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_flip,
            true,
        );
        flip_engine.switch_profile("elbow").unwrap();
        assert!(flip_engine.begin_graceful_shutdown());
        assert_eq!(flip_engine.fsm, FsmState::Transitioning);

        flip_engine.step_with_inputs(
            standing_proprio(t_flip + 3_500_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_flip + 3_500_000,
            true,
        );
        assert!(!flip_engine.poll_graceful_shutdown_sit_down());
        assert_eq!(flip_engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn broadjump_final_tick_preserves_landing_impedance_and_trace() {
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_final_tick_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.4
    entry_settle_ticks: 0
    dynamic_landing_impedance: true
    landing_phase_window: [0.35, 0.45, 0.99, 1.0]
    landing_kp: [50.0, 42.0, 42.0]
    landing_kd: [9.0, 9.5, 9.5]
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj-final-tick",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        let st = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        let settle = st.pending_settle_ticks;
        assert_eq!(settle, super::WALK_ENTRY_BLEND_FRAMES);
        for _ in 0..settle {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.broadjump_status(now_us).active);
        assert_eq!(engine.jump_trace.len(), settle);

        for _ in 0..79 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.broadjump_status(now_us).active);
        assert_eq!(engine.jump_trace.len(), settle + 79);

        // 80th and final tick (phase = 79/80 = 0.9875) must still dispatch with landing impedance & record final trace.
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(engine.jump_trace.len(), settle + 80);
        let bj = engine.broadjump_status(now_us);
        assert!(!bj.active);
        assert_eq!(bj.last_outcome, "completed");
        let hist = engine.latest_history().unwrap();
        assert!(
            hist.kp.0[0] < 89.0 && hist.kp.0[1] < 89.0,
            "final broadjump tick must apply dynamic landing impedance before completing, got kp={:?}",
            &hist.kp.0[..3]
        );
    }

    #[test]
    fn recovery_exit_from_standing_hands_over_to_standing() {
        let pkg_dir = repo_root().join("models").join("packages");
        let flat_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("flat").unwrap();

        let mut now_us = 20_000u64;
        let upright_proprio = |ts: u64| standing_proprio(ts, 50.4, 30.0);
        engine.step_with_inputs(
            upright_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        let tok = engine.recovery_enter("op-handover", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        {
            let rec_name = engine.recovery.policy_name().unwrap().to_owned();
            let pkg = engine.policies.get_mut(&rec_name).unwrap();
            engine
                .recovery
                .start(&tok, "op-handover", pkg, now_us)
                .unwrap();
        }
        for _ in 0..220 {
            now_us += 20_000;
            engine.recovery.heartbeat(&tok, now_us).unwrap();
            engine.step_with_inputs(
                upright_proprio(now_us),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.recovery.phase() == crate::recovery::RecoveryPhase::Standing {
                break;
            }
        }
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Standing
        );
        engine.recovery_exit(&tok).unwrap();
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());
        assert!(!engine.recovery.selected());
        assert!(engine.last_active_mit.is_some());
    }

    #[test]
    fn body_height_jump_precondition_rejects_crouched_0_15m() {
        let mut engine = standing_engine("thunder_height_v1_0_0");
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        assert!(engine.evaluate_jump_preconditions(now_us).is_empty());

        engine.set_body_height(0.15).unwrap();
        for _ in 0..140 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.body_height_status().current_height_m < 0.25);
        let reasons = engine.evaluate_jump_preconditions(now_us);
        assert!(
            reasons.iter().any(|r| r == "height_not_at_standing_max"),
            "crouched height must block jump, got reasons={reasons:?}"
        );
        assert!(engine.set_jump_armed(true, now_us).is_err());
    }

    #[test]
    fn rollback_slot_allows_inactive_when_armed_and_rejects_active_when_armed() {
        let pkg_dir = repo_root().join("models").join("packages");
        let flat_dir = pkg_dir.join("thunder_flat_v1_0_0");
        let flat_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
        let flat_m = doso_policy::PolicyManifest::from_yaml_str(&flat_yaml).unwrap();
        let flat_onnx = std::fs::read(flat_dir.join(&flat_m.model.file)).unwrap();
        let stairs_dir = pkg_dir.join("thunder_stairs_v0_0_13");
        let stairs_yaml = std::fs::read_to_string(stairs_dir.join("policy.yaml")).unwrap();
        let stairs_m = doso_policy::PolicyManifest::from_yaml_str(&stairs_yaml).unwrap();
        let stairs_onnx = std::fs::read(stairs_dir.join(&stairs_m.model.file)).unwrap();

        let make_renamed = |raw_yaml: &str, bytes: &[u8], new_name: &str| {
            let m = doso_policy::PolicyManifest::from_yaml_str(raw_yaml).unwrap();
            let yaml = raw_yaml.replacen(
                &format!("name: {}", m.name),
                &format!("name: {new_name}"),
                1,
            );
            LoadedPolicyPackage::load_and_verify(&yaml, bytes, None, None).unwrap()
        };

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(
                make_renamed(&flat_yaml, &flat_onnx, "flat_v1"),
                Some("flat"),
            )
            .unwrap();
        engine
            .register_policy(
                make_renamed(&flat_yaml, &flat_onnx, "flat_v2"),
                Some("flat"),
            )
            .unwrap();
        engine
            .register_policy(
                make_renamed(&stairs_yaml, &stairs_onnx, "stairs_v1"),
                Some("stairs"),
            )
            .unwrap();
        engine
            .register_policy(
                make_renamed(&stairs_yaml, &stairs_onnx, "stairs_v2"),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("flat").unwrap();
        let now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();

        assert_eq!(engine.rollback_slot("stairs").unwrap(), "stairs_v1");
        assert!(engine.rollback_slot("flat").is_err());

        // P1-4: Rolling back an inactive slot while active_locomotion is selected directly by name
        // (not targeted by any slot) must NEVER swap active_locomotion.
        engine.disable_motors(false).unwrap();
        engine.switch_profile("flat_v1").unwrap();
        assert_eq!(engine.policies.active_name(), "flat_v1");
        engine
            .register_policy(
                make_renamed(&stairs_yaml, &stairs_onnx, "stairs_v3"),
                Some("stairs"),
            )
            .unwrap();
        assert_eq!(engine.rollback_slot("stairs").unwrap(), "stairs_v1");
        assert_eq!(
            engine.policies.active_name(),
            "flat_v1",
            "rolling back an inactive slot must not hijack active_locomotion"
        );
    }

    #[test]
    fn switch_profile_rejects_asymmetric_rear_knee() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let elbow_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_elbow_v0_6_5"),
        )
        .unwrap();
        engine.register_policy(elbow_pkg, Some("elbow")).unwrap();
        let mut p = standing_proprio(20_000, 52.0, 30.0);
        p.joints[8].q = -4.0;
        p.joints[11].q = 1.96;
        engine.step_with_inputs(p, doso_core::RemotePadState::default(), 20_000, true);
        assert!(engine.switch_profile("elbow").is_err());
    }

    #[test]
    fn rt_shm_flags_and_external_enable_disable_clear_stale_cmd() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.disable_motors(false).unwrap();
        assert!(!engine.rt_shm_flags().3);

        let now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.external_enter("ext-1", now_us).unwrap();
        assert!(engine.external.active);
        assert!(
            !engine.rt_shm_flags().3,
            "active External session without fault must NOT set critical_motor_fault"
        );

        engine.external_enable_motors_at(now_us).unwrap();
        let mut cmd = doso_core::MitCmd16::default();
        cmd.0[0] = doso_core::MitTarget::leg_pd(0.2, 60.0, 4.0);
        engine.external_submit_frame(1, cmd, now_us).unwrap();
        assert!(engine.external.latest_cmd.is_some());

        engine.disable_motors(false).unwrap();
        assert!(engine.external.latest_cmd.is_none());
        assert_eq!(engine.external.last_sequence, 0);

        engine
            .external_submit_frame(1, cmd, now_us + 5_000)
            .unwrap();
        assert!(engine.external.latest_cmd.is_some());
        engine.external_enable_motors_at(now_us + 5_000).unwrap();
        assert!(engine.external.latest_cmd.is_none());
        assert_eq!(engine.external.last_sequence, 0);

        let p = standing_proprio(now_us + 10_000, 50.4, 30.0);
        let mut bad = cmd;
        bad.0[0].q = f64::NAN;
        let _ =
            engine
                .safety
                .filter_and_dispatch(engine.hal.as_mut(), &p, now_us + 10_000, None, &bad);
        assert!(engine.rt_shm_flags().3);
    }

    #[test]
    fn enter_damp_internal_seeds_entry_kp_without_zero_dip() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        assert!(engine.last_commanded_kp.0[0] > 0.0);
        let expected_kp = engine.last_commanded_kp.0[0];

        engine.enter_damp();
        assert_eq!(engine.fsm, FsmState::Damping);
        let (seeded_cmd, _) = engine
            .last_active_mit
            .expect("last_active_mit must be seeded");
        assert!(
            (seeded_cmd.0[0].kp - expected_kp).abs() < 1e-9,
            "enter_damp must preserve entry kp={expected_kp} across 200Hz sub-ticks, got {}",
            seeded_cmd.0[0].kp
        );

        let p = standing_proprio(6_000_000, 50.4, 30.0);
        engine.step_with_inputs(p, doso_core::RemotePadState::default(), 6_005_000, false);
        let (subtick_cmd, _) = engine.last_active_mit.unwrap();
        assert!(
            (subtick_cmd.0[0].kp - expected_kp).abs() < 1e-9,
            "200Hz sub-tick before 50Hz ramp step must not dip kp to 0"
        );
    }

    #[test]
    fn recovery_blocks_all_elbow_enable_and_chains_x_to_elbow_on_exit() {
        let pkg_dir = repo_root().join("models").join("packages");
        let elbow_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_elbow_v0_6_5")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(elbow_pkg, Some("elbow")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("elbow").unwrap();

        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &crate::stance_transition::E_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        let tok_elbow = engine.recovery_enter("op-elbow-block", now_us).unwrap();
        assert!(
            engine.recovery_enable_motors(&tok_elbow, now_us).is_err(),
            "All-Elbow rear calves must block Recovery.Enable before energizing motors"
        );
        assert!(!engine.safety.motor_output_enabled());
        engine.recovery_cancel(&tok_elbow).unwrap();
        engine.recovery.force_abort();

        now_us += 40_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        let tok = engine.recovery_enter("op-elbow-exit", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        {
            let rec_name = engine.recovery.policy_name().unwrap().to_owned();
            let pkg = engine.policies.get_mut(&rec_name).unwrap();
            engine
                .recovery
                .start(&tok, "op-elbow-exit", pkg, now_us)
                .unwrap();
        }
        for _ in 0..220 {
            now_us += 20_000;
            engine.recovery.heartbeat(&tok, now_us).unwrap();
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.recovery.phase() == crate::recovery::RecoveryPhase::Standing {
                break;
            }
        }
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Standing
        );
        engine.recovery_exit(&tok).unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert_eq!(
            engine.status_snapshot(now_us).gesture_name,
            "stance_x_to_elbow"
        );
    }

    #[test]
    fn handstand_yaw_sign_reversal_ramps_smoothly() {
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 6_000_000u64;
        let pad_pos = doso_core::RemotePadState {
            active: true,
            rx: -1.0,
            ..Default::default()
        };
        for _ in 0..25 {
            now_us += 20_000;
            engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), pad_pos, now_us, true);
        }
        assert!(engine.ramped_walk_cmd.yaw > 8.0);

        // Sudden full reversal of right stick must ramp smoothly rather than snapping negative in 1 tick.
        let pad_neg = doso_core::RemotePadState {
            active: true,
            rx: 1.0,
            ..Default::default()
        };
        now_us += 20_000;
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), pad_neg, now_us, true);
        assert!(
            engine.ramped_walk_cmd.yaw > 0.0,
            "yaw reversal must ramp through zero instead of 1-tick snap, got {}",
            engine.ramped_walk_cmd.yaw
        );
    }

    #[test]
    fn poll_graceful_shutdown_sits_down_after_3s_motion_jump_and_frozen_imu_ts_skips_gyro() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(engine.begin_graceful_shutdown());
        // Simulate MotionJump finishing >3s after shutdown began, landing cleanly in Standing.
        engine.transition_task = None;
        engine.fsm = FsmState::Standing;
        let later_us = now_us + 5_500_000;
        engine.latest_proprio = standing_proprio(later_us, 50.4, 30.0);
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(
            engine.fsm,
            FsmState::Transitioning,
            "finished Standing after >3s shutdown must initiate SitDown, not Damping"
        );
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::SitDown { .. })
        ));

        // Verify frozen IMU timestamp skips step_gyro_gravity integration during MotionJump.
        let mut j_engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut j_engine);
        let mut j_us = settle_standing_with_jump(&mut j_engine, 100_000);
        j_engine.set_jump_armed(true, j_us).unwrap();
        j_engine.trigger_jump(j_us, true).unwrap();
        let frozen_imu_ts = j_engine.latest_proprio.imu.timestamp_us;
        for tick in 0..12u64 {
            j_us += 5_000;
            let mut p = standing_proprio(j_us, 50.4, 30.0);
            p.imu.timestamp_us = frozen_imu_ts; // frozen!
            p.imu.gyro_rad_s = [0.0, -9.817_477_042, 0.0];
            j_engine.step_with_inputs(p, doso_core::RemotePadState::default(), j_us, tick % 4 == 0);
        }
        if let Some(super::TransitionTask::MotionJump { gyro_gravity, .. }) =
            j_engine.transition_task
        {
            assert!(
                gyro_gravity[2] < -0.99 && gyro_gravity[0].abs() < 0.01,
                "frozen IMU timestamp must not integrate stale gyro, got {gyro_gravity:?}"
            );
        } else {
            panic!("expected active MotionJump");
        }
    }

    #[test]
    fn motion_jump_100hz_imu_uses_imu_timestamp_delta_without_losing_rotation() {
        let mut j_engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut j_engine);
        let mut j_us = settle_standing_with_jump(&mut j_engine, 100_000);
        j_engine.set_jump_armed(true, j_us).unwrap();
        j_engine.trigger_jump(j_us, true).unwrap();

        // Feed 100Hz IMU (timestamp advances 10ms every 2nd 200Hz tick) at ~pi/2 over 0.06s (12 ticks,
        // staying inside total_policy_steps=4 = 16 ticks of mock MotionJump).
        let omega_y = -std::f64::consts::FRAC_PI_2 / 0.06;
        let mut imu_ts = j_engine.latest_proprio.imu.timestamp_us;
        for tick in 0..12u64 {
            j_us += 5_000;
            if tick % 2 == 1 {
                imu_ts += 10_000;
            }
            let mut p = standing_proprio(j_us, 50.4, 30.0);
            p.imu.timestamp_us = imu_ts;
            p.imu.gyro_rad_s = [0.0, omega_y, 0.0];
            j_engine.step_with_inputs(p, doso_core::RemotePadState::default(), j_us, tick % 4 == 0);
        }
        if let Some(super::TransitionTask::MotionJump { gyro_gravity, .. }) =
            j_engine.transition_task
        {
            // Full 90 deg rotation rotates [0, 0, -1] to roughly [±1, 0, 0] (|gz| < 0.25, |gx| > 0.9);
            // using 5ms loop dt instead of 10ms IMU delta would only rotate 45 deg (|gz| ~ 0.71).
            assert!(
                gyro_gravity[2].abs() < 0.25 && gyro_gravity[0].abs() > 0.9,
                "100Hz IMU must integrate full 10ms IMU delta, got {gyro_gravity:?}"
            );
        } else {
            panic!("expected active MotionJump");
        }
    }

    #[test]
    fn pending_broadjump_is_cancelled_on_sit_down_stand_up_and_shutdown() {
        let yaml = r#"
schema_version: 2
name: thunder_jump_pending_cancel_unit
kind: locomotion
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
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - cmd_joystick_jump
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.60
    max_dx_m: 0.70
    max_dy_m: 0.45
    cooldown_s: 1.50
    entry_settle_ticks: 5
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. SitDown cancels pending (unlaunched) settle countdown immediately.
        let st = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        assert_eq!(st.pending_settle_ticks, 5);
        assert!(!st.active);
        engine.sit_down().unwrap();
        assert!(!engine.is_broadjump_active());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        now_us = drive_to_completion(&mut engine, now_us, 300);
        assert_eq!(engine.fsm, FsmState::Grounded);
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 300);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 2. StandUp while settling cancels pending countdown and transitions cleanly to Standing.
        let st2 = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        assert_eq!(st2.pending_settle_ticks, 5);
        engine.stand_up().unwrap();
        assert!(!engine.is_broadjump_active());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        now_us = drive_to_completion(&mut engine, now_us, 300);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 3. Graceful shutdown while settling cancels pending countdown and initiates SitDown.
        let st3 = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        assert_eq!(st3.pending_settle_ticks, 5);
        assert!(engine.begin_graceful_shutdown());
        assert!(!engine.is_broadjump_active());
        assert_eq!(engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn disable_motors_aborts_active_recovery_and_external_rejects_expired_submit() {
        let pkg_dir = repo_root().join("models").join("packages");
        let flat_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("flat").unwrap();

        let now_us = 50_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let tok = engine.recovery_enter("op-disable-abort", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Waiting
        );
        // Disabling motors while Recovery is Waiting must abort Recovery to Failed while keeping token valid for exit.
        engine.disable_motors(false).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Failed
        );
        assert!(engine.recovery.selected());
        engine.recovery_exit(&tok).unwrap();
        assert!(!engine.recovery.selected());
        assert_eq!(engine.fsm, FsmState::Grounded);

        // ExternalControl must reject expired submit/token and never mutate last_active_mit while motors disabled.
        engine.external_enter("ext-exp", now_us).unwrap();
        let ext_tok = engine.external.session_token.clone();
        let mut cmd = doso_core::MitCmd16::default();
        cmd.0[0] = doso_core::MitTarget::leg_pd(0.2, 60.0, 4.0);
        engine
            .external_submit_frame(1, cmd, now_us + 10_000)
            .unwrap();
        engine.step_with_inputs(
            standing_proprio(now_us + 15_000, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 15_000,
            true,
        );
        assert!(
            engine.last_active_mit.is_none(),
            "disabled External session must not populate last_active_mit"
        );
        let expired_us = engine.external.expires_us + 1;
        assert!(engine
            .verify_external_token_at(&ext_tok, expired_us)
            .is_err());
        assert!(engine.external_submit_frame(2, cmd, expired_us).is_err());
    }

    #[test]
    fn online_overvoltage_clears_without_trip_relieves_wheel_regen_and_reports_after_stabilizing() {
        use std::sync::{Arc, Mutex};

        struct OvTrackHal {
            inner: BenchNullHal,
            captured: Arc<Mutex<doso_core::MitCmd16>>,
            recovered_joints: Arc<Mutex<Vec<usize>>>,
        }
        impl doso_hal::HalBackend for OvTrackHal {
            fn name(&self) -> &'static str {
                "ov-track-hal"
            }
            fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
                self.inner.sample_proprio(now_us)
            }
            fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
                self.inner.sample_remote(now_us)
            }
            fn set_tx_enabled(&mut self, enabled: bool) {
                self.inner.set_tx_enabled(enabled);
            }
            fn tx_enabled(&self) -> bool {
                self.inner.tx_enabled()
            }
            fn enable_motors(&mut self) -> anyhow::Result<()> {
                self.inner.enable_motors()
            }
            fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
                *self.captured.lock().unwrap() = *cmd;
                self.inner.send_mit_verified(cmd)
            }
            fn recover_overvoltage_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.recovered_joints.lock().unwrap().push(flat_idx);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let recovered = Arc::new(Mutex::new(Vec::new()));
        let mut engine = BrainEngine::new(
            Box::new(OvTrackHal {
                inner: BenchNullHal::new(true),
                captured: captured.clone(),
                recovered_joints: recovered.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 32.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Start fast reverse walk (`vx = -3.0`) and inject pure overVoltage on RL thigh (idx=10)
        // with high wheel braking speed (32 rad/s).
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -3.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        let rl_thigh_idx = 10usize;
        now_us += 20_000;
        let mut p_ov = standing_proprio(now_us, 54.2, 32.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_ov.joints[w].dq = 32.0;
        }
        p_ov.joints[rl_thigh_idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_ov.joints[rl_thigh_idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        engine.step_with_inputs(p_ov, doso_core::RemotePadState::default(), now_us, true);

        // Must NOT trip SafetyGate or leave Walking; must invoke online single-joint clear!
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(*recovered.lock().unwrap(), vec![rl_thigh_idx]);

        // While still moving, error report is DEFERRED (pending != 0, reported == 0) and regen relief is active!
        let snap_moving = engine.deferred_overvoltage_snapshot(now_us);
        assert_eq!(snap_moving.pending_joint_mask, 1u16 << rl_thigh_idx);
        assert_eq!(snap_moving.reported_joint_mask, 0);
        assert!(snap_moving.regen_relief_active);

        // Verify post-OV wheel regen relief caps aggressive braking power while preserving leg stiffness.
        let mut brake_cmd = doso_core::MitCmd16::default();
        for (i, &q) in STANDING.iter().enumerate().take(WHEEL_START_INDEX) {
            brake_cmd.0[i] = doso_core::MitTarget::leg_pd(q, 90.0, 6.93);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            brake_cmd.0[w] = doso_core::MitTarget::wheel_vel(0.0, 5.0);
        }
        let mut p_brake = standing_proprio(now_us + 5_000, 54.5, 32.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_brake.joints[w].dq = 32.0;
        }
        let relieved = engine
            .dispatch_mit_checked(&p_brake, now_us + 5_000, None, &brake_cmd)
            .unwrap();
        let (tot_w, max_w) = total_and_max_regen_w(&relieved, &p_brake);
        assert!(
            tot_w <= super::OV_REGEN_RELIEF_TOTAL_W + 1.0
                && max_w <= super::OV_REGEN_RELIEF_PER_WHEEL_W + 1.0,
            "post-OV regen relief must bound wheel braking watts: tot={tot_w}, max={max_w}"
        );
        assert_eq!(relieved.0[0].kp, 90.0);

        // Stop moving and hold upright & stationary for 0.5s (25 policy ticks after 25ms recovery window):
        // deferred overVoltage report MUST surface cleanly WITHOUT tripping!
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 30_000;
        for _ in 0..super::OV_DEFERRED_STABLE_TICKS_REQUIRED {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 53.8, 32.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        let snap_stable = engine.deferred_overvoltage_snapshot(now_us);
        assert_eq!(snap_stable.pending_joint_mask, 0);
        assert_eq!(snap_stable.reported_joint_mask, 1u16 << rl_thigh_idx);
        assert_eq!(engine.safety.latched_fault(), None);
        assert!(engine.safety.motor_output_enabled());

        // ClearFault clears the deferred report cleanly.
        engine.clear_motor_fault().unwrap();
        assert_eq!(engine.deferred_overvoltage_reported_mask(), 0);
    }

    #[test]
    fn overvoltage_storm_and_non_ov_fault_escalate_to_soft_damp() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 32.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let idx = 10usize;
        // 4 online recoveries within 5s are permitted; the 5th exceeds storm budget and lets SafetyGate soft-damp.
        for attempt in 0..super::OV_ONLINE_MAX_PER_JOINT_IN_WINDOW {
            now_us += super::OV_ONLINE_PER_JOINT_COOLDOWN_US + 5_000;
            let mut p = standing_proprio(now_us, 54.0, 32.0);
            p.joints[idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(
                engine.safety.latched_fault(),
                None,
                "attempt {} must recover online without tripping",
                attempt + 1
            );
        }
        // 5th persistent overVoltage past debounce must escalate to Controlled Fault SitDown
        // (smoothly sitting onto floor before disabling motors) and flush deferred OV report.
        for _ in 0..10 {
            now_us += 25_000;
            let mut p = standing_proprio(now_us, 54.0, 32.0);
            p.joints[idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.controlled_fault_sit());
        assert!(engine.pending_disable_after_sit());
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.deferred_overvoltage_reported_mask(), 1u16 << idx);

        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 54.0, 32.0);
            p.joints[idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn anti_slam_smooth_sit_covers_motor_fault_h_cancel_and_handstand_disable() {
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. 1-9 frame transient non-OV motor fault (stallOverload) is debounced without tripping!
        let streak_limit = doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD;
        for _ in 1..streak_limit {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.joints[10].error_bits = 0x10; // stallOverload
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Standing);
            assert!(engine.safety.latched_fault().is_none());
        }
        // Clean frame resets streak cleanly.
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );

        // 2. Sustained 10-frame motor fault while upright enters Controlled Fault SitDown
        //    (NEVER dropping healthy legs to kp=0!) and survives secondary faults mid-descent.
        for frame in 1..=streak_limit {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.joints[10].error_bits = 0x10;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if frame < streak_limit {
                assert_eq!(engine.fsm, FsmState::Standing);
            } else {
                assert_eq!(engine.fsm, FsmState::Transitioning);
                assert!(engine.controlled_fault_sit());
                assert!(engine.pending_disable_after_sit());
                let cmd = *captured.lock().unwrap();
                assert_eq!(cmd.0[10].kp, 0.0, "faulted joint must be gated to kp=0");
                assert!(
                    cmd.0[0].kp > 50.0,
                    "healthy leg joints must keep active kp during controlled fault SitDown (got {})",
                    cmd.0[0].kp
                );
            }
        }
        // Secondary fault on joint 4 mid-SitDown gates joint 4 without hard-cutting healthy joints!
        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.joints[10].error_bits = 0x10;
            p.joints[4].error_bits = 0x04;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Transitioning {
                let cmd = *captured.lock().unwrap();
                assert_eq!(cmd.0[10].kp, 0.0);
                assert_eq!(cmd.0[4].kp, 0.0);
                assert!(cmd.0[0].kp > 50.0);
            }
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );

        // 3. Clear fault, stand back up, test safe_sit_and_disable (gRPC Disable) while upright
        //    AND verify YunZhuo H rising edge cancels non-fault auto-disable cleanly!
        engine.clear_motor_fault().unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Establish YunZhuo H=true while Standing, then drop H=false -> smooth SitDown with auto-disable queued
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState {
                active: true,
                h_enabled: Some(true),
                ..doso_core::RemotePadState::default()
            },
            now_us,
            true,
        );
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState {
                active: true,
                h_enabled: Some(false),
                ..doso_core::RemotePadState::default()
            },
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.pending_disable_after_sit());
        assert!(engine.safety.motor_output_enabled());

        // Flip H back ON mid-SitDown -> cancels auto-disable so motors remain enabled upon Grounded
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState {
                active: true,
                h_enabled: Some(true),
                ..doso_core::RemotePadState::default()
            },
            now_us,
            true,
        );
        assert!(!engine.pending_disable_after_sit());
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.safety.motor_output_enabled());

        // Calling safe_sit_and_disable when already Grounded disables immediately!
        engine.safe_sit_and_disable("grpc_disable").unwrap();
        assert!(!engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Grounded);
        let _ = now_us;
    }

    #[test]
    fn online_overvoltage_failure_and_sustained_ov_auto_clear_when_grounded() {
        use std::sync::{Arc, Mutex};

        struct OvLifecycleHal {
            inner: BenchNullHal,
            failed_mask: Arc<Mutex<u16>>,
            disable_clear_calls: Arc<Mutex<usize>>,
            vbus_high_rate: Arc<Mutex<bool>>,
            disable_confirmed: Arc<Mutex<bool>>,
        }
        impl doso_hal::HalBackend for OvLifecycleHal {
            fn name(&self) -> &'static str {
                "ov-lifecycle-hal"
            }
            fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
                self.inner.sample_proprio(now_us)
            }
            fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
                self.inner.sample_remote(now_us)
            }
            fn set_tx_enabled(&mut self, enabled: bool) {
                self.inner.set_tx_enabled(enabled);
            }
            fn tx_enabled(&self) -> bool {
                self.inner.tx_enabled()
            }
            fn enable_motors(&mut self) -> anyhow::Result<()> {
                self.inner.enable_motors()
            }
            fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
                if clear_errors {
                    *self.disable_clear_calls.lock().unwrap() += 1;
                }
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
                self.inner.send_mit_verified(cmd)
            }
            fn set_vbus_high_rate(&mut self, high_rate: bool) {
                *self.vbus_high_rate.lock().unwrap() = high_rate;
            }
            fn motor_disable_confirmed(&self) -> bool {
                *self.disable_confirmed.lock().unwrap()
            }
            fn take_ov_recovery_failed_mask(&mut self) -> u16 {
                std::mem::take(&mut *self.failed_mask.lock().unwrap())
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        let failed_mask = Arc::new(Mutex::new(0u16));
        let disable_clear_calls = Arc::new(Mutex::new(0usize));
        let vbus_high_rate = Arc::new(Mutex::new(false));
        let disable_confirmed = Arc::new(Mutex::new(true));
        let mut engine = BrainEngine::new(
            Box::new(OvLifecycleHal {
                inner: BenchNullHal::new(true),
                failed_mask: failed_mask.clone(),
                disable_clear_calls: disable_clear_calls.clone(),
                vbus_high_rate: vbus_high_rate.clone(),
                disable_confirmed: disable_confirmed.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. HAL OV recovery failure mask escalates immediately to controlled SitDown with pure-OV latch.
        *failed_mask.lock().unwrap() = 1u16 << 10;
        now_us += 20_000;
        let mut p_fail = standing_proprio(now_us, 59.8, 30.0);
        p_fail.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_fail.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        p_fail.joints[10].status_code = 0;
        engine.step_with_inputs(p_fail, doso_core::RemotePadState::default(), now_us, true);
        assert!(engine.controlled_fault_sit());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.safety.latched_trip_is_pure_overvoltage());

        // Drive SitDown to Grounded while Vbus remains >= 62.5V: auto-clear MUST wait!
        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 63.2, 30.0);
            p.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // In Grounded with Vbus = 63.2V >= 62.5V: defers Type-4(clear=1), polls Vbus high-rate, blocks enable!
        now_us += 20_000;
        let mut p_high_grounded = standing_proprio(now_us, 63.2, 30.0);
        for j in &mut p_high_grounded.joints {
            j.status_code = 0;
        }
        p_high_grounded.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_high_grounded.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        engine.step_with_inputs(
            p_high_grounded,
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(*disable_clear_calls.lock().unwrap(), 0);
        assert!(*vbus_high_rate.lock().unwrap());
        assert!(engine.enable_motors().is_err());

        // Vbus drops below 62.5V (57.0V): automatically emits Type-4(clear=1), then once clean releases latch!
        now_us += 20_000;
        let mut p_drop = standing_proprio(now_us, 57.0, 30.0);
        for j in &mut p_drop.joints {
            j.status_code = 0;
        }
        p_drop.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_drop.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        engine.step_with_inputs(p_drop, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(*disable_clear_calls.lock().unwrap(), 1);
        assert!(engine.safety.latched_fault().is_some());

        now_us += 20_000;
        let mut p_clean = standing_proprio(now_us, 56.5, 30.0);
        for j in &mut p_clean.joints {
            j.status_code = 0;
        }
        engine.step_with_inputs(p_clean, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(engine.deferred_overvoltage_reported_mask(), 1u16 << 10);
        engine
            .enable_motors()
            .expect("pure-OV latch release must allow re-enabling without ClearFault");

        // 2. Non-OV fault (stallOverload) MUST NEVER auto-clear or release SafetyGate latch in Grounded!
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        *disable_clear_calls.lock().unwrap() = 0;
        for _ in 0..doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            now_us += 20_000;
            let mut p_non_ov = standing_proprio(now_us, 52.0, 30.0);
            p_non_ov.joints[4].error_bits = 0x10; // stallOverload
            engine.step_with_inputs(p_non_ov, doso_core::RemotePadState::default(), now_us, true);
        }
        for _ in 0..200 {
            now_us += 20_000;
            let mut p_non_ov = standing_proprio(now_us, 52.0, 30.0);
            p_non_ov.joints[4].error_bits = 0x10;
            engine.step_with_inputs(p_non_ov, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        for _ in 0..15 {
            now_us += 20_000;
            let mut p_after = standing_proprio(now_us, 52.0, 30.0);
            for j in &mut p_after.joints {
                j.status_code = 0;
            }
            engine.step_with_inputs(p_after, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(*disable_clear_calls.lock().unwrap(), 0);
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn smooth_sit_three_boundary_fixes_nan_external_and_elbow_rear_fault() {
        use crate::stance_transition::E_POSE;
        use std::sync::{Arc, Mutex};

        // Edge 1: NaN joint positions in sit_down() are sanitized to last_commanded_pose.
        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        now_us += 20_000;
        let mut p_nan_sit = standing_proprio(now_us, 52.0, 30.0);
        p_nan_sit.joints[2].q = f64::NAN;
        engine.step_with_inputs(
            p_nan_sit,
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.sit_down().unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(captured.lock().unwrap().0[2].q.is_finite());
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Grounded);

        // Edge 2: External session with latest_cmd == None sets SafetyGate::latched_fault on proprio fault.
        engine.disable_motors(false).unwrap();
        engine.external_enter("ext-edge2", now_us).unwrap();
        engine.external_enable_motors().unwrap();
        for _ in 0..doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            now_us += 5_000;
            let mut p_ext_fault = standing_proprio(now_us, 52.0, 30.0);
            p_ext_fault.joints[1].error_bits = 0x10;
            engine.step_with_inputs(
                p_ext_fault,
                doso_core::RemotePadState::default(),
                now_us,
                false,
            );
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
        engine.clear_motor_fault().unwrap();

        // Edge 3: All-Elbow rear-leg fault in enter_controlled_fault_sit skips ElbowToX flip into Damping.
        use crate::stance_transition::X_SIT_POSE;
        let mut elbow_engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        elbow_engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        elbow_engine.switch_profile("elbow").unwrap();
        let mut t = 100_000u64;
        elbow_engine.step_with_inputs(
            pose_proprio(t, &X_SIT_POSE),
            doso_core::RemotePadState::default(),
            t,
            true,
        );
        elbow_engine.enable_motors().unwrap();
        elbow_engine.stand_up().unwrap();
        for _ in 0..800 {
            t += 20_000;
            let q12 = if elbow_engine.fsm == FsmState::Standing {
                E_POSE
            } else {
                std::array::from_fn(|k| elbow_engine.last_commanded_pose.0[k])
            };
            elbow_engine.step_with_inputs(
                pose_proprio(t, &q12),
                doso_core::RemotePadState::default(),
                t,
                true,
            );
            if elbow_engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(elbow_engine.fsm, FsmState::Standing);

        for _ in 0..doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            t += 20_000;
            let mut p_rear_fault = pose_proprio(t, &E_POSE);
            p_rear_fault.joints[8].error_bits = 0x10; // RR_calf faulted
            elbow_engine.step_with_inputs(
                p_rear_fault,
                doso_core::RemotePadState::default(),
                t,
                true,
            );
        }
        assert_eq!(
            elbow_engine.fsm,
            FsmState::Damping,
            "All-Elbow with faulted rear calf must skip ElbowToX flip and enter slow Damping"
        );
        assert!(!elbow_engine.controlled_fault_sit());
    }

    #[test]
    fn walk_brake_then_tolerates_transient_infer_errors_and_smooth_sits_on_sustained_error() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct SwitchableFailBackend {
            fail: Arc<AtomicBool>,
            inner: doso_policy::AnalyticalMockBackend,
        }
        impl doso_policy::InferenceBackend for SwitchableFailBackend {
            fn backend_name(&self) -> &'static str {
                "switchable-fail-mock"
            }
            fn infer_into(
                &mut self,
                inputs: &[(&str, &[f32])],
                outputs: &mut [Vec<f32>],
            ) -> anyhow::Result<()> {
                if self.fail.load(Ordering::SeqCst) {
                    anyhow::bail!("injected onnx failure");
                }
                self.inner.infer_into(inputs, outputs)
            }
        }

        let yaml = format!(
            r#"
schema_version: 2
name: walk_brake_fail_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: {:?}
  stand_up_counts: 10
  sit_down_counts: 10
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-0.41, -3.14, 0.0, -0.41, -3.14, -3.14, -0.41, -3.14, -6.28, -0.41, -3.14, 0.0, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [0.41, 3.14, 3.14, 0.41, 3.14, 0.0, 0.41, 3.14, 0.0, 0.41, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: {{ hip: 90.0, thigh: 90.0, calf: 90.0 }}
  kd: {{ hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }}
  stand_kd: {{ hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }}
command_limits:
  vx_max: 2.5
  vy_max: 0.8
  yaw_max: 2.0
"#,
            STANDING
        );

        let fail_flag = Arc::new(AtomicBool::new(false));
        let pkg = LoadedPolicyPackage::load_and_verify(
            &yaml,
            b"mock-walk-fail",
            None,
            Some(Box::new(SwitchableFailBackend {
                fail: fail_flag.clone(),
                inner: doso_policy::AnalyticalMockBackend::default(),
            })),
        )
        .unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("flat")).unwrap();
        engine.switch_profile("flat").unwrap();
        engine.set_speed_mode(super::SpeedMode::High);
        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        for _ in 0..20 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Enter high-speed Walking -> StandUp triggers WalkBrakeThen; 2 transient errors must hold kp & resume.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.vx > 2.0);
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen {
                target_after: super::WalkBrakeTarget::StandUp,
                infer_err_streak: 0,
                ..
            })
        ));

        fail_flag.store(true, Ordering::SeqCst);
        for expected_streak in 1..=2u8 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            assert_eq!(engine.fsm, FsmState::Transitioning);
            assert!(engine.last_commanded_kp.0[0] > 50.0);
            assert!(matches!(
                engine.transition_task,
                Some(super::TransitionTask::WalkBrakeThen {
                    infer_err_streak,
                    ..
                }) if infer_err_streak == expected_streak
            ));
        }

        fail_flag.store(false, Ordering::SeqCst);
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen {
                infer_err_streak: 0,
                ..
            })
        ));
        for _ in 0..160 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);

        // 2. Sustained 3-tick ONNX error in WalkBrakeThen smoothly runs analytic SitDown (never Damping).
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen { .. })
        ));
        fail_flag.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            assert_ne!(engine.fsm, FsmState::Damping);
        }
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.pending_disable_after_sit());
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::SitDown { .. })
        ));
        for _ in 0..50 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
    }

    #[test]
    fn deferred_pending_disable_never_damps_past_3s_and_sits_on_slope_or_landing() {
        // Subcase A: Handstand active past 3s (5.0s inverted) keeps Walking balance active, then smooth SitDown when upright.
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 200_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.set_handstand_cmd(true).unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        let mut inv = standing_proprio(now_us, 52.0, 30.0);
        inv.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.latest_proprio = inv;
        engine.safe_sit_and_disable("yunzhuo_h_off").unwrap();
        assert!(engine.pending_disable_after_sit());
        for _ in 0..250 {
            now_us += 20_000; // 5.0s total inverted (> 3.0s)
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.imu.projected_gravity = [0.99, 0.0, -0.05];
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(
                engine.fsm,
                FsmState::Walking,
                "deferred SitDown must never drop handstand into Damping"
            );
            assert!(engine.safety.motor_output_enabled());
        }
        assert!(engine.pending_disable_defer_warned);
        for _ in 0..400 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            assert_ne!(engine.fsm, FsmState::Damping);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // Subcase B: Walking settled stationary on a 38-deg slope (cos=0.78 < 0.85) smooth-sits after 0.5s settle.
        let mut slope_engine = standing_engine("thunder_flat_v1_0_0");
        let mut t_slope = 300_000u64;
        slope_engine.step_with_inputs(
            standing_proprio(t_slope, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_slope,
            true,
        );
        slope_engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.2,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        t_slope += 20_000;
        let mut slope_p = standing_proprio(t_slope, 52.0, 30.0);
        slope_p.imu.projected_gravity = [0.625, 0.0, -0.78];
        slope_engine.step_with_inputs(slope_p, doso_core::RemotePadState::default(), t_slope, true);
        slope_engine.safe_sit_and_disable("slope_stop").unwrap();
        assert_eq!(slope_engine.fsm, FsmState::Walking);
        assert!(slope_engine.pending_disable_after_sit());
        for _ in 0..400 {
            t_slope += 20_000;
            let mut p = standing_proprio(t_slope, 52.0, 30.0);
            p.imu.projected_gravity = [0.625, 0.0, -0.78];
            slope_engine.step_with_inputs(p, doso_core::RemotePadState::default(), t_slope, true);
            assert_ne!(slope_engine.fsm, FsmState::Damping);
            if slope_engine.fsm == FsmState::Grounded && !slope_engine.safety.motor_output_enabled()
            {
                break;
            }
        }
        assert_eq!(slope_engine.fsm, FsmState::Grounded);
        assert!(!slope_engine.safety.motor_output_enabled());

        // Subcase C: Mid-MotionJump tilted (cos=0.25) defers safe_sit_and_disable without Damping, then sits on landing.
        let mut jump_engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut jump_engine);
        let mut t_jump = settle_standing_with_jump(&mut jump_engine, 400_000);
        jump_engine.set_jump_armed(true, t_jump).unwrap();
        jump_engine.trigger_jump(t_jump, true).unwrap();
        t_jump += 20_000;
        let mut air_p = standing_proprio(t_jump, 52.0, 30.0);
        air_p.imu.projected_gravity = [0.968, 0.0, -0.25];
        jump_engine.step_with_inputs(air_p, doso_core::RemotePadState::default(), t_jump, true);
        jump_engine.safe_sit_and_disable("yunzhuo_h_off").unwrap();
        assert_eq!(jump_engine.fsm, FsmState::Transitioning);
        assert!(jump_engine.jump_status(t_jump).active);
        assert!(jump_engine.pending_disable_after_sit());
        for _ in 0..400 {
            t_jump += 20_000;
            jump_engine.step_with_inputs(
                standing_proprio(t_jump, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                t_jump,
                true,
            );
            assert_ne!(jump_engine.fsm, FsmState::Damping);
            if jump_engine.fsm == FsmState::Grounded && !jump_engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(jump_engine.fsm, FsmState::Grounded);
        assert!(!jump_engine.safety.motor_output_enabled());
    }

    #[test]
    fn silent_status_zero_drop_recovers_online_and_full_charge_biased_adc_does_not_block_ov() {
        use std::sync::atomic::{AtomicU16, Ordering};
        use std::sync::{Arc, Mutex};

        use doso_core::{WalkCommand, ROBSTRIDE_FAULT_OVERVOLTAGE};
        use doso_hal::HalBackend;
        use doso_safety::COMPRESSED_OVERVOLTAGE_BIT;

        struct SilentAndOvTrackHal {
            inner: BenchNullHal,
            ov_joints: Arc<Mutex<Vec<usize>>>,
            silent_joints: Arc<Mutex<Vec<usize>>>,
            failed_mask: Arc<AtomicU16>,
        }
        impl HalBackend for SilentAndOvTrackHal {
            fn name(&self) -> &'static str {
                "socketcan-mock"
            }
            fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
                self.inner.sample_proprio(now_us)
            }
            fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
                self.inner.sample_remote(now_us)
            }
            fn set_tx_enabled(&mut self, enabled: bool) {
                self.inner.set_tx_enabled(enabled);
            }
            fn tx_enabled(&self) -> bool {
                self.inner.tx_enabled()
            }
            fn enable_motors(&mut self) -> anyhow::Result<()> {
                self.inner.enable_motors()
            }
            fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
                self.inner.send_mit_verified(cmd)
            }
            fn recover_overvoltage_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.ov_joints.lock().unwrap().push(flat_idx);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn recover_silent_disable_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.silent_joints.lock().unwrap().push(flat_idx);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn take_ov_recovery_failed_mask(&mut self) -> u16 {
                self.failed_mask.swap(0, Ordering::AcqRel)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        // 1. Single biased ADC reading (62.6V) among 16 motors at 58.8V must not raise fresh_bus_vbus_v >= 62.5V.
        let mut p_bias = standing_proprio(1_000_000, 58.8, 30.0);
        p_bias.joints[15].vbus_v = 62.6;
        let median_v = BrainEngine::fresh_bus_vbus_v(&p_bias, 1_000_000).unwrap();
        assert!(
            (median_v - 58.8).abs() < 1e-3,
            "expected median 58.8V, got {median_v}"
        );

        // With only 2 fresh joints [58.8, 62.6], n <= 2 falls back conservatively to max (62.6V).
        for j in &mut p_bias.joints[..14] {
            j.online = false;
        }
        let pair_v = BrainEngine::fresh_bus_vbus_v(&p_bias, 1_000_000).unwrap();
        assert!(
            (pair_v - 62.6).abs() < 1e-3,
            "expected 2-joint fallback 62.6V, got {pair_v}"
        );

        // 2. Setup enabled Standing engine using trackable HAL.
        let ov_joints = Arc::new(Mutex::new(Vec::new()));
        let silent_joints = Arc::new(Mutex::new(Vec::new()));
        let failed_mask = Arc::new(AtomicU16::new(0));
        let mut engine = BrainEngine::new(
            Box::new(SilentAndOvTrackHal {
                inner: BenchNullHal::new(true),
                ov_joints: ov_joints.clone(),
                silent_joints: silent_joints.clone(),
                failed_mask: failed_mask.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_from_dir(
            repo_root()
                .join("models")
                .join("packages")
                .join("thunder_flat_v1_0_0"),
        )
        .expect("baseline package must load");
        engine.register_policy(pkg, Some("active")).unwrap();
        engine.switch_profile("active").unwrap();
        engine.step_with_inputs(
            standing_proprio(5_000, 58.8, 30.0),
            doso_core::RemotePadState::default(),
            5_000,
            false,
        );
        engine.enable_motors_at(10_000).unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16(STANDING);

        let mut now_us = 10_000u64;
        for _ in 0..15 {
            now_us += 20_000; // advance past DEFAULT_ENABLE_STATUS_GRACE_US (150ms) -> 310_000us
            let p = standing_proprio(now_us, 58.8, 30.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(engine.safety.motor_output_enabled());

        // 3. Single motor silent status_code=0 drop for 2 ticks (10ms) recovers online without OV masking.
        now_us += 5_000;
        let mut p_drop1 = standing_proprio(now_us, 58.8, 30.0);
        p_drop1.joints[3].status_code = 0;
        engine.step_with_inputs(p_drop1, doso_core::RemotePadState::default(), now_us, false);
        assert!(silent_joints.lock().unwrap().is_empty());

        now_us += 5_000;
        let mut p_drop2 = standing_proprio(now_us, 58.8, 30.0);
        p_drop2.joints[3].status_code = 0;
        engine.step_with_inputs(p_drop2, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(*silent_joints.lock().unwrap(), vec![3]);
        assert!(ov_joints.lock().unwrap().is_empty());
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.ov_recovery.reported_joint_mask, 0);

        // Return motor 3 to enabled state cleanly.
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 58.8, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );

        // 4. Simultaneous 8-motor OV at 58.8V with 1 biased 62.6V ADC recovers online without Damping.
        now_us += 20_000;
        let mut p_ov8 = standing_proprio(now_us, 58.8, 30.0);
        p_ov8.joints[15].vbus_v = 62.6;
        for j in &mut p_ov8.joints[..8] {
            j.status_code = 0;
            j.fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
            j.error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        }
        engine.step_with_inputs(p_ov8, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(*ov_joints.lock().unwrap(), vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Standing);

        // 5. Constant deceleration on vy (5.0 m/s^2) and yaw (8.0 rad/s^2) independent of Vbus.
        engine.fsm = FsmState::Walking;
        engine.ramped_walk_cmd = WalkCommand {
            vx: 0.0,
            vy: 1.0,
            yaw: 2.0,
        };
        let cmd_decel = engine.advance_ramped_walk_cmd(WalkCommand::default(), 0.02);
        assert!(
            (cmd_decel.vy - 0.90).abs() < 1e-9 && (cmd_decel.yaw - 1.84).abs() < 1e-9,
            "expected constant vy/yaw decel (0.90, 1.84), got {cmd_decel:?}"
        );

        // 6. Failed silent-drop HAL recovery escalates without stamping synthetic OV reported bits.
        engine.fsm = FsmState::Standing;
        engine.ov_recovery.clear_all();
        now_us += 5_000;
        let mut p_s1 = standing_proprio(now_us, 58.8, 30.0);
        p_s1.joints[4].status_code = 0;
        engine.step_with_inputs(p_s1, doso_core::RemotePadState::default(), now_us, false);
        now_us += 5_000;
        let mut p_s2 = standing_proprio(now_us, 58.8, 30.0);
        p_s2.joints[4].status_code = 0;
        engine.step_with_inputs(p_s2, doso_core::RemotePadState::default(), now_us, false);
        assert_ne!(engine.ov_recovery.silent_recovering_mask & (1u16 << 4), 0);

        now_us += 5_000;
        failed_mask.store(1u16 << 4, Ordering::Release);
        let mut p_s3 = standing_proprio(now_us, 58.8, 30.0);
        p_s3.joints[4].status_code = 0;
        engine.step_with_inputs(p_s3, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(
            engine.ov_recovery.reported_joint_mask, 0,
            "failed silent drop recovery must not stamp deferred OV bits"
        );
        assert!(engine.safety.latched_fault().is_some());
    }

    #[test]
    fn p0_walk_brake_preserves_ramp_blocks_high_speed_profile_switch_and_uses_ramped_runjump_vx() {
        use super::{TransitionTask, WalkBrakeTarget};
        use doso_core::WalkCommand;

        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let stairs_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_stairs_v0_0_13"),
        )
        .unwrap();
        engine.register_policy(stairs_pkg, Some("stairs")).unwrap();

        // Enter Walking and build up ramped forward velocity.
        let mut now_us = 20_000u64;
        engine
            .set_walk_velocity(WalkCommand {
                vx: 1.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        let mut p = standing_proprio(now_us, 52.0, 30.0);
        for w in 12..16 {
            p.joints[w].dq = 10.0;
        }
        for _ in 0..80 {
            now_us += 5_000;
            p.monotonic_us = now_us;
            p.imu.timestamp_us = now_us;
            for j in &mut p.joints {
                j.last_seen_us = now_us;
            }
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.ramped_walk_cmd.vx > 0.8);

        // P0-5a: High-speed profile switch must be refused instead of snapping open-loop mid-sprint.
        assert!(
            engine.switch_profile("stairs").is_err(),
            "switch_profile must reject high-speed Walking switch"
        );

        // P0-2: Entering WalkBrakeThen and receiving set_walk_velocity(0) must preserve smooth ramp.
        let vx_before_brake = engine.ramped_walk_cmd.vx;
        engine.safe_sit_and_disable("test_high_speed_stop").unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::SitDown,
                ..
            })
        ));
        engine.set_walk_velocity(WalkCommand::default()).unwrap();
        assert!(
            (engine.ramped_walk_cmd.vx - vx_before_brake).abs() < 1e-6,
            "set_walk_velocity(0) during WalkBrakeThen must not slam ramped_walk_cmd to 0"
        );

        // P0-5b: safe_sit_and_disable during ProfileSwitch{settling_walk: true} routes through WalkBrakeThen.
        engine.force_wheel_stop = false;
        engine.pending_disable_after_sit = false;
        engine.fsm = FsmState::Transitioning;
        engine.transition_task = Some(TransitionTask::ProfileSwitch {
            target_profile: "stairs".to_string(),
            settling_walk: true,
            settle_ticks: 10,
            waited_settle_ticks: 0,
            rising_to_dock: false,
            dock_height_m: 0.45,
            rise_ticks: 0,
            dock_settled_ticks: 0,
            entry_pose: JointVec16::default(),
            entry_kp: JointVec16::default(),
            entry_kd: JointVec16::default(),
            step: 0,
            total: 40,
            infer_err_streak: 0,
        });
        engine
            .safe_sit_and_disable("test_profile_switch_stop")
            .unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::SitDown,
                ..
            })
        ));
    }

    #[test]
    fn pending_disable_escalates_side_fallen_handstand_tilted_moving_and_sit_err() {
        // 1. Side-fallen handstand (|gy| > 0.70, cos < 0.55) escalates to Damping past PENDING_DISABLE_MAX_DEFER_US.
        let mut hs = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 100_000u64;
        hs.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        hs.set_handstand_cmd(true).unwrap();
        let mut side = standing_proprio(now_us, 52.0, 30.0);
        side.imu.projected_gravity = [0.0, 0.99, -0.05];
        hs.latest_proprio = side;
        hs.safe_sit_and_disable("side_fallen_hs").unwrap();
        assert_eq!(hs.fsm, FsmState::Walking);
        for _ in 0..255 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.imu.projected_gravity = [0.0, 0.99, -0.05];
            hs.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if hs.fsm == FsmState::Damping {
                break;
            }
        }
        assert_eq!(
            hs.fsm,
            FsmState::Damping,
            "side-fallen handstand must escalate to Damping past 5s defer timeout"
        );

        // 2. Non-handstand tilted [0.55..0.85) with wheels spinning fast escalates past PENDING_DISABLE_MAX_DEFER_US.
        let mut tilt = standing_engine("thunder_flat_v1_0_0");
        let mut t_tilt = 200_000u64;
        tilt.step_with_inputs(
            standing_proprio(t_tilt, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_tilt,
            true,
        );
        tilt.set_walk_velocity(doso_core::WalkCommand {
            vx: 0.2,
            vy: 0.0,
            yaw: 0.0,
        })
        .unwrap();
        t_tilt += 20_000;
        let mut p_init = standing_proprio(t_tilt, 52.0, 30.0);
        p_init.imu.projected_gravity = [0.71, 0.0, -0.70]; // cos=0.70 in [0.55, 0.85)
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_init.joints[w].dq = 6.0;
        }
        tilt.step_with_inputs(p_init, doso_core::RemotePadState::default(), t_tilt, true);
        tilt.safe_sit_and_disable("tilted_moving").unwrap();
        assert_eq!(tilt.fsm, FsmState::Walking);
        assert!(tilt.pending_disable_after_sit());
        for _ in 0..255 {
            t_tilt += 20_000;
            let mut p = standing_proprio(t_tilt, 52.0, 30.0);
            p.imu.projected_gravity = [0.71, 0.0, -0.70]; // cos=0.70 in [0.55, 0.85)
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p.joints[w].dq = 6.0; // > 4.0 rad/s blocks stationary SitDown
            }
            tilt.step_with_inputs(p, doso_core::RemotePadState::default(), t_tilt, true);
            if tilt.fsm == FsmState::Damping {
                break;
            }
        }
        assert_eq!(
            tilt.fsm,
            FsmState::Damping,
            "tilted fast-rolling dead zone must escalate to Damping after 5s"
        );

        // 3. Asymmetric rear knee making deferred sit_down() return Err escalates to Damping instead of dropping pending flag.
        let mut asym = standing_engine("thunder_flat_v1_0_0");
        asym.fsm = FsmState::Walking;
        let mut t_a = 300_000u64;
        let mut p_asym = standing_proprio(t_a, 52.0, 30.0);
        p_asym.joints[8].q = -4.0; // RR_calf negative (< -PI elbow-branch)
        p_asym.joints[11].q = 1.96; // RL_calf positive -> asymmetric rear knee branch!
        asym.latest_proprio = p_asym;
        asym.pending_disable_after_sit = true;
        asym.pending_disable_started_us = Some(t_a);
        t_a += 20_000;
        p_asym.monotonic_us = t_a;
        p_asym.imu.timestamp_us = t_a;
        for j in &mut p_asym.joints {
            j.last_seen_us = t_a;
        }
        asym.step_with_inputs(p_asym, doso_core::RemotePadState::default(), t_a, true);
        assert_eq!(
            asym.fsm,
            FsmState::Damping,
            "Err from deferred sit_down must escalate to Damping"
        );
    }

    #[test]
    fn inverted_standing_refuses_sit_and_walk_and_damp_defers_dynamic() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let mut inv = standing_proprio(50_000, 52.0, 30.0);
        inv.imu.projected_gravity = [0.0, 0.0, 1.0]; // upside-down in Standing (e.g. post-jump hold)
        engine.latest_proprio = inv;
        assert!(engine.sit_down().is_err());
        assert!(engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.5,
                vy: 0.0,
                yaw: 0.0
            })
            .is_err());

        // damp() while handstand_cmd is active defers smoothly instead of cutting stiffness immediately.
        let mut hs = standing_engine("thunder_handstand_v3_0_0");
        hs.step_with_inputs(
            standing_proprio(60_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            60_000,
            true,
        );
        hs.set_handstand_cmd(true).unwrap();
        let mut vertical = standing_proprio(80_000, 52.0, 30.0);
        vertical.imu.projected_gravity = [0.99, 0.0, -0.05];
        hs.step_with_inputs(vertical, doso_core::RemotePadState::default(), 80_000, true);
        hs.damp().unwrap();
        assert_eq!(hs.fsm, FsmState::Walking);
        assert!(hs.pending_disable_after_sit());
    }

    #[test]
    fn walk_brake_starts_timer_post_ramp_returns_to_walking_above_4rad_and_analytic_guards_wheels()
    {
        use super::{TransitionTask, WalkBrakeTarget, WALK_BRAKE_MAX_TICKS};

        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.set_speed_mode(super::SpeedMode::High);
        let mut now_us = 20_000u64;
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..35 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.vx > 1.5);
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::StandUp,
                ..
            })
        ));

        // While ramped_walk_cmd > 0, waited_ticks MUST stay 0; keep wheels at 6.0 rad/s (> 4.0 rad/s).
        for _ in 0..10 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p.joints[w].dq = 6.0;
            }
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if !engine.ramped_walk_cmd.is_zero() {
                if let Some(TransitionTask::WalkBrakeThen { waited_ticks, .. }) =
                    engine.transition_task
                {
                    assert_eq!(
                        waited_ticks, 0,
                        "waited_ticks must not start counting until ramped_walk_cmd reaches zero"
                    );
                }
            }
        }

        // Advance past ramp + WALK_BRAKE_MAX_TICKS while wheels stay at 6.0 rad/s (> 4.0):
        // StandUp target must return safely to Walking(0), never Damping or open-loop StandUp!
        for _ in 0..(WALK_BRAKE_MAX_TICKS + 40) {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p.joints[w].dq = 6.0;
            }
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Walking {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.walk_cmd.is_zero());

        // analytic_smooth_sit_and_disable with fast wheels (> 4.0 rad/s) falls back to progressive Damping.
        let mut p_fast = standing_proprio(now_us + 20_000, 52.0, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_fast.joints[w].dq = 8.0;
        }
        engine.analytic_smooth_sit_and_disable(&p_fast, p_fast.monotonic_us, "test_fast_wheel");
        assert_eq!(engine.fsm, FsmState::Damping);
    }

    #[test]
    fn handstand_yaw_ramps_smoothly_on_remote_loss_and_arbiter_expiry() {
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 100_000u64;
        let h_low = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(false),
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), h_low, now_us, true);
        now_us += 20_000;
        let pad_yaw = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(true),
            rx: 0.8,
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad_yaw, now_us, true);
        engine.set_handstand_cmd(true).unwrap();
        engine.handstand_ramped_yaw = 9.0;

        // Lose YunZhuo link (>500ms timeout): handstand_ramped_yaw must ramp down smoothly, NOT snap to 0 in 1 tick!
        now_us += 600_000;
        let mut inv = standing_proprio(now_us, 52.0, 30.0);
        inv.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.step_with_inputs(inv, doso_core::RemotePadState::default(), now_us, true);
        assert!(!engine.handstand_enabled());
        assert!(
            engine.handstand_ramped_yaw > 1.0 && engine.handstand_ramped_yaw < 9.0,
            "remote loss must smoothly ramp handstand_ramped_yaw down, got {}",
            engine.handstand_ramped_yaw
        );

        // Arbiter lease expiry must also preserve smooth handstand_ramped_yaw decay.
        engine.arbiter.acquire_grpc("hs-op", now_us).unwrap();
        engine.handstand_ramped_yaw = 9.0;
        let exp_us = engine.arbiter.lease_expires_us();
        let mut inv2 = standing_proprio(exp_us + 20_000, 52.0, 30.0);
        inv2.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.step_with_inputs(
            inv2,
            doso_core::RemotePadState::default(),
            exp_us + 20_000,
            true,
        );
        assert!(
            engine.handstand_ramped_yaw > 1.0 && engine.handstand_ramped_yaw < 9.0,
            "arbiter expiry must smoothly ramp handstand_ramped_yaw down, got {}",
            engine.handstand_ramped_yaw
        );
    }

    #[test]
    fn recovery_and_external_height_resets_before_sit_and_failed_recovery_auto_clears_and_reclaims()
    {
        let pkg_dir = repo_root().join("models").join("packages");
        let h_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_height_v1_0_0")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(h_pkg, Some("height")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("height").unwrap();

        // Simulate stale pre-fall 0.15m height before entering External/Recovery, then sit-exit while upright.
        engine.set_body_height(0.15).unwrap();
        engine.height.current_m = 0.15;
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.external_enter("ext-height", now_us).unwrap();
        engine.external_enable_motors_at(now_us).unwrap();
        let mut ext_cmd = doso_core::MitCmd16::default();
        ext_cmd.0[0] = doso_core::MitTarget::leg_pd(0.0, 90.0, 5.0);
        engine
            .external_submit_frame(1, ext_cmd, now_us + 5_000)
            .unwrap();
        engine.step_with_inputs(
            standing_proprio(now_us + 10_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 10_000,
            true,
        );
        engine.safe_sit_and_disable("ext_upright_exit").unwrap();
        assert!(
            (engine.height.current_m - engine.height.max_m).abs() < 1e-6,
            "upright External/Recovery sit-exit must reset height to max_m ({}) instead of stale 0.15m (got {})",
            engine.height.max_m,
            engine.height.current_m
        );
        for _ in 0..200 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);

        // Failed recovery session with disabled motors is reclaimable by recovery_enter, YunZhuo H, and auto-clears past lease timeout.
        let tok = engine.recovery_enter("op-stale", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        engine.disable_motors(false).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Failed
        );

        // 1) Auto-clears after lease expiry when ticking in Failed.
        let exp_us = now_us + crate::recovery::RecoveryRuntime::LEASE_TIMEOUT_US + 50_000;
        engine.step_with_inputs(
            standing_proprio(exp_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            exp_us,
            true,
        );
        assert!(!engine.recovery.selected());
        assert_eq!(engine.fsm, FsmState::Grounded);

        // 2) Immediate reclaim by recovery_enter before auto-clear timeout.
        let tok2 = engine.recovery_enter("op-reclaim-1", exp_us).unwrap();
        engine.recovery_enable_motors(&tok2, exp_us).unwrap();
        engine.disable_motors(false).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Failed
        );
        let tok3 = engine
            .recovery_enter("op-reclaim-2", exp_us + 20_000)
            .unwrap();
        assert!(!tok3.is_empty());

        // 3) Immediate reclaim by YunZhuo H rising edge.
        engine
            .recovery_enable_motors(&tok3, exp_us + 20_000)
            .unwrap();
        engine.disable_motors(false).unwrap();
        let h_low = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(false),
            ..Default::default()
        };
        engine.step_with_inputs(
            standing_proprio(exp_us + 40_000, 52.0, 30.0),
            h_low,
            exp_us + 40_000,
            true,
        );
        let h_high = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(true),
            ..Default::default()
        };
        engine.step_with_inputs(
            standing_proprio(exp_us + 60_000, 52.0, 30.0),
            h_high,
            exp_us + 60_000,
            true,
        );
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.recovery.selected());
    }

    #[test]
    fn sit_disable_rejects_profile_switch_and_height_low_reversal_ramps_and_ov_preserves_hal_mask()
    {
        use std::sync::{
            atomic::{AtomicU16, Ordering},
            Arc,
        };

        struct ActiveMaskHal {
            inner: BenchNullHal,
            active_mask: Arc<AtomicU16>,
        }
        impl doso_hal::HalBackend for ActiveMaskHal {
            fn name(&self) -> &'static str {
                "socketcan-mock"
            }
            fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
                self.inner.sample_proprio(now_us)
            }
            fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
                self.inner.sample_remote(now_us)
            }
            fn set_tx_enabled(&mut self, enabled: bool) {
                self.inner.set_tx_enabled(enabled);
            }
            fn tx_enabled(&self) -> bool {
                self.inner.tx_enabled()
            }
            fn enable_motors(&mut self) -> anyhow::Result<()> {
                self.inner.enable_motors()
            }
            fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
                self.inner.send_mit_verified(cmd)
            }
            fn ov_recovery_active_mask(&self) -> u16 {
                self.active_mask.load(Ordering::Acquire)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        // 1. switch_profile and set_body_height refuse when pending_disable_after_sit is active;
        //    low-speed reversal +0.5 -> -0.5 ramps instead of snapping.
        let mut h_engine = standing_engine("thunder_height_v1_0_0");
        let flat_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_flat_v1_0_0"),
        )
        .unwrap();
        h_engine.register_policy(flat_pkg, Some("flat")).unwrap();
        h_engine.ramped_walk_cmd = doso_core::WalkCommand {
            vx: 0.5,
            vy: 0.0,
            yaw: 0.0,
        };
        let rev = h_engine.advance_ramped_walk_cmd(
            doso_core::WalkCommand {
                vx: -0.5,
                vy: 0.0,
                yaw: 0.0,
            },
            0.02,
        );
        assert!(
            rev.vx > 0.35 && rev.vx < 0.5,
            "low-speed reversal +0.5 -> -0.5 must ramp cleanly instead of 1.0 m/s snap, got {}",
            rev.vx
        );
        h_engine.pending_disable_after_sit = true;
        assert!(h_engine.switch_profile("flat").is_err());
        assert!(h_engine.set_body_height(0.30).is_err());

        // 2. On socketcan, maybe_auto_clear_grounded_overvoltage waits for fresh Vbus instead of trusting stale pack_vbus_v;
        //    1-frame unrelated non-OV fault does NOT wipe hal_active suppression mask on an actively recovering OV joint.
        let active_mask = Arc::new(AtomicU16::new(1u16 << 2));
        let mut can_engine = BrainEngine::new(
            Box::new(ActiveMaskHal {
                inner: BenchNullHal::new(true),
                active_mask: active_mask.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let flat_pkg2 = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_flat_v1_0_0"),
        )
        .unwrap();
        can_engine.register_policy(flat_pkg2, Some("flat")).unwrap();
        can_engine.switch_profile("flat").unwrap();
        can_engine.ov_recovery.pending_grounded_clear = true;
        let mut stale_p = standing_proprio(500_000, 50.0, 30.0);
        for j in &mut stale_p.joints {
            j.vbus_updated_us = 100_000; // stale (> 50ms old)
            j.status_code = 0;
        }
        stale_p.joints[0].fault_bits = super::ROBSTRIDE_FAULT_OVERVOLTAGE;
        can_engine.maybe_auto_clear_grounded_overvoltage(&stale_p, 500_000);
        assert_eq!(
            can_engine.ov_recovery.grounded_clear_attempts, 0,
            "stale pack_vbus_v on socketcan must defer grounded clear until fresh Vbus arrives"
        );

        can_engine.ov_recovery.clear_all();
        can_engine.step_with_inputs(
            standing_proprio(595_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            595_000,
            false,
        );
        can_engine.enable_motors_at(600_000).unwrap();
        can_engine.fsm = FsmState::Standing;
        // Advance past 150ms enable status grace window.
        let mut t_mix = 620_000u64;
        for _ in 0..10 {
            t_mix += 20_000;
            can_engine.step_with_inputs(
                standing_proprio(t_mix, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                t_mix,
                true,
            );
        }
        assert!(can_engine.safety.past_enable_status_grace(t_mix));
        // Run 7 consecutive ticks (6 <= 7 < 10): joint 2 is in hal_active (status_code=0),
        // joint 3 shows OV (ov_count=1), and unrelated joint 5 has transient error_bits=0x04 (< 10-frame trip).
        // Preserving hal_active OV suppression on joint 2 keeps unexpected_disabled_streak[2] == 0 so motors stay enabled.
        for _ in 0..7 {
            t_mix += 5_000;
            let mut p_mix = standing_proprio(t_mix, 52.0, 30.0);
            p_mix.joints[2].status_code = 0;
            p_mix.joints[3].fault_bits = super::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p_mix.joints[3].error_bits = super::COMPRESSED_OVERVOLTAGE_BIT;
            p_mix.joints[5].error_bits = 0x04;
            can_engine.step_with_inputs(p_mix, doso_core::RemotePadState::default(), t_mix, false);
        }
        assert!(
            can_engine.safety.motor_output_enabled(),
            "unrelated transient non-OV glitches must not wipe hal_active OV suppression on joint 2"
        );
    }

    #[test]
    fn all_locomotion_policies_split_normal_vs_high_and_global_speed_scale_caps_every_input() {
        let pkg_dir = repo_root().join("models").join("packages");
        let cases: &[(&str, &str, (f64, f64, f64), (f64, f64, f64))] = &[
            ("thunder_stairs_v0_0_13", "stairs", (1.0, 0.6, 1.0), (3.8, 1.0, 1.7)),
            ("thunder_elbow_v0_6_5", "elbow", (1.0, 0.6, 1.0), (2.2, 1.0, 1.7)),
            ("thunder_platform_v2_8_0", "platform", (1.0, 0.5, 0.9), (1.8, 0.5, 0.9)),
            ("thunder_height_v1_0_0", "height", (1.0, 0.6, 1.0), (1.5, 0.6, 1.0)),
            ("thunder_runjump_v0_0_19", "runjump", (1.0, 0.4, 1.0), (2.2, 0.4, 1.0)),
            ("thunder_handstand_v3_0_0", "handstand", (1.0, 0.5, 9.5), (1.2, 0.5, 9.5)),
            ("thunder_flat_v1_0_0", "flat", (1.0, 1.0, 1.0), (2.5, 1.0, 1.0)),
            ("thunder_broadjump_v0_0_19", "broadjump", (0.66, 0.4, 1.0), (0.66, 0.4, 1.0)),
        ];

        for (dir_name, _slot, exp_normal, exp_high) in cases {
            let yaml_path = pkg_dir.join(dir_name).join("policy.yaml");
            let yaml_text = std::fs::read_to_string(&yaml_path)
                .unwrap_or_else(|e| panic!("failed reading {}: {e}", yaml_path.display()));
            let manifest = doso_policy::PolicyManifest::from_yaml_str(&yaml_text)
                .unwrap_or_else(|e| panic!("failed parsing {}: {e}", yaml_path.display()));
            let normal = manifest.command_limits.effective_limits(false);
            let high = manifest.command_limits.effective_limits(true);
            assert!(
                (normal.0 - exp_normal.0).abs() < 1e-6
                    && (normal.1 - exp_normal.1).abs() < 1e-6
                    && (normal.2 - exp_normal.2).abs() < 1e-6,
                "{dir_name} Normal limits {normal:?} != {exp_normal:?}"
            );
            assert!(
                (high.0 - exp_high.0).abs() < 1e-6
                    && (high.1 - exp_high.1).abs() < 1e-6
                    && (high.2 - exp_high.2).abs() < 1e-6,
                "{dir_name} High limits {high:?} != {exp_high:?}"
            );
        }

        // Verify stairs Normal vs High + robot-wide speed_scale across YunZhuo, delegated sticks, and gRPC Walk.
        let stairs_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_stairs_v0_0_13")).unwrap();
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(stairs_pkg, Some("stairs")).unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Default stairs Normal @ 100% caps at (1.0, 0.6, 1.0) — NOT 3.8!
        let snap0 = engine.speed_limit_snapshot();
        assert_eq!(snap0.mode, super::SpeedMode::Normal);
        assert!((snap0.scale - 1.0).abs() < 1e-6);
        assert!((snap0.normal_vx_max - 1.0).abs() < 1e-6);
        assert!((snap0.high_vx_max - 3.8).abs() < 1e-6);
        assert!((snap0.effective_vx_max - 1.0).abs() < 1e-6);

        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };
        now_us += 20_000;
        let s0 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s0.pad, now_us, true);

        now_us += 20_000;
        yz.left_stick = [-1.0, 1.0];
        yz.right_stick = [-1.0, 0.0];
        let s1 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s1.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!((engine.walk_command().vx - 1.0).abs() < 1e-6);
        assert!((engine.walk_command().vy - 0.6).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.0).abs() < 1e-6);

        // 2. Setting robot-wide speed_scale = 0.50 immediately scales active walk_cmd AND YunZhuo & delegated remote sticks!
        assert!((engine.set_speed_scale(0.50) - 0.50).abs() < 1e-6);
        assert!((engine.walk_command().vx - 0.50).abs() < 1e-6);
        assert!((engine.walk_command().vy - 0.30).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 0.50).abs() < 1e-6);

        now_us += 20_000;
        let s2 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s2.pad, now_us, true);
        assert!((engine.walk_command().vx - 0.50).abs() < 1e-6);
        assert!((engine.walk_command().vy - 0.30).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 0.50).abs() < 1e-6);
        let remote_snap = engine.remote_stick_snapshot(now_us);
        assert!((remote_snap.vx_mps - 0.50).abs() < 1e-6);
        assert!((remote_snap.vy_mps - 0.30).abs() < 1e-6);
        assert!((remote_snap.yaw_rps - 0.50).abs() < 1e-6);

        // 3. Direct gRPC / external Walk command is ALSO clamped to 50% of Normal (0.50, 0.30, 0.50).
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 3.5,
                vy: -2.0,
                yaw: 2.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 0.50).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.30).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 0.50).abs() < 1e-6);

        // 4. Switching to High @ 50% gives exactly 50% of High limits: (1.90, 0.50, 0.85).
        engine.set_speed_mode(super::SpeedMode::High);
        let snap_high_50 = engine.speed_limit_snapshot();
        assert!((snap_high_50.effective_vx_max - 1.90).abs() < 1e-6);
        assert!((snap_high_50.effective_vy_max - 0.50).abs() < 1e-6);
        assert!((snap_high_50.effective_yaw_max - 0.85).abs() < 1e-6);
        now_us += 20_000;
        let s3 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s3.pad, now_us, true);
        assert!((engine.walk_command().vx - 1.90).abs() < 1e-6);
        assert!((engine.walk_command().vy - 0.50).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 0.85).abs() < 1e-6);

        // 5. Out-of-range / NaN speed_scale sanitization.
        assert!((engine.set_speed_scale(0.01) - 0.10).abs() < 1e-6);
        assert!((engine.set_speed_scale(2.5) - 1.00).abs() < 1e-6);
        assert!((engine.set_speed_scale(f64::NAN) - 1.00).abs() < 1e-6);
    }

    #[test]
    fn all_elbow_fast_flip_high_stand_gains_smooth_walk_entry_and_bwd_guards() {
        use crate::stance_transition::{is_all_elbow_pose, E_POSE, X_POSE};
        let pkg_dir = repo_root().join("models/packages");
        let flat = LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();
        let elbow =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_elbow_v0_6_5")).unwrap();

        // 1. Verify thunder_elbow_v0_6_5 manifest carries conservative elevated stand gains (240/260, 9.5/10),
        //    +-5.55 rear calf limits, and asymmetric Normal [-1.0, 1.0] / High [-1.4, 2.2] velocity limits.
        let m = elbow.graph.manifest();
        assert!((m.gains.stand_kp[0] - 240.0).abs() < 1e-6);
        assert!((m.gains.stand_kp[8] - 260.0).abs() < 1e-6);
        assert!((m.gains.stand_kd[8] - 10.0).abs() < 1e-6);
        assert!((m.gains.stand_kd[12] - 5.0).abs() < 1e-6);
        assert!((m.action_decode.lower_limits[8] - (-5.55)).abs() < 1e-6);
        assert!((m.action_decode.upper_limits[11] - 5.55).abs() < 1e-6);
        assert!((m.command_limits.vx_max - 1.0).abs() < 1e-6);
        assert!((m.command_limits.effective_vx_reverse_max(false) - 1.0).abs() < 1e-6);
        assert!((m.command_limits.effective_limits(true).0 - 2.2).abs() < 1e-6);
        assert!((m.command_limits.effective_vx_reverse_max(true) - 1.4).abs() < 1e-6);

        let mut engine = BrainEngine::new(
            Box::new(doso_hal::SimHal::new(false)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat, Some("flat")).unwrap();
        engine.register_policy(elbow, Some("elbow")).unwrap();
        engine.switch_profile("flat").unwrap();

        let pose_proprio = |t_us: u64, q12: &[f64; 12]| {
            let mut p = standing_proprio(t_us, 54.0, 30.0);
            for (i, &q) in q12.iter().enumerate() {
                p.joints[i].q = q;
            }
            p
        };

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16([
            X_POSE[0], X_POSE[1], X_POSE[2], X_POSE[3], X_POSE[4], X_POSE[5], X_POSE[6], X_POSE[7],
            X_POSE[8], X_POSE[9], X_POSE[10], X_POSE[11], 0.0, 0.0, 0.0, 0.0,
        ]);

        // 2. Fast X -> Elbow StanceFlip completes in ~1.32s (~264 ticks @ 200Hz), holding stand_kp=260
        //    and gravity-compensated RR_calf (slightly > -4.44 so zero rear sag).
        engine.switch_profile("elbow").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        let mut ticks_200hz = 0usize;
        for _ in 0..400 {
            now_us += 5_000;
            ticks_200hz += 1;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(
            ticks_200hz <= 300,
            "fast X->Elbow flip must finish <= 1.5s (300 ticks @ 200Hz), took {ticks_200hz}"
        );
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));
        assert!(
            engine.last_commanded_pose.0[8] > E_POSE[8] + 0.03,
            "Standing All-Elbow RR_calf must include positive gravity FF above -4.44 (got {})",
            engine.last_commanded_pose.0[8]
        );
        // Step one Standing tick so last_commanded_kp latches stand_kp=260.
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &E_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!((engine.last_commanded_kp.0[8] - 260.0).abs() < 1e-6);
        assert!((engine.last_commanded_kd.0[8] - 10.0).abs() < 1e-6);

        // 3. Asymmetric backward clamp under Normal (-1.0) and High (-1.4) + smooth kp ramp on Walk entry!
        engine.set_speed_mode(super::SpeedMode::Normal);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -3.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - (-1.0)).abs() < 1e-6);

        let mut kp_trace = Vec::new();
        for _ in 0..7 {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &E_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            kp_trace.push(engine.last_commanded_kp.0[8]);
        }
        assert!(
            (kp_trace[0] - 260.0).abs() < 1e-6,
            "walk entry frame 0 must hold stand_kp=260 without step drop, got {:?}",
            kp_trace
        );
        assert!(
            kp_trace[2] > 120.0 && kp_trace[2] < 245.0,
            "walk entry frame 2 must smoothly ramp kp, got {:?}",
            kp_trace
        );
        assert!(
            (kp_trace[5] - 90.0).abs() < 1e-6,
            "walk entry frame >=5 must settle at infer_kp=90, got {:?}",
            kp_trace
        );

        // 4. All-Elbow backward braking (-1.0 -> 0.0) decelerates softly at 2.0 m/s^2 (0.04 m/s per 20ms tick).
        for _ in 0..15 {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &E_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx - (-1.0)).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &E_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(
            (engine.ramped_walk_cmd.vx - (-0.96)).abs() < 1e-6,
            "All-Elbow backward brake must ramp at 2.0 m/s^2 (-1.0 -> -0.96), got {}",
            engine.ramped_walk_cmd.vx
        );

        // 5. High speed mode caps backward strictly at -1.4 m/s and forward at +2.2 m/s,
        //    and respects robot-wide speed_scale=0.50 -> [-0.7, +1.1].
        engine.set_speed_mode(super::SpeedMode::High);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -3.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - (-1.4)).abs() < 1e-6);
        engine.set_speed_scale(0.50);
        assert!((engine.walk_command().vx - (-0.7)).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 3.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 1.1).abs() < 1e-6);
    }

    #[test]
    fn rl_posture_multi_clip_handles_direct_elbow_sit_stand_wheelbase_and_200hz_wheel_lock() {
        use crate::stance_transition::{is_all_elbow_pose, E_POSE, X_POSE, X_SIT_POSE};

        const E_SIT_POSE: [f64; 12] = [
            0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.88, -6.19, 0.0, -2.88, 6.19,
        ];
        // Standing X pose at W_SIT=0.629m (exact terminal pose of 01_sit_to_x.npz)
        const X_NARROW_POSE: [f64; 12] = [
            0.0, -0.9215, 2.1438, 0.0, 0.9215, -2.1438, 0.0, 0.9215, -2.1438, 0.0, -0.9215, 2.1438,
        ];

        fn leg12_to_mj16(q12: &[f64; 12]) -> [f64; 16] {
            [
                q12[0], q12[1], q12[2], 0.0, q12[3], q12[4], q12[5], 0.0, q12[6], q12[7], q12[8],
                0.0, q12[9], q12[10], q12[11], 0.0,
            ]
        }

        fn clip_yaml(
            name: &str,
            start: &[f64; 12],
            end: &[f64; 12],
            steps: usize,
            is_sit: bool,
            is_elbow: bool,
        ) -> String {
            let s = leg12_to_mj16(start);
            let e = leg12_to_mj16(end);
            let mut pos_lines = String::new();
            let mut vel_lines = String::new();
            for k in 0..steps {
                let u = k as f64 / (steps - 1).max(1) as f64;
                let frame: Vec<String> = (0..16)
                    .map(|i| format!("{:.4}", s[i] + u * (e[i] - s[i])))
                    .collect();
                pos_lines.push_str(&format!("          - [{}]\n", frame.join(", ")));
                vel_lines.push_str(
                    "          - [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]\n",
                );
            }
            format!(
                "      {name}:\n        total_policy_steps: {steps}\n        blend_steps: 5\n        target_is_sit: {is_sit}\n        target_is_elbow: {is_elbow}\n        ref_joint_pos:\n{pos_lines}        ref_joint_vel:\n{vel_lines}"
            )
        }

        let clips_yaml = [
            clip_yaml("01_sit_to_x", &X_SIT_POSE, &X_NARROW_POSE, 10, false, false),
            clip_yaml("02a_x_to_sit_wx", &X_POSE, &X_SIT_POSE, 10, true, false),
            clip_yaml("02b_x_to_sit_wsit", &X_NARROW_POSE, &X_SIT_POSE, 10, true, false),
            clip_yaml("03_x_to_elbow_wx", &X_POSE, &E_POSE, 10, false, true),
            clip_yaml("04_x_to_elbow_wsit", &X_NARROW_POSE, &E_POSE, 10, false, true),
            clip_yaml("05_elbow_to_x_wx", &E_POSE, &X_POSE, 10, false, false),
            clip_yaml("06_elbow_to_x_we", &E_POSE, &X_NARROW_POSE, 10, false, false),
            clip_yaml("07_elbow_to_sit", &E_POSE, &E_SIT_POSE, 10, true, true),
            clip_yaml("08_sit_to_elbow", &E_SIT_POSE, &E_POSE, 10, false, true),
        ]
        .join("");

        let posture_yaml = format!(
            r#"
schema_version: 2
name: thunder_posture_mock_v1
description: mock 9-clip posture RL policy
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
model:
  file: mock.onnx
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gyro_gravity
      - source: gyro_rad_s
        scale: 1.0
      - source: joint_pos_rel
        subset: all16
        scale: 1.0
      - source: joint_vel
        scale_per_group: [1.0, 1.0, 1.0, 1.0]
      - last_action
    tail_obs:
      - motion_goal_window
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.4, 0.8, 1.0, 1.0]
  lower_limits: [-0.39, -2.95, 0.0, -0.39, 0.0, -3.12, -0.39, 0.0, -6.22, -0.39, -2.95, 0.0, -6.0, -6.0, -6.0, -6.0]
  upper_limits: [0.39, 0.0, 3.12, 0.39, 2.95, 0.0, 0.39, 2.95, 0.0, 0.39, 0.0, 6.22, 6.0, 6.0, 6.0, 6.0]
  max_abs_raw_guard: 25.0
gains:
  kp:
    hip: 120.0
    thigh: 120.0
    calf: 120.0
  kd:
    hip: 8.0
    thigh: 8.0
    calf: 8.0
    wheel: 4.0
capabilities:
  posture_transitions:
    num_goal_frames: 10
    goal_frame_stride: 5
    wheel_virtual_kp: 35.0
    clips:
{clips_yaml}"#
        );

        let posture_pkg = LoadedPolicyPackage::load_and_verify(
            &posture_yaml,
            b"mock-posture",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        // Auto-binds "posture" slot when slot == None and cannot be switched as locomotion
        engine.register_policy(posture_pkg, None).unwrap();
        assert_eq!(
            engine.posture_policy_name().as_deref(),
            Some("thunder_posture_mock_v1")
        );
        assert!(engine.switch_profile("posture").is_err());

        // 1. Adaptive wheelbase selection check
        assert_eq!(BrainEngine::select_rl_x_to_sit_clip(&X_POSE), "02a_x_to_sit_wx");
        assert_eq!(
            BrainEngine::select_rl_x_to_sit_clip(&X_NARROW_POSE),
            "02b_x_to_sit_wsit"
        );
        assert_eq!(
            BrainEngine::select_rl_x_to_elbow_clip(&X_POSE),
            "03_x_to_elbow_wx"
        );
        assert_eq!(
            BrainEngine::select_rl_x_to_elbow_clip(&X_NARROW_POSE),
            "04_x_to_elbow_wsit"
        );
        assert_eq!(
            BrainEngine::select_rl_elbow_to_x_clip(&E_POSE),
            "06_elbow_to_x_we"
        );

        // 2. Grounded in E_SIT (after HAL boot circle unwrap) + active elbow -> direct 08_sit_to_elbow!
        engine.switch_profile("elbow").unwrap();
        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &E_SIT_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        assert!(engine.is_rl_posture_active());
        assert_eq!(
            engine.status_snapshot(now_us).gesture_name,
            "08_sit_to_elbow"
        );

        // Step with slight simulated wheel drift (+0.5 rad/s on FR wheel) to verify 200Hz virtual-kp opposes it with kp==0
        let mut saw_opposing_wheel_vel = false;
        for _ in 0..200 {
            now_us += 5_000;
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            let mut p = pose_proprio(now_us, &E_POSE);
            p.joints[12].dq = 0.5;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_50);
            assert!(engine.safety.latched_fault().is_none());
            if let Some((cmd, _)) = engine.last_active_mit {
                assert_eq!(cmd.0[12].kp, 0.0, "RS02 wheels must ALWAYS keep kp == 0.0");
                if cmd.0[12].dq < -0.05 {
                    saw_opposing_wheel_vel = true;
                }
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(
            saw_opposing_wheel_vel,
            "200Hz wheel_virtual_kp loop must actively oppose wheel drift"
        );
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // 3. Standing in All-Elbow -> sit_down() directly runs 07_elbow_to_sit (zero X-flip!) -> Grounded(E_SIT)
        engine.sit_down().unwrap();
        assert_eq!(
            engine.status_snapshot(now_us).gesture_name,
            "07_elbow_to_sit"
        );
        for _ in 0..200 {
            now_us += 5_000;
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &E_SIT_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        let hold = engine.grounded_hold_pose.expect("parked at E_SIT");
        assert!(
            (hold.0[8] - (-6.19)).abs() < 1e-3 && (hold.0[11] - 6.19).abs() < 1e-3,
            "Direct All-Elbow sit must park cleanly at E_SIT (±6.19), got RR={}, RL={}",
            hold.0[8],
            hold.0[11]
        );

        // 4. Grounded at X_SIT with elbow active -> chains 01_sit_to_x -> 04_x_to_elbow_wsit!
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_SIT_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.stand_up().unwrap();
        assert_eq!(engine.status_snapshot(now_us).gesture_name, "01_sit_to_x");
        let mut saw_chained_x2e = false;
        for _ in 0..400 {
            now_us += 5_000;
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &X_NARROW_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "04_x_to_elbow_wsit" {
                saw_chained_x2e = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(
            saw_chained_x2e,
            "X_SIT -> elbow stand_up must seamlessly chain 01_sit_to_x -> 04_x_to_elbow_wsit"
        );
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));
    }

    #[test]
    fn standing_eco_hold_engages_sagittal_ff_and_wakes_instantly_on_disturbance() {
        use super::types::STANDING_ECO_KP_MIN_ELBOW;
        use crate::stance_transition::{leg12_to_joint16, E_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        engine.switch_profile("elbow").unwrap();

        let mut now_us = 1_000_000u64;
        let mut settled = pose_proprio(now_us, &E_POSE);
        settled.joints[0].q = E_POSE[0] + 0.02; // slight hip lateral settle
        engine.step_with_inputs(settled, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = leg12_to_joint16(&E_POSE);

        let (stand_kp, _) = engine.active_stand_gains();
        assert!(stand_kp.0[8] >= 199.0, "stand_kp calf expected >= 200");

        // First 24 ticks (0.48s) remain at full stand_kp with zero jump.
        for _ in 0..24 {
            now_us += 20_000;
            settled.monotonic_us = now_us;
            settled.imu.timestamp_us = now_us;
            for j in &mut settled.joints {
                j.last_seen_us = now_us;
            }
            engine.step_with_inputs(settled, doso_core::RemotePadState::default(), now_us, true);
            assert!(
                (engine.last_commanded_kp.0[8] - stand_kp.0[8]).abs() < 1e-6,
                "Must stay at full stand_kp before idle delay expires"
            );
        }

        // After 45 more stationary ticks (total 1.38s), eco-hold is fully engaged:
        // softened leg Kp, positive sagittal gravity FF on rear calf, relaxed hip, zero wheel Kp.
        for _ in 0..45 {
            now_us += 20_000;
            settled.monotonic_us = now_us;
            settled.imu.timestamp_us = now_us;
            for j in &mut settled.joints {
                j.last_seen_us = now_us;
            }
            engine.step_with_inputs(settled, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(
            engine.last_commanded_kp.0[8] < stand_kp.0[8] * 0.80,
            "Eco-hold must soften calf Kp (got {} vs stand {})",
            engine.last_commanded_kp.0[8],
            stand_kp.0[8]
        );
        assert!(
            engine.last_commanded_kp.0[8] >= STANDING_ECO_KP_MIN_ELBOW - 1e-6,
            "Eco-hold calf Kp must stay >= floor (got {})",
            engine.last_commanded_kp.0[8]
        );
        assert!(
            engine.last_commanded_pose.0[8] > E_POSE[8] + 0.10,
            "Eco-hold must apply positive sagittal gravity FF to All-Elbow RR calf (got {} vs nominal {})",
            engine.last_commanded_pose.0[8],
            E_POSE[8]
        );
        assert!(
            (engine.last_commanded_pose.0[0] - (E_POSE[0] + 0.02)).abs() < 1e-3,
            "Eco-hold must relax hip toward settled tire footprint without lateral-squeeze FF (got {})",
            engine.last_commanded_pose.0[0]
        );

        // 1-tick push disturbance immediately wakes full stand_kp!
        now_us += 20_000;
        let mut pushed = settled;
        pushed.monotonic_us = now_us;
        pushed.imu.timestamp_us = now_us;
        for j in &mut pushed.joints {
            j.last_seen_us = now_us;
        }
        pushed.imu.gyro_rad_s = [0.0, 0.55, 0.0];
        engine.step_with_inputs(pushed, doso_core::RemotePadState::default(), now_us, true);
        assert!(
            (engine.last_commanded_kp.0[8] - stand_kp.0[8]).abs() < 1e-6,
            "Push disturbance must restore full stand_kp in 1 tick (got {})",
            engine.last_commanded_kp.0[8]
        );
    }

    #[test]
    fn grounded_idle_unloads_to_low_kp_and_stands_up_smoothly() {
        use super::types::{GROUNDED_IDLE_LEG_KD, GROUNDED_IDLE_LEG_KP, GROUNDED_IDLE_WHEEL_KD};
        use crate::stance_transition::{X_POSE, X_SIT_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        let mut rest = pose_proprio(now_us, &X_SIT_POSE);
        engine.step_with_inputs(rest, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();

        // Latch Grounded hold at [0; 12] on tick 1.
        now_us += 20_000;
        rest.monotonic_us = now_us;
        rest.imu.timestamp_us = now_us;
        for j in &mut rest.joints {
            j.last_seen_us = now_us;
        }
        engine.step_with_inputs(rest, doso_core::RemotePadState::default(), now_us, true);
        let (stand_kp, _) = engine.active_stand_gains();
        assert!((engine.last_commanded_kp.0[0] - stand_kp.0[0]).abs() < 1e-6);

        // Simulate slight uneven floor sag (+0.03 rad on thighs) while stationary.
        rest.joints[1].q = 0.03;
        rest.joints[4].q = -0.03;
        for _ in 0..60 {
            now_us += 20_000;
            rest.monotonic_us = now_us;
            rest.imu.timestamp_us = now_us;
            for j in &mut rest.joints {
                j.last_seen_us = now_us;
            }
            engine.step_with_inputs(rest, doso_core::RemotePadState::default(), now_us, true);
        }

        assert!(
            (engine.last_commanded_kp.0[1] - GROUNDED_IDLE_LEG_KP).abs() < 1e-6,
            "Grounded idle must unload leg Kp to 15.0 (got {})",
            engine.last_commanded_kp.0[1]
        );
        assert!(
            (engine.last_commanded_kd.0[1] - GROUNDED_IDLE_LEG_KD).abs() < 1e-6,
            "Grounded idle must unload leg Kd to 3.0 (got {})",
            engine.last_commanded_kd.0[1]
        );
        assert!(
            (engine.last_commanded_kd.0[WHEEL_START_INDEX] - GROUNDED_IDLE_WHEEL_KD).abs() < 1e-6,
            "Grounded idle must set wheel Kd to 2.0 (got {})",
            engine.last_commanded_kd.0[WHEEL_START_INDEX]
        );
        assert!(
            (engine.last_commanded_pose.0[1] - 0.03).abs() < 1e-6,
            "Grounded idle must track settled floor pose to eliminate fighting torque"
        );
        assert!(
            engine.grounded_hold_pose.expect("hold preserved").0[1].abs() < 1e-6,
            "Latched grounded_hold_pose anchor must remain unchanged"
        );

        // StandUp from unloaded Grounded must succeed immediately and ramp smoothly from kp=15!
        engine.stand_up().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        now_us += 20_000;
        rest.monotonic_us = now_us;
        rest.imu.timestamp_us = now_us;
        for j in &mut rest.joints {
            j.last_seen_us = now_us;
        }
        engine.step_with_inputs(rest, doso_core::RemotePadState::default(), now_us, true);
        assert!(
            engine.last_commanded_kp.0[1] < 40.0,
            "StandUp from unloaded Grounded must ramp smoothly from low idle Kp (got {})",
            engine.last_commanded_kp.0[1]
        );
    }

    #[test]
    fn full_rl_standing_and_walking_zero_idle_use_eco_stand_clips_with_1_tick_walk_wake() {
        use super::types::{RL_STANDING_HOLD_FRAME, WALKING_ECO_IDLE_TICKS};
        use crate::stance_transition::{X_POSE, X_SIT_POSE};
        use doso_core::WalkCommand;
        use doso_policy::LoadedPolicyPackage;

        let x_pol = "[-0.12, -0.93, 1.96, 0.0, 0.12, 0.93, -1.96, 0.0, 0.12, 0.93, -1.96, 0.0, -0.12, -0.93, 1.96, 0.0]";
        let e_pol = "[-0.12, -0.89, 1.76, 0.0, 0.12, 0.89, -1.76, 0.0, 0.12, 1.92, -4.44, 0.0, -0.12, -1.92, 4.44, 0.0]";
        let zeros = "[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]";
        let make_frames = |row: &str, n: usize| -> String {
            (0..n)
                .map(|_| format!("          - {row}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let x10 = make_frames(x_pol, 10);
        let z10 = make_frames(zeros, 10);
        let x40 = make_frames(x_pol, 40);
        let e40 = make_frames(e_pol, 40);
        let z40 = make_frames(zeros, 40);
        let posture_yaml = format!(
            r#"schema_version: 2
name: thunder_posture_mock_11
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
model:
  file: mock.onnx
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gyro_gravity
      - source: gyro_rad_s
        scale: 1.0
      - source: joint_pos_rel
        subset: all16
        scale: 1.0
      - source: joint_vel
        scale_per_group: [1.0, 1.0, 1.0, 1.0]
      - last_action
    tail_obs:
      - motion_goal_window
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.4, 0.8, 1.0, 1.0]
  lower_limits: [-0.39, -2.95, 0.0, -0.39, 0.0, -3.12, -0.39, 0.0, -6.22, -0.39, -2.95, 0.0, -6.0, -6.0, -6.0, -6.0]
  upper_limits: [0.39, 0.0, 3.12, 0.39, 2.95, 0.0, 0.39, 2.95, 0.0, 0.39, 0.0, 6.22, 6.0, 6.0, 6.0, 6.0]
  max_abs_raw_guard: 25.0
gains:
  kp:
    hip: 120.0
    thigh: 120.0
    calf: 120.0
  kd:
    hip: 8.0
    thigh: 8.0
    calf: 8.0
    wheel: 4.0
capabilities:
  posture_transitions:
    num_goal_frames: 10
    goal_frame_stride: 5
    wheel_virtual_kp: 35.0
    clips:
      01_sit_to_x:
        total_policy_steps: 10
        blend_steps: 5
        target_is_sit: false
        target_is_elbow: false
        ref_joint_pos:
{x10}
        ref_joint_vel:
{z10}
      09_stand_x_eco:
        total_policy_steps: 40
        blend_steps: 5
        target_is_sit: false
        target_is_elbow: false
        ref_joint_pos:
{x40}
        ref_joint_vel:
{z40}
      10_stand_elbow_eco:
        total_policy_steps: 40
        blend_steps: 5
        target_is_sit: false
        target_is_elbow: true
        ref_joint_pos:
{e40}
        ref_joint_vel:
{z40}
"#
        );

        let posture_pkg = LoadedPolicyPackage::load_and_verify(
            &posture_yaml,
            b"mock-posture-11",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine.register_policy(posture_pkg, None).unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        let p_sit = pose_proprio(now_us, &X_SIT_POSE);
        engine.step_with_inputs(p_sit, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();

        // 1. StandUp runs 01_sit_to_x -> hands STRAIGHT into continuous RL eco-standing (zero PD hop)!
        engine.stand_up().unwrap();
        assert_eq!(engine.status_snapshot(now_us).gesture_name, "01_sit_to_x");
        for _ in 0..80 {
            now_us += 5_000;
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &X_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(
            engine.is_rl_standing_active(),
            "Standing must immediately run continuous RL eco-standing (09_stand_x_eco)"
        );

        // Run 40 more 50Hz ticks -> step pins cleanly at RL_STANDING_HOLD_FRAME (25) with wheel kp == 0!
        for _ in 0..40 {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &X_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.is_rl_standing_active());
        assert_eq!(
            engine.rl_standing.as_ref().unwrap().step,
            RL_STANDING_HOLD_FRAME
        );
        assert!((engine.last_commanded_kp.0[0] - 120.0).abs() < 1e-6);
        assert_eq!(engine.last_commanded_kp.0[WHEEL_START_INDEX], 0.0);

        // 2. StartWalk wakes Walking immediately (clears rl_standing on tick 1).
        engine
            .set_walk_velocity(WalkCommand {
                vx: 0.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(!engine.is_rl_standing_active());

        // 3. Release stick to (0,0,0): after ramped_walk_cmd zeroes + WALKING_ECO_IDLE_TICKS (1.5s),
        //    Walking auto-delegates to RL eco-standing without changing FSM state!
        engine.set_walk_velocity(WalkCommand::default()).unwrap();
        for _ in 0..(WALKING_ECO_IDLE_TICKS + 40) {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &X_POSE),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(
            engine.is_rl_standing_active(),
            "Walking at (0,0,0) stationary for 1.5s must auto-engage RL eco-standing"
        );

        // 4. Touch stick -> wakes locomotion RL in 1 tick!
        engine
            .set_walk_velocity(WalkCommand {
                vx: 0.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(
            !engine.is_rl_standing_active(),
            "Any non-zero walk command must wake locomotion RL in 1 tick"
        );
    }

    #[test]
    fn recovery_one_tap_enters_from_grounded_enabled_or_fallen_grpc_and_refuses_upright_or_yunzhuo() {
        use crate::stance_transition::{X_POSE, X_SIT_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        let rec_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_recovery_v0_0_13"),
        )
        .unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();

        let mut now_us = 1_000_000u64;
        let sit_proprio = pose_proprio(now_us, &X_SIT_POSE);
        engine.step_with_inputs(sit_proprio, doso_core::RemotePadState::default(), now_us, true);

        // 1. Grounded + motors enabled + App gRPC lease -> one-tap recovery is available & auto-cleans.
        engine.enable_motors().unwrap();
        engine.arbiter.acquire_grpc("app-user", now_us).unwrap();
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.arbiter.owner(), doso_core::ControlOwner::Grpc);
        assert_eq!(engine.recovery_status().availability, 2);

        let token = engine.recovery_enter("op-grounded-enabled", now_us).unwrap();
        assert_eq!(engine.arbiter.owner(), doso_core::ControlOwner::None);
        assert!(!engine.safety.motor_output_enabled());
        engine.recovery_exit(&token).unwrap();

        // 2. Upright Standing refuses recovery_enter.
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        assert_eq!(engine.recovery_status().availability, 1);
        assert!(engine.recovery_enter("op-upright", now_us).is_err());

        // 3. Fallen while Standing + App gRPC lease -> available & one-tap enter succeeds.
        engine.arbiter.acquire_grpc("app-user", now_us).unwrap();
        now_us += 20_000;
        let mut fallen = pose_proprio(now_us, &X_POSE);
        fallen.imu.projected_gravity = [0.0, 0.95, -0.30]; // upright_cos = 0.30 < 0.65
        engine.step_with_inputs(fallen, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.recovery_status().availability, 2);
        let token2 = engine.recovery_enter("op-fallen", now_us).unwrap();
        assert_eq!(engine.arbiter.owner(), doso_core::ControlOwner::None);
        assert!(!engine.safety.motor_output_enabled());
        engine.recovery_exit(&token2).unwrap();

        // 4. Yunzhuo remote owner still blocks recovery_enter even when Grounded/fallen.
        now_us += 20_000;
        let mut fallen_yz = pose_proprio(now_us, &X_SIT_POSE);
        fallen_yz.imu.projected_gravity = [0.0, 0.95, -0.30];
        engine.step_with_inputs(fallen_yz, doso_core::RemotePadState::default(), now_us, true);
        engine.arbiter.preempt_yunzhuo(now_us);
        assert_eq!(engine.recovery_status().availability, 1);
        assert!(engine.recovery_enter("op-yunzhuo", now_us).is_err());
    }

    #[test]
    fn all_16_motors_simultaneous_overvoltage_waves_and_silent_drops_recover_online() {
        use std::sync::{
            atomic::{AtomicU16, Ordering},
            Arc, Mutex,
        };

        use doso_core::{WalkCommand, ROBSTRIDE_FAULT_OVERVOLTAGE};
        use doso_hal::HalBackend;
        use doso_safety::COMPRESSED_OVERVOLTAGE_BIT;

        struct SocketCan16OvHal {
            inner: BenchNullHal,
            ov_joints: Arc<Mutex<Vec<usize>>>,
            silent_joints: Arc<Mutex<Vec<usize>>>,
            active_mask: Arc<AtomicU16>,
            failed_mask: Arc<AtomicU16>,
        }
        impl HalBackend for SocketCan16OvHal {
            fn name(&self) -> &'static str {
                "socketcan-mock"
            }
            fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
                self.inner.sample_proprio(now_us)
            }
            fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
                self.inner.sample_remote(now_us)
            }
            fn set_tx_enabled(&mut self, enabled: bool) {
                self.inner.set_tx_enabled(enabled);
            }
            fn tx_enabled(&self) -> bool {
                self.inner.tx_enabled()
            }
            fn enable_motors(&mut self) -> anyhow::Result<()> {
                self.inner.enable_motors()
            }
            fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
                self.inner.send_mit_verified(cmd)
            }
            fn recover_overvoltage_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.ov_joints.lock().unwrap().push(flat_idx);
                self.active_mask
                    .fetch_or(1u16 << flat_idx, Ordering::AcqRel);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn recover_silent_disable_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.silent_joints.lock().unwrap().push(flat_idx);
                self.active_mask
                    .fetch_or(1u16 << flat_idx, Ordering::AcqRel);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn ov_recovery_active_mask(&self) -> u16 {
                self.active_mask.load(Ordering::Acquire)
            }
            fn take_ov_recovery_failed_mask(&mut self) -> u16 {
                self.failed_mask.swap(0, Ordering::AcqRel)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        let ov_joints = Arc::new(Mutex::new(Vec::new()));
        let silent_joints = Arc::new(Mutex::new(Vec::new()));
        let active_mask = Arc::new(AtomicU16::new(0));
        let failed_mask = Arc::new(AtomicU16::new(0));
        let mut engine = BrainEngine::new(
            Box::new(SocketCan16OvHal {
                inner: BenchNullHal::new(true),
                ov_joints: ov_joints.clone(),
                silent_joints: silent_joints.clone(),
                active_mask: active_mask.clone(),
                failed_mask: failed_mask.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 10_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        engine.enable_motors_at(15_000).unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16(STANDING);
        for _ in 0..15 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 54.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.safety.past_enable_status_grace(now_us));
        engine
            .set_walk_velocity(WalkCommand {
                vx: -3.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();

        // Wave 1 (staggered like real robot): 8 joints pure OV at t, then remaining 8 + 4 repeat OV at t+5ms
        // while Vbus transiently spikes to 63.2V for 60ms (< 150ms) -> must recover all 16 without bypass/trip.
        now_us += 5_000;
        let mut p_w1_a = standing_proprio(now_us, 63.2, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_w1_a.joints[w].dq = 30.0;
        }
        for idx in 0..8 {
            p_w1_a.joints[idx].status_code = 0;
            p_w1_a.joints[idx].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
            p_w1_a.joints[idx].error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        }
        engine.step_with_inputs(p_w1_a, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.motor_output_enabled());

        now_us += 5_000;
        let mut p_w1_b = standing_proprio(now_us, 63.2, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_w1_b.joints[w].dq = 30.0;
        }
        for idx in (0..4).chain(8..NUM_JOINTS) {
            p_w1_b.joints[idx].status_code = 0;
            p_w1_b.joints[idx].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
            p_w1_b.joints[idx].error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        }
        engine.step_with_inputs(p_w1_b, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(active_mask.load(Ordering::Acquire), 0xffff);
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);

        for _ in 0..10 {
            now_us += 5_000;
            let mut p_hold = standing_proprio(now_us, 63.2, 30.0);
            for j in &mut p_hold.joints {
                j.status_code = 0;
            }
            engine.step_with_inputs(p_hold, doso_core::RemotePadState::default(), now_us, false);
            assert!(engine.safety.motor_output_enabled());
            assert_eq!(engine.safety.latched_fault(), None);
            assert_eq!(engine.fsm, FsmState::Walking);
        }

        // Vbus decays to 54.0V while active_mask is still non-zero -> high_vbus_since_us resets cleanly.
        now_us += 5_000;
        let mut p_drop = standing_proprio(now_us, 54.0, 30.0);
        for j in &mut p_drop.joints {
            j.status_code = 0;
        }
        engine.step_with_inputs(p_drop, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(engine.ov_recovery.high_vbus_since_us, 0);

        active_mask.store(0, Ordering::Release);
        now_us += 5_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(engine.fsm, FsmState::Walking);

        // Wave 2 (1s later): all 16 motors pure OV in a single tick -> global budget is NOT exhausted.
        now_us += 1_000_000;
        ov_joints.lock().unwrap().clear();
        let mut p_w2 = standing_proprio(now_us, 54.0, 30.0);
        for j in &mut p_w2.joints {
            j.status_code = 0;
            j.fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
            j.error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        }
        engine.step_with_inputs(p_w2, doso_core::RemotePadState::default(), now_us, true);
        let mut w2_joints = ov_joints.lock().unwrap().clone();
        w2_joints.sort_unstable();
        assert_eq!(w2_joints, (0..NUM_JOINTS).collect::<Vec<_>>());
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(engine.fsm, FsmState::Walking);

        active_mask.store(0, Ordering::Release);
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );

        // Simultaneous 16-motor silent status_code=0 drop recovers online across 2 debounce ticks.
        silent_joints.lock().unwrap().clear();
        for _ in 0..2 {
            now_us += 5_000;
            let mut p_sil = standing_proprio(now_us, 54.0, 30.0);
            for j in &mut p_sil.joints {
                j.status_code = 0;
            }
            engine.step_with_inputs(p_sil, doso_core::RemotePadState::default(), now_us, false);
        }
        let mut s_joints = silent_joints.lock().unwrap().clone();
        s_joints.sort_unstable();
        assert_eq!(s_joints, (0..NUM_JOINTS).collect::<Vec<_>>());
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);

        active_mask.store(0, Ordering::Release);
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );

        // Sustained >= 62.5V (> 150ms) MUST abort online recovery and trigger SafetyGate.
        for _ in 0..34 {
            now_us += 5_000;
            let mut p_sustained = standing_proprio(now_us, 63.5, 30.0);
            p_sustained.joints[0].status_code = 0;
            p_sustained.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
            p_sustained.joints[0].error_bits = COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(
                p_sustained,
                doso_core::RemotePadState::default(),
                now_us,
                false,
            );
            if engine.safety.latched_fault().is_some() {
                break;
            }
        }
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp),
            "sustained Vbus >= 62.5V past 150ms must bypass online OV clear and trip SafetyGate"
        );
    }

    #[test]
    fn stairs_normal_mode_hard_caps_legacy_policy_and_preserves_high_mode() {
        use super::SpeedMode;
        use doso_core::WalkCommand;

        let mut engine = standing_engine("thunder_stairs_v0_0_13");
        // Verify packaged thunder_stairs_v0_0_13 dual-speed limits directly.
        let snap = engine.speed_limit_snapshot();
        assert!((snap.normal_vx_max - 1.0).abs() < 1e-6);
        assert!((snap.high_vx_max - 3.8).abs() < 1e-6);
        assert!((snap.effective_vx_max - 1.0).abs() < 1e-6);

        engine.set_speed_mode(SpeedMode::Normal);
        engine
            .set_walk_velocity(WalkCommand {
                vx: 3.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!(
            (engine.walk_command().vx - 1.0).abs() < 1e-6,
            "stairs Normal forward must cap at 1.0 m/s, got {}",
            engine.walk_command().vx
        );
        engine
            .set_walk_velocity(WalkCommand {
                vx: -3.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!(
            (engine.walk_command().vx - (-0.75)).abs() < 1e-6,
            "stairs Normal reverse must cap at -0.75 m/s, got {}",
            engine.walk_command().vx
        );

        // Even if a legacy external OTA stairs policy omits high_vx_max (single-speed vx_max=3.8),
        // firmware Normal-mode hard cap still clamps forward <= 1.0 m/s and reverse <= -0.75 m/s.
        let legacy_yaml = r#"
schema_version: 2
name: thunder_stairs_legacy
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-0.41, -3.14, 0.0, -0.41, -3.14, -3.14, -0.41, -3.14, -6.28, -0.41, -3.14, 0.0, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [0.41, 3.14, 3.14, 0.41, 3.14, 0.0, 0.41, 3.14, 0.0, 0.41, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }
command_limits:
  vx_max: 3.8
  vy_max: 1.0
  yaw_max: 1.7
"#;
        let legacy_stairs = LoadedPolicyPackage::load_and_verify(
            legacy_yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.set_walk_velocity(WalkCommand::default()).unwrap();
        engine.ramped_walk_cmd = WalkCommand::default();
        engine.fsm = FsmState::Standing;
        engine
            .register_policy(legacy_stairs, Some("stairs"))
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.fsm = FsmState::Standing;
        engine.set_speed_mode(SpeedMode::Normal);
        let legacy_snap = engine.speed_limit_snapshot();
        assert!((legacy_snap.normal_vx_max - 1.0).abs() < 1e-6);
        assert!((legacy_snap.effective_vx_max - 1.0).abs() < 1e-6);
        assert!((legacy_snap.high_vx_max - 3.8).abs() < 1e-6);

        engine
            .set_walk_velocity(WalkCommand {
                vx: 3.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 1.0).abs() < 1e-6);
        engine
            .set_walk_velocity(WalkCommand {
                vx: -3.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - (-0.75)).abs() < 1e-6);

        // High speed mode preserves 3.8 m/s capability.
        engine.set_speed_mode(SpeedMode::High);
        engine
            .set_walk_velocity(WalkCommand {
                vx: 3.8,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
    }

    #[test]
    fn standing_virtual_wheel_lock_cancels_creep_without_wheel_kp() {
        use std::sync::{Arc, Mutex};

        use doso_core::{MitCmd16, WalkCommand};
        use doso_hal::HalBackend;

        struct CaptureMitHal {
            inner: BenchNullHal,
            last_cmd: Arc<Mutex<Option<MitCmd16>>>,
        }
        impl HalBackend for CaptureMitHal {
            fn name(&self) -> &'static str {
                "capture-mit"
            }
            fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
                self.inner.sample_proprio(now_us)
            }
            fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
                self.inner.sample_remote(now_us)
            }
            fn set_tx_enabled(&mut self, enabled: bool) {
                self.inner.set_tx_enabled(enabled);
            }
            fn tx_enabled(&self) -> bool {
                self.inner.tx_enabled()
            }
            fn enable_motors(&mut self) -> anyhow::Result<()> {
                self.inner.enable_motors()
            }
            fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &MitCmd16) -> anyhow::Result<()> {
                *self.last_cmd.lock().unwrap() = Some(*cmd);
                self.inner.send_mit_verified(cmd)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        let last_cmd = Arc::new(Mutex::new(None));
        let mut engine = BrainEngine::new(
            Box::new(CaptureMitHal {
                inner: BenchNullHal::new(true),
                last_cmd: last_cmd.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_stairs_v0_0_13"),
        )
        .unwrap();
        engine.register_policy(pkg, Some("stairs")).unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16(STANDING);

        // Settle stationary for 10 ticks @ 50Hz -> virtual wheel lock latches.
        for _ in 0..10 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 54.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.standing_wheel_lock_active);

        // Simulate gentle forward wheel creep (+0.20 rad/s for 5 ticks @ 50Hz):
        // restoring dq_cmd MUST oppose the creep (negative) while keeping t.kp == 0.0 (wrap-safe).
        for _ in 0..5 {
            now_us += 20_000;
            let mut p_creep = standing_proprio(now_us, 54.0, 30.0);
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p_creep.joints[w].dq = 0.20;
            }
            engine.step_with_inputs(p_creep, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(engine.safety.latched_fault().is_none());
        let cmd = last_cmd.lock().unwrap().expect("MIT command dispatched");
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            assert_eq!(cmd.0[w].kp, 0.0, "wheel kp must remain 0.0 for wrap safety");
            assert!(
                cmd.0[w].dq < -0.02,
                "virtual wheel lock must oppose +0.20 rad/s creep with negative dq_cmd, got {}",
                cmd.0[w].dq
            );
        }

        // Entering Walking immediately clears the standing wheel lock cleanly.
        engine
            .set_walk_velocity(WalkCommand {
                vx: 0.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(!engine.standing_wheel_lock_active);
    }

    fn make_mock_bodyheight_pkg(
        name: &str,
        vy_max: f64,
        dock_height_m: Option<f64>,
        with_envelope: bool,
    ) -> LoadedPolicyPackage {
        use doso_policy::AnalyticalMockBackend;
        let dock_line = dock_height_m
            .map(|d| format!("    dock_height_m: {d}\n"))
            .unwrap_or_default();
        let env_block = if with_envelope {
            r#"    velocity_envelope:
      vy_zero_end_m: 0.18
      vy_mid_m: 0.22
      vy_mid_ratio: 0.625
      vy_full_m: 0.34
      low_stance_floor_m: 0.12
      low_stance_end_m: 0.22
      low_vx_max: 2.0
      low_yaw_max: 0.9
"#
        } else {
            ""
        };
        let yaml = format!(
            r#"
schema_version: 2
name: {name}
kind: locomotion
model:
  file: "mock.onnx"
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
  sitting_pose: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
    terms:
      - source: body_height_cmd
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
gains:
  kp: [90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 90.0, 0.0, 0.0, 0.0, 0.0]
  kd: [6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 6.93, 1.0, 1.0, 1.0, 1.0]
  stand_kp: [200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 200.0, 0.0, 0.0, 0.0, 0.0]
  stand_kd: [8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 5.0, 5.0, 5.0, 5.0]
command_limits:
  vx_max: 2.5
  vy_max: {vy_max}
  yaw_max: 1.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  body_height:
    default_m: 0.46
    min_m: 0.08
    max_m: 0.52
{dock_line}    rate_mps: 0.15
    handover_frames: 10
{env_block}"#
        );
        LoadedPolicyPackage::load_and_verify(
            &yaml,
            b"mock-onnx-bytes",
            None,
            Some(Box::new(AnalyticalMockBackend::default())),
        )
        .unwrap()
    }

    #[test]
    fn policy_vy_zero_and_height_velocity_envelope_staged_caps() {
        // 1. P0-1: vy_max == 0.0 must validate cleanly (while negative vy_max still fails).
        let zero_vy_pkg = make_mock_bodyheight_pkg("bh_zero_vy", 0.0, Some(0.46), false);
        assert_eq!(zero_vy_pkg.graph.manifest().command_limits.vy_max, 0.0);
        assert_eq!(doso_hal::shape_signed_command(0.9, 0.10, 0.30, 0.0), 0.0);

        // 2. P1-5: height-staged velocity envelope clamps slammed vy=0 and tapers vx/yaw smoothly.
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(
                make_mock_bodyheight_pkg("bh_v040", 0.80, Some(0.46), true),
                Some("height"),
            )
            .unwrap();
        engine.switch_profile("height").unwrap();
        engine.enable_motors().unwrap();
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.fsm = FsmState::Standing;
        engine.height.clear_handover();

        // At 0.46 m (dock): full vx=2.5, vy=0.80, yaw=1.5 unlocked.
        let snap_hi = engine.speed_limit_snapshot();
        assert!((snap_hi.effective_vx_max - 2.5).abs() < 1e-6);
        assert!((snap_hi.effective_vy_max - 0.80).abs() < 1e-6);
        assert!((snap_hi.effective_yaw_max - 1.5).abs() < 1e-6);

        // At 0.22 m (current & est >= 0.22): vy capped to 0.50 m/s.
        engine.height.current_m = 0.22;
        engine.height.target_m = 0.22;
        let snap_22 = engine.speed_limit_snapshot();
        assert!((snap_22.effective_vy_max - 0.50).abs() < 1e-6);

        // At 0.20 m: vy capped to 0.25 m/s.
        engine.height.current_m = 0.20;
        let snap_20 = engine.speed_limit_snapshot();
        assert!((snap_20.effective_vy_max - 0.25).abs() < 1e-6);

        // At 0.18 m and 0.08 m: vy strictly 0.0; at 0.08 m vx=2.0, yaw=0.9.
        engine.height.current_m = 0.18;
        assert_eq!(engine.speed_limit_snapshot().effective_vy_max, 0.0);
        engine.height.current_m = 0.08;
        let snap_08 = engine.speed_limit_snapshot();
        assert_eq!(snap_08.effective_vy_max, 0.0);
        assert!((snap_08.effective_vx_max - 2.0).abs() < 1e-6);
        assert!((snap_08.effective_yaw_max - 0.9).abs() < 1e-6);

        // Dynamic protection while walking: start strafing at 0.46 m then drop commanded height to 0.14 m.
        engine.height.current_m = 0.46;
        engine.height.target_m = 0.46;
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.75,
                yaw: 1.4,
            })
            .unwrap();
        assert!((engine.walk_command().vy - 0.75).abs() < 1e-6);
        engine.height.current_m = 0.12;
        engine.height.target_m = 0.12;
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(
            engine.ramped_walk_cmd.vy.abs() < 0.70,
            "lowering to 0.12 m must actively ramp down lateral vy, got {}",
            engine.ramped_walk_cmd.vy
        );
    }

    #[test]
    fn fk_height_estimation_and_decoupled_dock_height_0_46_vs_0_52() {
        use crate::stance_transition::{estimate_body_height_m, X_HEIGHT, X_POSE, X_SIT_POSE};

        // 1. Exact FK estimate at canonical X_POSE matches X_HEIGHT = 0.4606 m within 5 mm.
        let h_stand = estimate_body_height_m(&X_POSE, [0.0, 0.0, -1.0]).unwrap();
        assert!(
            (h_stand - X_HEIGHT).abs() < 0.005,
            "X_POSE FK height {h_stand:.4} m must match X_HEIGHT {X_HEIGHT:.4} m"
        );
        // 2. Diagonal swing (2 legs lifted by 0.8 rad calf flex) keeps planted stance estimate.
        let mut q_trot = X_POSE;
        q_trot[2] -= 0.8; // FR lifted
        q_trot[11] -= 0.8; // RL lifted
        let h_trot = estimate_body_height_m(&q_trot, [0.0, 0.0, -1.0]).unwrap();
        assert!(
            (h_trot - h_stand).abs() < 0.005,
            "2-leg swing must not drag FK height estimate down: {h_trot:.4} vs {h_stand:.4}"
        );
        // 3. Folded sit pose reports low height (< 0.16 m).
        let h_sit = estimate_body_height_m(&X_SIT_POSE, [0.0, 0.0, -1.0]).unwrap();
        assert!(h_sit < 0.16, "X_SIT_POSE FK height should be < 0.16 m, got {h_sit:.4}");

        // 4. P1-6: dock_height_m=0.46 is decoupled from max_m=0.52.
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(
                make_mock_bodyheight_pkg("bh_v040", 0.80, Some(0.46), true),
                Some("height"),
            )
            .unwrap();
        engine.switch_profile("height").unwrap();
        let st = engine.body_height_status();
        assert!((st.dock_height_m - 0.46).abs() < 1e-6);
        assert!((st.max_height_m - 0.52).abs() < 1e-6);
        assert!(
            (st.current_height_m - 0.46).abs() < 1e-6,
            "Grounded switch to height must anchor to dock_m=0.46, not max_m=0.52"
        );

        // Standing at stretched 0.52 m and requesting SitDown must dock down to 0.46 m first.
        engine.enable_motors().unwrap();
        let now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.fsm = FsmState::Standing;
        engine.height.anchor_height(0.52);
        engine.height.clear_handover();
        engine.sit_down().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(
            (engine.height.target_m - 0.46).abs() < 1e-6,
            "SitDown from 0.52 m tiptoe must dock to 0.46 m, got {}",
            engine.height.target_m
        );
    }

    #[test]
    fn height_dock_timeout_aborts_safely_when_physically_obstructed() {
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(make_mock_locomotion_pkg("mock_flat", &stand12), Some("flat"))
            .unwrap();
        engine
            .register_policy(
                make_mock_bodyheight_pkg("bh_v040", 0.80, Some(0.46), true),
                Some("height"),
            )
            .unwrap();
        engine.switch_profile("height").unwrap();
        engine.enable_motors().unwrap();

        let crouched_proprio = |ts: u64| {
            let mut p = standing_proprio(ts, 52.0, 30.0);
            for k in 0..WHEEL_START_INDEX {
                p.joints[k].q = 0.0; // Physically pinned crouched (~0.10 m)
            }
            p
        };

        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            crouched_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.fsm = FsmState::Standing;
        engine.height.anchor_height(0.15);
        engine.height.clear_handover();

        // 1. P0-2 ProfileSwitch timeout while physically pinned crouched -> aborts back to height Standing!
        engine.switch_profile("flat").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        for _ in 0..(super::HEIGHT_DOCK_MAX_RISE_TICKS + 5) {
            now_us += 20_000;
            engine.step_with_inputs(
                crouched_proprio(now_us),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(
            engine.policies.active_name(),
            "bh_v040",
            "obstructed ProfileSwitch must abort instead of snapping to flat"
        );

        // 2. P0-2 manual SitDown timeout while physically pinned crouched -> aborts back to Standing (no upward snap!).
        engine.height.anchor_height(0.15);
        engine.sit_down().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        for _ in 0..(super::HEIGHT_DOCK_MAX_RISE_TICKS + 5) {
            now_us += 20_000;
            engine.step_with_inputs(
                crouched_proprio(now_us),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert_eq!(
            engine.fsm,
            FsmState::Standing,
            "obstructed manual SitDown must abort safely to Standing instead of snapping upward"
        );

        // 3. P0-2 pending-disable SitDown timeout while physically pinned crouched -> folds directly downward to Grounded!
        engine.height.anchor_height(0.15);
        engine.safe_sit_and_disable("obstructed_disable").unwrap();
        for _ in 0..(super::HEIGHT_DOCK_MAX_RISE_TICKS + 40) {
            now_us += 20_000;
            engine.step_with_inputs(
                crouched_proprio(now_us),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Grounded {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
    }

    #[test]
    fn sit_down_and_profile_switch_prebrake_on_spot_yaw_and_leg_swing() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(make_mock_locomotion_pkg("mock_other", &stand12), Some("other"))
            .unwrap();
        engine.fsm = FsmState::Walking;

        // Wheels stopped (0 rad/s), vx=0, vy=0, but robot is spinning in place (yaw=1.2 rad/s / gyro_z=0.9 rad/s).
        let mut p_spin = standing_proprio(40_000, 52.0, 30.0);
        p_spin.imu.gyro_rad_s[2] = 0.90;
        engine.step_with_inputs(p_spin, doso_core::RemotePadState::default(), 40_000, false);
        assert!(engine.is_walking_high_speed_for_openloop(&p_spin));
        assert!(
            engine.switch_profile("other").is_err(),
            "profile switch must refuse during spot-yaw spin"
        );

        // SitDown during spot-yaw spin MUST enter WalkBrakeThen instead of slamming open-loop!
        engine.sit_down().unwrap();
        assert!(
            matches!(
                engine.transition_task,
                Some(super::TransitionTask::WalkBrakeThen {
                    target_after: super::WalkBrakeTarget::SitDown,
                    ..
                })
            ),
            "SitDown during spot-yaw spin must enter WalkBrakeThen"
        );

        // Mid-stride leg swing alone (wheels & gyro zero, leg dq = 2.0 rad/s) must not count as settled stationary.
        let mut p_swing = standing_proprio(60_000, 52.0, 30.0);
        p_swing.joints[2].dq = 2.0;
        assert!(!BrainEngine::is_walk_settle_stationary(&p_swing));
        p_swing.joints[2].dq = 0.2;
        assert!(BrainEngine::is_walk_settle_stationary(&p_swing));
    }

    #[test]
    fn vbus_gated_locomotion_regen_guard_protects_bus_above_59_5v_preserving_leg_kp() {
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.enable_motors().unwrap();
        engine.tick_200hz(10_000);
        engine.fsm = FsmState::Walking;

        let mut raw_cmd = doso_core::MitCmd16::default();
        for (i, &q) in STANDING.iter().enumerate().take(WHEEL_START_INDEX) {
            raw_cmd.0[i] = doso_core::MitTarget::leg_pd(q, 90.0, 6.93);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            raw_cmd.0[w] = doso_core::MitTarget::wheel_vel(0.0, 5.0);
        }

        // At elevated 61.5 V with heavy wheel braking (38 rad/s -> 0), bus regen must be shed to <= 225 W
        // while all 12 leg kp gains remain 100% untouched (90.0).
        let mut p_vbus_hi = standing_proprio(30_000, 61.5, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_vbus_hi.joints[w].dq = 38.0;
        }
        let sent = engine
            .dispatch_mit_checked(&p_vbus_hi, 30_000, None, &raw_cmd)
            .unwrap();
        let (tot_w, max_w) = total_and_max_regen_w(&sent, &p_vbus_hi);
        assert!(
            tot_w <= super::WALK_REGEN_HIGH_VBUS_TOTAL_CAP_W + 5.0,
            "61.5V total regen must be capped <= 220 W, got {tot_w:.1} W"
        );
        assert!(
            max_w <= super::WALK_REGEN_HIGH_VBUS_WHEEL_CAP_W + 5.0,
            "61.5V per-wheel regen must be capped <= 80 W, got {max_w:.1} W"
        );
        for i in 0..WHEEL_START_INDEX {
            assert_eq!(
                sent.0[i].kp, 90.0,
                "leg kp must NEVER be reduced by bus regen guard"
            );
        }
    }
}
