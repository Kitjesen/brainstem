use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use brainstem_dds_bridge::{
    spawn_base_gateway_on_listener, spawn_zenoh_base_gateway, BaseGatewayConfig, BaseGatewayService,
};
use doso_brain::BrainEngine;
use doso_brainstem::brainstem_grpc::{BrainstemGrpcServer, LocalStatusGrpcServer, SharedBrain};
use doso_brainstem::hot_deploy::{
    build_hot_deploy_router, build_hot_deploy_router_with_config, HotDeployConfig,
};
use doso_brainstem::zenoh_telemetry::{proprio_triple_buffer, spawn_zenoh_telemetry_broadcaster};
use doso_brainstem::{preload_gestures, preload_packages};
use doso_core::{ImuState, JointFeedback, ProprioFrame, NUM_JOINTS};
use doso_hal::BenchNullHal;
use doso_safety::SafetyConfig;
use doso_sdk::internal::motion_board::{
    rpc::{
        self, robot_control_client::RobotControlClient, robot_control_server::RobotControlServer,
        robot_external_control_server::RobotExternalControlServer,
        robot_recovery_server::RobotRecoveryServer,
    },
    MotionBoardClient,
};
use doso_sdk::RobotClient;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn packages_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("models")
        .join("packages")
}

async fn admin_http(
    method: &str,
    addr: std::net::SocketAddr,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let b = body.unwrap_or("").as_bytes();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        b.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    if !b.is_empty() {
        stream.write_all(b).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap();
    let code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(500);
    (code, resp_body.to_string())
}

fn esc_json(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "")
        .replace('\n', "\\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_process_rust_brainstem_e2e_and_sub_second_hot_deploy() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    let pkgs = packages_root();
    preload_packages(&mut engine, &pkgs).expect("all 4 Thunder baseline packages must preload");

    let shared = Arc::new(SharedBrain::new(engine));

    // 1. Start 200Hz RT tick thread
    let stop = Arc::new(AtomicBool::new(false));
    let rt_stop = stop.clone();
    let rt_shared = shared.clone();
    let rt_join = std::thread::spawn(move || {
        while !rt_stop.load(Ordering::Relaxed) {
            {
                let mut g = rt_shared.lock_engine();
                g.tick_200hz(rt_shared.now_us());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    // 2. Start internal Brainstem gRPC server on ephemeral port
    let bs_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bs_addr = bs_listener.local_addr().unwrap();
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotExternalControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotRecoveryServer::from_arc(bs_svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(bs_listener))
            .await;
    });

    // 3. Start public `doso.v1` BaseGateway on ephemeral port
    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_cfg = BaseGatewayConfig {
        brainstem_endpoint: format!("http://127.0.0.1:{}", bs_addr.port()),
        listen_addr: "127.0.0.1:0".into(),
        robot_id: Some("THUNDER-RUST-TEST".into()),
        robot_model: "thunder".into(),
        firmware_version: "v1.0.0-rust".into(),
        shm_enabled: false,
        ..BaseGatewayConfig::default()
    };
    let (gw_tx, gw_rx) = tokio::sync::oneshot::channel::<()>();
    let (gw_addr, _gw_handle) =
        spawn_base_gateway_on_listener(BaseGatewayService::new(gw_cfg), gw_listener, gw_rx)
            .await
            .unwrap();

    // 4. Start `:5054`-equivalent Hot-Deploy HTTP API
    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router(shared.clone());
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });

    // 5. Connect real `RobotClient` and verify Gestures + BodyHeight + Recovery + Profiles!
    let client = RobotClient::connect(format!("http://{gw_addr}"))
        .await
        .expect("RobotClient handshake to single-process Rust Brainstem must succeed");

    let gestures = client.motion().list_gestures().await.unwrap();
    let gesture_names: Vec<_> = gestures.gestures.iter().map(|g| g.name.as_str()).collect();
    for expected in ["bow", "nod", "wiggle", "stretch", "dance"] {
        assert!(
            gesture_names.contains(&expected),
            "missing builtin gesture {expected}"
        );
    }

    let prof = client.motion().profile().await.unwrap();
    assert_eq!(
        prof.current, "thunder_stairs_v0_0_13",
        "unexpected default stairs profile: {}",
        prof.current
    );

    // Switch to `height` slot and verify set_body_height(0.42)
    client
        .motion()
        .switch_profile("height", None)
        .await
        .unwrap();
    let bh = client.motion().set_body_height(0.42, None).await.unwrap();
    assert!(bh.supported);
    assert!((bh.target_height_m - 0.42).abs() < 1e-6);

    // Switch back to `flat` and verify Recovery session lifecycle
    client.motion().switch_profile("flat", None).await.unwrap();
    let baseline_flat_name = client.motion().profile().await.unwrap().current;
    assert_eq!(
        baseline_flat_name, "thunder_flat_v1_0_0",
        "unexpected baseline flat profile: {baseline_flat_name}"
    );
    let rec0 = client.motion().recovery_status().await.unwrap();
    assert_eq!(
        rec0.availability, 2,
        "thunder_recovery_v0_0_13 must be AVAILABLE when Grounded"
    );
    let rec_entered = client
        .motion()
        .recovery_enter("op-e2e-1", None)
        .await
        .unwrap();
    assert!(rec_entered.selected);
    assert!(!rec_entered.session_token.is_empty());
    let rec_hb = client
        .motion()
        .recovery_heartbeat(&rec_entered.session_token, None)
        .await
        .unwrap();
    assert!(rec_hb.selected);
    let rec_exited = client
        .motion()
        .recovery_exit(&rec_entered.session_token, None)
        .await
        .unwrap();
    assert!(!rec_exited.selected);

    // 6. Test Hot-Deploy Gate: corrupted Golden trajectory MUST be rejected with HTTP 422!
    let flat_dir = pkgs.join("thunder_flat_v1_0_0");
    let base_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
    let parsed_manifest = doso_policy::PolicyManifest::from_yaml_str(&base_yaml).unwrap();
    let onnx_b64 = B64.encode(std::fs::read(flat_dir.join(&parsed_manifest.model.file)).unwrap());
    let good_golden = std::fs::read_to_string(flat_dir.join("golden.json")).unwrap();
    let bad_golden = good_golden.replacen(
        "\"expected_raw_action\": [",
        "\"expected_raw_action\": [999.0, ",
        1,
    );

    let bad_yaml = base_yaml.replacen(
        &format!("name: {baseline_flat_name}"),
        "name: flat_w5_bad_candidate",
        1,
    );
    let bad_payload = format!(
        "{{\"manifest_yaml\":\"{}\",\"onnx_base64\":\"{}\",\"golden_json\":\"{}\",\"slot\":\"flat\",\"shadow_frames\":20,\"activate\":true}}",
        esc_json(&bad_yaml),
        onnx_b64,
        esc_json(&bad_golden)
    );
    let (bad_code, bad_body) =
        admin_http("POST", admin_addr, "/v1/policies/push", Some(&bad_payload)).await;
    assert_eq!(
        bad_code, 422,
        "Golden mismatch must be rejected: {bad_body}"
    );
    assert_eq!(
        client.motion().profile().await.unwrap().current,
        baseline_flat_name,
        "rejected candidate must never alter active profile"
    );

    // 7. Test Valid Zero-Restart Hot-Deploy (`flat_w5_hot_v2` -> `flat` slot + 50-frame Shadow + Activate) in < 2s!
    let hot_yaml = base_yaml.replacen(
        &format!("name: {baseline_flat_name}"),
        "name: flat_w5_hot_v2",
        1,
    );
    let hot_payload = format!(
        "{{\"manifest_yaml\":\"{}\",\"onnx_base64\":\"{}\",\"golden_json\":\"{}\",\"slot\":\"flat\",\"shadow_frames\":50,\"activate\":true}}",
        esc_json(&hot_yaml),
        onnx_b64,
        esc_json(&good_golden)
    );
    let t_push = Instant::now();
    let (ok_code, ok_body) =
        admin_http("POST", admin_addr, "/v1/policies/push", Some(&hot_payload)).await;
    let push_ms = t_push.elapsed().as_secs_f64() * 1000.0;
    println!("E2E_HOT_DEPLOY_OK in {push_ms:.2}ms -> {ok_body}");
    assert_eq!(ok_code, 200, "Valid hot deploy failed: {ok_body}");
    assert!(
        push_ms < 2_000.0,
        "Hot deploy must complete in < 2000ms, took {push_ms:.2}ms"
    );
    assert_eq!(
        client.motion().profile().await.unwrap().current,
        "flat_w5_hot_v2"
    );

    // 8. Test Instant 1-Command Rollback (`POST /v1/policies/rollback`)!
    let t_rb = Instant::now();
    let (rb_code, rb_body) = admin_http(
        "POST",
        admin_addr,
        "/v1/policies/rollback",
        Some("{\"slot\":\"flat\"}"),
    )
    .await;
    let rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;
    println!("E2E_ROLLBACK_OK in {rb_ms:.2}ms -> {rb_body}");
    assert_eq!(rb_code, 200, "Rollback failed: {rb_body}");
    assert_eq!(
        client.motion().profile().await.unwrap().current,
        baseline_flat_name
    );

    // 9. Verify MotionBoardClient + RobotControlClient (`SetSpeedMode`/`GetSpeedMode`, `ListenHistory`, `SetZero` gate, and deterministic `Step`+`Tick`)!
    let mb_client = MotionBoardClient::connect(format!("http://{bs_addr}"))
        .await
        .expect("MotionBoardClient must connect to internal Brainstem gRPC");
    assert_eq!(
        mb_client.cms_state().await.unwrap().kind,
        rpc::CmsStateKind::Grounded as i32
    );

    let mut rc_client = RobotControlClient::connect(format!("http://{bs_addr}"))
        .await
        .expect("RobotControlClient must connect to internal Brainstem gRPC");

    assert_eq!(
        rc_client
            .get_speed_mode(())
            .await
            .unwrap()
            .into_inner()
            .mode,
        rpc::SpeedMode::Normal as i32
    );
    rc_client
        .set_speed_mode(rpc::SpeedModeRequest {
            mode: rpc::SpeedMode::High as i32,
        })
        .await
        .unwrap();
    assert_eq!(
        rc_client
            .get_speed_mode(())
            .await
            .unwrap()
            .into_inner()
            .mode,
        rpc::SpeedMode::High as i32
    );
    rc_client
        .set_speed_mode(rpc::SpeedModeRequest {
            mode: rpc::SpeedMode::Normal as i32,
        })
        .await
        .unwrap();
    assert_eq!(
        rc_client
            .get_speed_mode(())
            .await
            .unwrap()
            .into_inner()
            .mode,
        rpc::SpeedMode::Normal as i32
    );

    let mut hist_stream = rc_client.listen_history(()).await.unwrap().into_inner();
    let live_hist = tokio::time::timeout(Duration::from_secs(1), hist_stream.message())
        .await
        .expect("ListenHistory timed out")
        .unwrap()
        .expect("expected live History frame");
    assert_eq!(live_hist.joint_position.as_ref().unwrap().values.len(), 16);

    // SetZero is permitted by default on the writable control endpoint (unless explicitly
    // disabled via THUNDER_ALLOW_SET_ZERO=false) and reaches engine/HAL preconditions
    // (BenchNullHal reports FailedPrecondition: unsupported).
    let sz_err = rc_client.set_zero(()).await.unwrap_err();
    assert_eq!(sz_err.code(), tonic::Code::FailedPrecondition);

    // Stop background 200Hz hardware thread to step simulator deterministically via Step + Tick
    stop.store(true, Ordering::Relaxed);
    let _ = rt_join.join();

    let half_pitch = 0.15_f64;
    let (qw, qy) = (half_pitch.cos(), half_pitch.sin());
    let sim_pos: Vec<f64> = (0..16).map(|i| (i as f64) * 0.01 - 0.08).collect();
    let sim_vel: Vec<f64> = (0..16).map(|i| (i as f64) * 0.02 - 0.10).collect();

    rc_client
        .step(rpc::SimState {
            gyroscope: Some(rpc::Vector3 {
                x: 0.11,
                y: -0.22,
                z: 0.33,
            }),
            quaternion: Some(rpc::Quaternion {
                w: qw,
                x: 0.0,
                y: qy,
                z: 0.0,
            }),
            joint_position: Some(rpc::Matrix4 {
                values: sim_pos.clone(),
            }),
            joint_velocity: Some(rpc::Matrix4 {
                values: sim_vel.clone(),
            }),
            timestamp: None,
        })
        .await
        .expect("Step(SimState) must succeed on bench backend");

    let sim_hist = rc_client
        .tick(())
        .await
        .expect("Tick() must succeed on bench backend")
        .into_inner();
    let gyro = sim_hist.gyroscope.expect("History.gyroscope");
    assert!((gyro.x - 0.11).abs() < 1e-12);
    assert!((gyro.y - (-0.22)).abs() < 1e-12);
    assert!((gyro.z - 0.33).abs() < 1e-12);

    let expected_grav = doso_hal::hipnuc::rotate_unit_neg_z_by_quat(qw, 0.0, qy, 0.0);
    let grav = sim_hist
        .projected_gravity
        .expect("History.projected_gravity");
    assert!((grav.x - expected_grav[0]).abs() < 1e-12);
    assert!((grav.y - expected_grav[1]).abs() < 1e-12);
    assert!((grav.z - expected_grav[2]).abs() < 1e-12);

    assert_eq!(sim_hist.joint_position.unwrap().values, sim_pos);
    assert_eq!(sim_hist.joint_velocity.unwrap().values, sim_vel);

    let _ = gw_tx.send(());
}

async fn admin_http_with_auth(
    method: &str,
    addr: std::net::SocketAddr,
    path: &str,
    body: Option<&str>,
    bearer_token: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let b = body.unwrap_or("").as_bytes();
    let auth_hdr = bearer_token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        b.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    if !b.is_empty() {
        stream.write_all(b).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap();
    let code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(500);
    (code, resp_body.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hot_deploy_persists_across_restart_health_gate_and_bearer_auth() {
    let tmp_dir = tempfile::tempdir().expect("temp packages dir");
    let src_pkgs = packages_root();

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &src_pkgs).expect("preload baseline packages");

    let shared = Arc::new(SharedBrain::new(engine));

    let cfg = HotDeployConfig {
        packages_dir: Some(tmp_dir.path().to_path_buf()),
        admin_token: Some("secret-ota-token".to_string()),
        boot_id: "boot-test-1234".to_string(),
        version: "v1.0.0-rust".to_string(),
        release_id: "v1.0.0-rust-rel".to_string(),
        health_signing_key_path: None,
        ..HotDeployConfig::default()
    };

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared.clone(), cfg);
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });

    // 1. GET /health is ALWAYS readable without Bearer token and reports full OTA health JSON
    let (h_code, h_body) = admin_http_with_auth("GET", admin_addr, "/health", None, None).await;
    assert_eq!(h_code, 200, "GET /health must succeed: {h_body}");
    let health: serde_json::Value = serde_json::from_str(&h_body).unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["boot_id"], "boot-test-1234");
    assert_eq!(health["version"], "v1.0.0-rust");
    assert_eq!(health["release_id"], "v1.0.0-rust-rel");
    assert_eq!(health["brainstem_ready"], true);
    assert_eq!(health["strategy_ready"], true);
    assert_eq!(health["can_read_only"], true);
    assert_eq!(health["active_profile"], "thunder_stairs_v0_0_13");
    assert!(health["uptime_s"].as_u64().is_some());
    assert_eq!(health["motor_output_enabled"], false);
    assert_eq!(health["cms_state"], "grounded");
    assert_eq!(health["online_mask"], 0);
    assert_eq!(health["imu_fresh"], false);
    assert_eq!(health["vbus_min_v"], 0.0);

    // 2. Bearer guard rejects unauthenticated /v1/policies* calls with 401
    let (u_code, _) = admin_http_with_auth("GET", admin_addr, "/v1/policies", None, None).await;
    assert_eq!(u_code, 401);
    let (bad_tok_code, _) =
        admin_http_with_auth("GET", admin_addr, "/v1/policies", None, Some("wrong")).await;
    assert_eq!(bad_tok_code, 401);
    let (ok_list_code, _) = admin_http_with_auth(
        "GET",
        admin_addr,
        "/v1/policies",
        None,
        Some("secret-ota-token"),
    )
    .await;
    assert_eq!(ok_list_code, 200);

    // 3. Hot-push a policy with Bearer auth -> persists self-contained package + slot bindings to disk
    let flat_dir = src_pkgs.join("thunder_flat_v1_0_0");
    let base_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
    let parsed_manifest = doso_policy::PolicyManifest::from_yaml_str(&base_yaml).unwrap();
    let onnx_b64 = B64.encode(std::fs::read(flat_dir.join(&parsed_manifest.model.file)).unwrap());
    let good_golden = std::fs::read_to_string(flat_dir.join("golden.json")).unwrap();
    let hot_yaml = base_yaml.replacen(
        &format!("name: {}", parsed_manifest.name),
        "name: flat_persisted_v2",
        1,
    );
    let push_payload = serde_json::json!({
        "manifest_yaml": hot_yaml,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "flat",
        "shadow_frames": 20,
        "activate": true,
    })
    .to_string();

    let (p_code, p_body) = admin_http_with_auth(
        "POST",
        admin_addr,
        "/v1/policies/push",
        Some(&push_payload),
        Some("secret-ota-token"),
    )
    .await;
    assert_eq!(p_code, 200, "hot push failed: {p_body}");

    let persisted_pkg_dir = tmp_dir.path().join("flat_persisted_v2");
    assert!(persisted_pkg_dir.join("policy.yaml").is_file());
    assert!(persisted_pkg_dir.join("model.onnx").is_file());
    assert!(persisted_pkg_dir.join("golden.json").is_file());
    assert!(tmp_dir.path().join(".doso_slots.json").is_file());

    // Pushing same name a second time preserves `.flat_persisted_v2.prev` backup
    let (p2_code, p2_body) = admin_http_with_auth(
        "POST",
        admin_addr,
        "/v1/policies/push",
        Some(&push_payload),
        Some("secret-ota-token"),
    )
    .await;
    assert_eq!(p2_code, 200, "second hot push failed: {p2_body}");
    assert!(
        tmp_dir
            .path()
            .join(".flat_persisted_v2.prev")
            .join("model.onnx")
            .is_file(),
        "second push must preserve .prev backup directory"
    );

    // 4. Simulate clean service restart: fresh BrainEngine preloading ONLY tmp_dir recovers the persisted policy & slot!
    let mut restarted_engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut restarted_engine, tmp_dir.path())
        .expect("restarted engine must load self-contained persisted package");
    assert_eq!(restarted_engine.policies.active_name(), "flat_persisted_v2");
    assert_eq!(
        restarted_engine
            .policies
            .slots()
            .get("flat")
            .map(String::as_str),
        Some("flat_persisted_v2")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_status_grpc_13146_serves_control_status_and_denies_mutations() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload baseline packages");

    let shared = Arc::new(SharedBrain::new(engine));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = Arc::new(LocalStatusGrpcServer { shared });
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let srv_handle = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .tcp_nodelay(true)
            .add_service(RobotControlServer::from_arc(svc))
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async move {
                    let _ = rx.await;
                },
            )
            .await;
    });

    let mut client = RobotControlClient::connect(format!("http://{addr}"))
        .await
        .expect("connect to read-only local status server");

    // Read-only GetControlStatus succeeds (used by doso-cloud-link)
    let status = client.get_control_status(()).await.unwrap().into_inner();
    assert_eq!(status.fsm.unwrap().kind, rpc::CmsStateKind::Grounded as i32);
    assert!(!status.motor_output_enabled);

    // Every mutating RPC must be rejected with PermissionDenied
    assert_eq!(
        client.enable(()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client.disable(()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client.stand_up(()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client.sit_down(()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client.damp(()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client
            .walk(rpc::Vector3 {
                x: 0.3,
                y: 0.0,
                z: 0.0
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client
            .switch_profile(rpc::ProfileRequest {
                name: "height".into()
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client
            .set_body_height(rpc::BodyHeightCommand { height_m: 0.4 })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client.set_zero(()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    let _ = tx.send(());
    let _ = srv_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_safety_fields_and_ed25519_signature_verification() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};

    let tmp_dir = tempfile::tempdir().expect("temp dir");
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519 key");
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse keypair");
    let pub_key_bytes = keypair.public_key().as_ref().to_vec();

    let pem_path = tmp_dir.path().join("health_key.pem");
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        B64.encode(pkcs8.as_ref())
    );
    std::fs::write(&pem_path, pem).unwrap();

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload baseline packages");

    let shared = Arc::new(SharedBrain::new(engine));

    // Tick once so BenchNullHal populates all 16 joints online (vbus=48.0V) + fresh IMU
    {
        let now = shared.now_us();
        let mut guard = shared.lock_engine();
        guard.tick_200hz(now);
        guard.enable_motors().unwrap();
        guard.stand_up().unwrap();
    }

    let cfg = HotDeployConfig {
        packages_dir: None,
        admin_token: None,
        boot_id: "boot-signed-health".to_string(),
        version: "v0.0.1".to_string(),
        release_id: "v0.0.1".to_string(),
        health_signing_key_path: Some(pem_path),
        ..HotDeployConfig::default()
    };

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared.clone(), cfg);
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });

    let (code, body) = admin_http("GET", admin_addr, "/health", None).await;
    assert_eq!(code, 200, "GET /health failed: {body}");
    let mut val: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["can_read_only"], false);
    assert_eq!(val["motor_output_enabled"], true);
    assert_eq!(val["cms_state"], "transitioning");
    assert_eq!(val["online_mask"], 0xFFFF);
    assert_eq!(val["imu_fresh"], true);
    assert!((val["vbus_min_v"].as_f64().unwrap() - 50.4).abs() < 1e-4);
    assert_eq!(val["algorithm"], "ed25519");

    let sig_b64 = val["signature"]
        .as_str()
        .expect("signature must be present")
        .to_string();
    let sig_bytes = B64URL.decode(sig_b64.as_bytes()).expect("base64url sig");

    // Reconstruct the exact signed HealthCorePayload JSON by stripping `algorithm` & `signature`
    // while preserving original struct field order (serde_json::to_vec on HealthCorePayload).
    let raw_obj = val.as_object_mut().unwrap();
    raw_obj.remove("algorithm");
    raw_obj.remove("signature");
    let canonical_payload = format!(
        "{{\"ok\":{},\"boot_id\":{},\"version\":{},\"release_id\":{},\"brainstem_ready\":{},\"strategy_ready\":{},\"can_read_only\":{},\"active_profile\":{},\"uptime_s\":{},\"motor_output_enabled\":{},\"cms_state\":{},\"online_mask\":{},\"imu_fresh\":{},\"vbus_min_v\":{}}}",
        raw_obj["ok"],
        raw_obj["boot_id"],
        raw_obj["version"],
        raw_obj["release_id"],
        raw_obj["brainstem_ready"],
        raw_obj["strategy_ready"],
        raw_obj["can_read_only"],
        raw_obj["active_profile"],
        raw_obj["uptime_s"],
        raw_obj["motor_output_enabled"],
        raw_obj["cms_state"],
        raw_obj["online_mask"],
        raw_obj["imu_fresh"],
        raw_obj["vbus_min_v"],
    );
    UnparsedPublicKey::new(&ED25519, &pub_key_bytes)
        .verify(canonical_payload.as_bytes(), &sig_bytes)
        .expect("Ed25519 signature must cover all extended /health safety fields");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_lists_35_gestures_after_profile_switch() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).unwrap();
    let gestures_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("data")
        .join("gestures");
    let loaded = preload_gestures(&mut engine, Some(&gestures_dir), None, None);
    assert_eq!(loaded, 35);

    // Also verify missing explicit DOSO_GESTURES_DIR falls back cleanly without breaking startup.
    let mut fallback_engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    let missing = PathBuf::from("/nonexistent/doso/gestures/dir");
    let fb_loaded = preload_gestures(&mut fallback_engine, Some(&missing), None, None);
    assert!(fb_loaded >= 5);

    let shared = Arc::new(SharedBrain::new(engine));

    let bs_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bs_addr = bs_listener.local_addr().unwrap();
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotExternalControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotRecoveryServer::from_arc(bs_svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(bs_listener))
            .await;
    });

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_cfg = BaseGatewayConfig {
        brainstem_endpoint: format!("http://127.0.0.1:{}", bs_addr.port()),
        listen_addr: "127.0.0.1:0".into(),
        robot_id: Some("THUNDER-GESTURE-E2E".into()),
        robot_model: "thunder".into(),
        firmware_version: "v0.0.3".into(),
        shm_enabled: false,
        ..BaseGatewayConfig::default()
    };
    let (_gw_tx, gw_rx) = tokio::sync::oneshot::channel::<()>();
    let (gw_addr, _gw_handle) =
        spawn_base_gateway_on_listener(BaseGatewayService::new(gw_cfg), gw_listener, gw_rx)
            .await
            .unwrap();

    // 1. Verify internal/compat `:13145` gRPC returns all 35 gestures.
    let mut raw_client = RobotControlClient::connect(format!("http://{bs_addr}"))
        .await
        .unwrap();
    let compat_list = raw_client.list_gestures(()).await.unwrap().into_inner();
    assert_eq!(compat_list.gestures.len(), 35);
    assert_eq!(compat_list.gestures[0].name, "stand_idle");
    assert_eq!(compat_list.gestures[0].duration_ms, 4040);

    // 2. Verify public DOSO-SDK `:5052` Gateway returns identical 35 gestures.
    let sdk_client = RobotClient::connect(format!("http://{gw_addr}"))
        .await
        .unwrap();
    let sdk_list = sdk_client.motion().list_gestures().await.unwrap();
    assert_eq!(sdk_list.gestures.len(), 35);
    for expected in [
        "stand_idle",
        "play_bow",
        "offer_paw",
        "celebrate",
        "lie_down",
        "step_back",
        "new_year_bow",
        "dance",
    ] {
        assert!(
            sdk_list.gestures.iter().any(|g| g.name == expected),
            "missing gesture {expected} over SDK gateway"
        );
    }

    // 3. Switch profile (`height` -> `flat`) and verify all 35 gestures stay intact!
    sdk_client
        .motion()
        .switch_profile("height", None)
        .await
        .unwrap();
    sdk_client
        .motion()
        .switch_profile("flat", None)
        .await
        .unwrap();
    let after_switch = sdk_client.motion().list_gestures().await.unwrap();
    assert_eq!(after_switch.gestures.len(), 35);
    let dance = after_switch
        .gestures
        .iter()
        .find(|g| g.name == "dance")
        .unwrap();
    assert_eq!(dance.duration_ms, 30140);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_process_rust_brainstem_native_zenoh_e2e_with_200hz_broadcast() {
    use prost::Message as _;

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    let pkgs = packages_root();
    preload_packages(&mut engine, &pkgs).expect("all 4 Thunder baseline packages must preload");
    let gestures_dir = packages_root()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("data")
        .join("gestures");
    preload_gestures(&mut engine, Some(&gestures_dir), None, None);

    let shared = Arc::new(SharedBrain::new(engine));

    // 1. Start 200Hz RT tick thread publishing to wait-free triple buffer (zero engine Mutex in broadcaster)
    let (mut proprio_writer, proprio_reader) = proprio_triple_buffer();
    let stop = Arc::new(AtomicBool::new(false));
    let rt_stop = stop.clone();
    let rt_shared = shared.clone();
    let rt_join = std::thread::spawn(move || {
        while !rt_stop.load(Ordering::Relaxed) {
            {
                let mut g = rt_shared.lock_engine();
                g.tick_200hz(rt_shared.now_us());
                let p = *g.latest_proprio();
                drop(g);
                proprio_writer.publish(&p);
                rt_shared.publish_proprio(p);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    // 2. Build in-process brainstem.api.v1 routes (ZERO `:13145` loopback TCP socket!)
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    let bs_routes = {
        let mut builder = tonic::service::Routes::builder();
        builder
            .add_service(RobotControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotExternalControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotRecoveryServer::from_arc(bs_svc));
        builder.routes().prepare()
    };

    // 3. Mount native pure-Rust Zenoh Gateway (in-process dispatch) + lock-free 200Hz Express telemetry!
    let zenoh_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let zenoh_listen = format!("tcp/127.0.0.1:{zenoh_port}");
    // Intentionally unreachable brainstem_endpoint proves ZERO loopback TCP hop occurs.
    let gw_cfg = BaseGatewayConfig {
        brainstem_endpoint: "http://127.0.0.1:1".into(),
        listen_addr: "off".into(),
        robot_id: Some("THUNDER-ZENOH-E2E".into()),
        robot_model: "thunder".into(),
        firmware_version: "v0.0.8-zenoh".into(),
        shm_enabled: false,
        ..BaseGatewayConfig::default()
    };
    let mut broadcast_topics = std::collections::HashSet::new();
    broadcast_topics.insert("obs/imu");
    broadcast_topics.insert("obs/joints");
    let (z_tx, z_rx) = tokio::sync::oneshot::channel::<()>();
    let zh = spawn_zenoh_base_gateway(
        BaseGatewayService::with_in_process_brainstem(gw_cfg, bs_routes),
        doso_zenoh::ZenohServerConfig {
            listen: vec![zenoh_listen.clone()],
            prefix: "doso/thunder_e2e".into(),
            scouting_multicast: false,
            shm_enabled: false,
            api_key: None,
            ..doso_zenoh::ZenohServerConfig::default()
        },
        broadcast_topics,
        z_rx,
    )
    .await
    .unwrap();
    let (zt_tx, zt_rx) = tokio::sync::oneshot::channel::<()>();
    let zt_handle = spawn_zenoh_telemetry_broadcaster(
        proprio_reader,
        &zh.session,
        &zh.prefix,
        Duration::from_millis(5),
        zt_rx,
    )
    .await
    .unwrap();

    // 4. Mount :5054 `/health` reporting `zenoh_listen` & `zenoh_prefix`
    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(
        shared.clone(),
        HotDeployConfig {
            zenoh_listen: Some(zenoh_listen.clone()),
            zenoh_prefix: Some("doso/thunder_e2e".into()),
            ..HotDeployConfig::default()
        },
    );
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });
    let (code, health_body) = admin_http("GET", admin_addr, "/health", None).await;
    assert_eq!(code, 200);
    assert!(health_body.contains(&zenoh_listen));
    assert!(health_body.contains("doso/thunder_e2e"));

    // 5. Connect DOSO-SDK RobotClient directly over pure-Rust Zenoh!
    let robot = RobotClient::connect(format!("zenoh://127.0.0.1:{zenoh_port}/thunder_e2e"))
        .await
        .unwrap();
    assert!(robot.is_zenoh());
    assert_eq!(robot.zenoh_prefix(), Some("doso/thunder_e2e"));
    assert_eq!(
        robot.system().info().robot_id.as_deref(),
        Some("THUNDER-ZENOH-E2E")
    );
    assert_eq!(robot.system().ping().await.unwrap().status, "ok");

    // 6. Profile switch -> height_th3f11, body height, speed mode, gestures over Zenoh
    robot.motion().switch_profile("height", None).await.unwrap();
    assert_eq!(
        robot.motion().profile().await.unwrap().current,
        "thunder_height_v1_0_0"
    );
    let bh = robot.motion().set_body_height(0.32, None).await.unwrap();
    assert!(bh.supported);
    assert!((bh.target_height_m - 0.32).abs() < 1e-6);
    assert_eq!(
        robot
            .motion()
            .set_speed_mode(doso_sdk::SpeedMode::High, None)
            .await
            .unwrap(),
        doso_sdk::SpeedMode::High
    );
    assert_eq!(
        robot.motion().speed_mode().await.unwrap(),
        doso_sdk::SpeedMode::High
    );
    assert!(!robot
        .motion()
        .list_gestures()
        .await
        .unwrap()
        .gestures
        .is_empty());

    // 7. Live 200Hz direct broadcast IMU & 16-DOF Joints over Zenoh + raw Protobuf verification
    let mut imu_stream = robot.observations().watch_imu().await.unwrap();
    let mut joints_stream = robot.observations().watch_joints().await.unwrap();
    let raw_sub = robot
        .zenoh_session()
        .unwrap()
        .declare_subscriber("doso/thunder_e2e/obs/imu")
        .await
        .unwrap();

    let imu_sample = tokio::time::timeout(Duration::from_secs(2), imu_stream.message())
        .await
        .expect("Zenoh 200Hz watch_imu timed out")
        .unwrap()
        .unwrap();
    assert!(imu_sample.orientation_world_to_body.is_some());

    let joint_sample = tokio::time::timeout(Duration::from_secs(2), joints_stream.message())
        .await
        .expect("Zenoh 200Hz watch_joints timed out")
        .unwrap()
        .unwrap();
    assert_eq!(joint_sample.joints.len(), 16);

    let raw_msg = tokio::time::timeout(Duration::from_secs(2), raw_sub.recv_async())
        .await
        .expect("raw Zenoh obs/imu subscriber timed out")
        .unwrap();
    raw_sub.undeclare().await.unwrap();
    let decoded = doso_sdk::rpc::ImuSample::decode(raw_msg.payload().to_bytes().as_ref())
        .expect("doso/thunder_e2e/obs/imu must carry pure unframed Protobuf ImuSample");
    assert!(decoded.orientation_world_to_body.is_some());
    drop(imu_stream);
    drop(joints_stream);

    // 8. Live Teleop bidi stream over Zenoh: rejected when Grounded, accepted once Standing.
    let mut teleop_grounded = robot.motion().claim_control(None).await.unwrap();
    let grounded_ack = teleop_grounded
        .send_velocity(
            doso_sdk::TeleopVelocity {
                vx_m_s: 0.5,
                vy_m_s: 0.0,
                yaw_rad_s: 0.1,
                deadman: true,
                manual_mode: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        !grounded_ack.accepted,
        "Teleop velocity while Grounded must be rejected"
    );
    let _ = teleop_grounded.release_control(None).await;

    robot.motion().enable_motors(None).await.unwrap();
    robot.motion().stand_up(None).await.unwrap();
    let stand_deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if shared
            .lock_engine()
            .status_snapshot(shared.now_us())
            .fsm_state
            == doso_core::FsmState::Standing
        {
            break;
        }
        assert!(
            Instant::now() < stand_deadline,
            "robot failed to reach Standing within 6s"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let mut teleop = robot.motion().claim_control(None).await.unwrap();
    let ack = teleop
        .send_velocity(
            doso_sdk::TeleopVelocity {
                vx_m_s: 0.5,
                vy_m_s: 0.0,
                yaw_rad_s: 0.1,
                deadman: true,
                manual_mode: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(ack.accepted, "teleop send_velocity rejected: {ack:?}");
    assert!(teleop.release_control(None).await.unwrap().accepted);

    drop(robot);
    let _ = zt_tx.send(());
    let _ = z_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(2), zt_handle).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), zh.task).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), zh.session.close()).await;
    stop.store(true, Ordering::SeqCst);
    rt_join.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_ed25519_signature_remains_compatible_when_zenoh_active() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};

    let tmp_dir = tempfile::tempdir().expect("temp dir");
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519 key");
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse keypair");
    let pub_key_bytes = keypair.public_key().as_ref().to_vec();

    let pem_path = tmp_dir.path().join("health_key_zenoh.pem");
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        B64.encode(pkcs8.as_ref())
    );
    std::fs::write(&pem_path, pem).unwrap();

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload baseline packages");

    let shared = Arc::new(SharedBrain::new(engine));
    {
        let now = shared.now_us();
        let mut guard = shared.lock_engine();
        guard.tick_200hz(now);
    }

    let cfg = HotDeployConfig {
        packages_dir: None,
        admin_token: None,
        boot_id: "boot-signed-health-zenoh".to_string(),
        version: "v0.0.8".to_string(),
        release_id: "v0.0.8".to_string(),
        health_signing_key_path: Some(pem_path),
        zenoh_listen: Some("tcp/0.0.0.0:7447".to_string()),
        zenoh_prefix: Some("doso/thunder_signed".to_string()),
    };

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared, cfg);
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });

    let (code, body) = admin_http("GET", admin_addr, "/health", None).await;
    assert_eq!(code, 200, "GET /health failed: {body}");
    let val: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["zenoh_listen"], "tcp/0.0.0.0:7447");
    assert_eq!(val["zenoh_prefix"], "doso/thunder_signed");
    assert_eq!(val["algorithm"], "ed25519");

    let sig_b64 = val["signature"]
        .as_str()
        .expect("signature must be present");
    let sig_bytes = B64URL.decode(sig_b64.as_bytes()).expect("base64url sig");

    // Existing deployed 14-field OTA verifiers reconstruct the exact canonical payload without
    // Zenoh metadata fields; verify Ed25519 signature remains 100% backward-compatible.
    let canonical_payload = format!(
        "{{\"ok\":{},\"boot_id\":{},\"version\":{},\"release_id\":{},\"brainstem_ready\":{},\"strategy_ready\":{},\"can_read_only\":{},\"active_profile\":{},\"uptime_s\":{},\"motor_output_enabled\":{},\"cms_state\":{},\"online_mask\":{},\"imu_fresh\":{},\"vbus_min_v\":{}}}",
        val["ok"],
        val["boot_id"],
        val["version"],
        val["release_id"],
        val["brainstem_ready"],
        val["strategy_ready"],
        val["can_read_only"],
        val["active_profile"],
        val["uptime_s"],
        val["motor_output_enabled"],
        val["cms_state"],
        val["online_mask"],
        val["imu_fresh"],
        val["vbus_min_v"],
    );
    UnparsedPublicKey::new(&ED25519, &pub_key_bytes)
        .verify(canonical_payload.as_bytes(), &sig_bytes)
        .expect("14-field OTA Ed25519 signature must still verify when Zenoh fields are present");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_activate_refused_when_motors_enabled_or_standing_before_mutation() {
    let tmp_dir = tempfile::tempdir().expect("temp packages dir");
    let src_pkgs = packages_root();

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &src_pkgs).expect("preload baseline packages");
    let baseline_active = engine.policies.active_name().to_string();
    let baseline_flat = engine
        .policies
        .slots()
        .get("flat")
        .cloned()
        .expect("flat slot bound");

    let shared = Arc::new(SharedBrain::new(engine));
    {
        let now = shared.now_us();
        let mut guard = shared.lock_engine();
        guard.tick_200hz(now);
        guard.enable_motors().unwrap();
    }

    let cfg = HotDeployConfig {
        packages_dir: Some(tmp_dir.path().to_path_buf()),
        admin_token: Some("safety-tok".to_string()),
        ..HotDeployConfig::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared.clone(), cfg);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let flat_dir = src_pkgs.join("thunder_flat_v1_0_0");
    let base_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
    let parsed_manifest = doso_policy::PolicyManifest::from_yaml_str(&base_yaml).unwrap();
    let onnx_b64 = B64.encode(std::fs::read(flat_dir.join(&parsed_manifest.model.file)).unwrap());
    let good_golden = std::fs::read_to_string(flat_dir.join("golden.json")).unwrap();
    let cand_yaml = base_yaml.replacen(
        &format!("name: {}", parsed_manifest.name),
        "name: flat_unsafe_cand",
        1,
    );

    let activate_payload = serde_json::json!({
        "manifest_yaml": cand_yaml,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "flat",
        "shadow_frames": 5,
        "activate": true,
    })
    .to_string();

    // 1. Motors enabled in Grounded state -> MUST refuse with HTTP 409 stage="safety_gate" BEFORE disk or slot mutation.
    let (code, body) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&activate_payload),
        Some("safety-tok"),
    )
    .await;
    assert_eq!(
        code, 409,
        "must refuse activate when motors enabled: {body}"
    );
    let val: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["ok"], false);
    assert_eq!(val["stage"], "safety_gate");
    assert!(
        !tmp_dir.path().join("flat_unsafe_cand").exists(),
        "safety_gate refusal must not persist policy to disk"
    );
    {
        let guard = shared.lock_engine();
        assert_eq!(guard.policies.active_name(), baseline_active);
        assert_eq!(
            guard.policies.slots().get("flat").map(String::as_str),
            Some(baseline_flat.as_str())
        );
    }

    // 2. Standing / Transitioning with motors enabled -> still refuses activate=true, allows activate=false staging.
    {
        let mut guard = shared.lock_engine();
        guard.stand_up().unwrap();
    }
    let (code_stand, body_stand) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&activate_payload),
        Some("safety-tok"),
    )
    .await;
    assert_eq!(
        code_stand, 409,
        "must refuse activate while standing/transitioning: {body_stand}"
    );
    let val_stand: serde_json::Value = serde_json::from_str(&body_stand).unwrap();
    assert_eq!(val_stand["stage"], "safety_gate");

    let stage_only_payload = serde_json::json!({
        "manifest_yaml": cand_yaml,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "staged_slot",
        "shadow_frames": 5,
        "activate": false,
    })
    .to_string();
    let (code_stage, body_stage) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&stage_only_payload),
        Some("safety-tok"),
    )
    .await;
    assert_eq!(
        code_stage, 200,
        "non-activating stage push should succeed: {body_stage}"
    );
    assert_eq!(
        shared.lock_engine().policies.active_name(),
        baseline_active,
        "non-activating push must not switch active locomotion policy"
    );

    // 3. Disable motors (Grounded + disarmed) -> activate=true now succeeds cleanly.
    {
        let mut guard = shared.lock_engine();
        guard.disable_motors(false).unwrap();
    }
    let (code_ok, body_ok) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&activate_payload),
        Some("safety-tok"),
    )
    .await;
    assert_eq!(
        code_ok, 200,
        "grounded+disarmed activate must succeed: {body_ok}"
    );
    assert_eq!(
        shared.lock_engine().policies.active_name(),
        "flat_unsafe_cand"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_previous_slots_rollback_survives_service_restart() {
    let tmp_dir = tempfile::tempdir().expect("temp packages dir");
    let src_pkgs = packages_root();

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &src_pkgs).expect("preload baseline packages");

    let shared = Arc::new(SharedBrain::new(engine));
    let cfg = HotDeployConfig {
        packages_dir: Some(tmp_dir.path().to_path_buf()),
        admin_token: Some("rb-tok".to_string()),
        ..HotDeployConfig::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared, cfg);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let flat_dir = src_pkgs.join("thunder_flat_v1_0_0");
    let base_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
    let parsed_manifest = doso_policy::PolicyManifest::from_yaml_str(&base_yaml).unwrap();
    let onnx_b64 = B64.encode(std::fs::read(flat_dir.join(&parsed_manifest.model.file)).unwrap());
    let good_golden = std::fs::read_to_string(flat_dir.join("golden.json")).unwrap();

    for name in ["custom_v1", "custom_v2"] {
        let yaml = base_yaml.replacen(
            &format!("name: {}", parsed_manifest.name),
            &format!("name: {name}"),
            1,
        );
        let payload = serde_json::json!({
            "manifest_yaml": yaml,
            "onnx_base64": onnx_b64,
            "golden_json": good_golden,
            "slot": "custom_slot",
            "shadow_frames": 5,
            "activate": true,
        })
        .to_string();
        let (code, body) = admin_http_with_auth(
            "POST",
            addr,
            "/v1/policies/push",
            Some(&payload),
            Some("rb-tok"),
        )
        .await;
        assert_eq!(code, 200, "push {name} failed: {body}");
    }

    let (list_code, list_body) =
        admin_http_with_auth("GET", addr, "/v1/policies", None, Some("rb-tok")).await;
    assert_eq!(list_code, 200, "list failed: {list_body}");
    let list_json: serde_json::Value = serde_json::from_str(&list_body).unwrap();
    assert_eq!(list_json["slots"]["custom_slot"], "custom_v2");
    assert_eq!(list_json["previous_slots"]["custom_slot"], "custom_v1");

    // Simulate clean service restart preloading ONLY tmp_dir.
    let mut restarted = BrainEngine::new(
        Box::new(BenchNullHal::new(false)),
        SafetyConfig {
            allow_motor_enable: false,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut restarted, tmp_dir.path())
        .expect("restarted engine must load persisted packages & previous_slots");
    assert_eq!(restarted.policies.active_name(), "custom_v2");
    assert_eq!(
        restarted
            .policies
            .previous_slots()
            .get("custom_slot")
            .map(String::as_str),
        Some("custom_v1")
    );

    let restarted_shared = Arc::new(SharedBrain::new(restarted));
    let r_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let r_addr = r_listener.local_addr().unwrap();
    let r_router = build_hot_deploy_router_with_config(
        restarted_shared,
        HotDeployConfig {
            packages_dir: Some(tmp_dir.path().to_path_buf()),
            admin_token: Some("rb-tok".to_string()),
            ..HotDeployConfig::default()
        },
    );
    tokio::spawn(async move {
        let _ = axum::serve(r_listener, r_router).await;
    });

    let (rb_code, rb_body) = admin_http_with_auth(
        "POST",
        r_addr,
        "/v1/policies/rollback",
        Some(r#"{"slot":"custom_slot"}"#),
        Some("rb-tok"),
    )
    .await;
    assert_eq!(
        rb_code, 200,
        "rollback after restart must succeed: {rb_body}"
    );
    let rb_json: serde_json::Value = serde_json::from_str(&rb_body).unwrap();
    assert_eq!(rb_json["restored_policy"], "custom_v1");
    assert_eq!(rb_json["active_profile"], "custom_v1");
}

#[tokio::test]
async fn test_remote_delegation_loopback_and_bearer_auth() {
    let mut engine = BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
    let src_pkgs = packages_root();
    preload_packages(&mut engine, &src_pkgs).expect("preload baseline packages");
    let shared = Arc::new(SharedBrain::new(engine));
    let cfg = HotDeployConfig {
        admin_token: Some("secret-ota-token".to_string()),
        ..HotDeployConfig::default()
    };

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared, cfg);
    tokio::spawn(async move {
        let _ = axum::serve(
            admin_listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    // Loopback /v1/remote/delegation works without sharing the OTA policy token.
    let enable_body = r#"{"enabled":true,"ttl_ms":1500}"#;
    let (code, body) = admin_http_with_auth(
        "POST",
        admin_addr,
        "/v1/remote/delegation",
        Some(enable_body),
        None,
    )
    .await;
    assert_eq!(code, 200, "loopback delegation should succeed: {body}");
    let val: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(val["delegated"], true);

    // Invalid Bearer token is still rejected with 401; valid Bearer token succeeds.
    let (bad_code, _) = admin_http_with_auth(
        "POST",
        admin_addr,
        "/v1/remote/delegation",
        Some(enable_body),
        Some("wrong-token"),
    )
    .await;
    assert_eq!(bad_code, 401);

    let (ok_code, ok_body) = admin_http_with_auth(
        "POST",
        admin_addr,
        "/v1/remote/delegation",
        Some(r#"{"enabled":false,"ttl_ms":1500}"#),
        Some("secret-ota-token"),
    )
    .await;
    assert_eq!(ok_code, 200, "bearer delegation should succeed: {ok_body}");
    let ok_val: serde_json::Value = serde_json::from_str(&ok_body).unwrap();
    assert_eq!(ok_val["delegated"], false);

    // Policy admin endpoints MUST still require Bearer auth even on loopback.
    let (pol_code, _) = admin_http_with_auth("GET", admin_addr, "/v1/policies", None, None).await;
    assert_eq!(pol_code, 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_recovery_enable_energizes_motors_and_runs_recovering() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    let now_us = 10_000u64;
    let mut fallen = ProprioFrame {
        sequence: 1,
        monotonic_us: now_us,
        imu: ImuState {
            gyro_rad_s: [0.0; 3],
            accel_m_s2: [9.80665, 0.0, 0.0],
            quat_wxyz: [0.707, 0.0, 0.707, 0.0],
            projected_gravity: [1.0, 0.0, 0.0],
            timestamp_us: now_us,
            online: true,
        },
        joints: [JointFeedback {
            vbus_v: 50.4,
            vbus_updated_us: now_us,
            temp_c: 28.0,
            last_seen_us: now_us,
            online: true,
            ..JointFeedback::default()
        }; NUM_JOINTS],
    };
    engine.inject_sim_state(fallen);

    let shared = Arc::new(SharedBrain::new(engine));
    shared.publish_proprio(fallen);

    let bs_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bs_addr = bs_listener.local_addr().unwrap();
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotExternalControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotRecoveryServer::from_arc(bs_svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(bs_listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let ep = format!("http://{bs_addr}");
    let mut rec = rpc::robot_recovery_client::RobotRecoveryClient::connect(ep.clone())
        .await
        .unwrap();
    let enter_rep = rec
        .enter(rpc::RecoveryStartRequest {
            operation_id: "op-rec-e2e".into(),
            session_token: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(enter_rep.phase, 2); // Preparing
    let tok = enter_rep.session_token;
    assert!(!shared.lock_engine().safety.motor_output_enabled());

    let enable_rep = rec
        .enable(rpc::RecoverySessionRequest {
            session_token: tok.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(enable_rep.phase, 3); // Waiting
    assert!(
        shared.lock_engine().safety.motor_output_enabled(),
        "RobotRecovery.Enable must energize hardware motors"
    );

    let start_rep = rec
        .start(rpc::RecoveryStartRequest {
            operation_id: "op-rec-e2e".into(),
            session_token: tok.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(start_rep.decision, 1); // Accepted
    assert_eq!(start_rep.phase, 4); // Recovering

    // Refresh heartbeat and run 4 ticks (including one 50Hz tick); MIT TX must be energized!
    rec.heartbeat(rpc::RecoverySessionRequest {
        session_token: tok.clone(),
    })
    .await
    .unwrap();
    {
        let mut g = shared.lock_engine();
        for j in &mut fallen.joints {
            j.status_code = 2;
        }
        for step in 0..4u64 {
            fallen.monotonic_us = g.latest_proprio().monotonic_us + 5_000;
            fallen.sequence += 1;
            g.inject_sim_state(fallen);
            g.tick_200hz(shared.now_us() + (step + 1) * 5_000);
        }
        assert!(g.safety.motor_output_enabled());
        assert!(g.hal.diagnostics().tx_frames > 0);
    }

    // Verify lock-free listen_imu reads published sample cleanly.
    let mut ctrl = RobotControlClient::connect(ep).await.unwrap();
    let mut imu_stream = ctrl.listen_imu(()).await.unwrap().into_inner();
    let imu_sample = tokio::time::timeout(Duration::from_secs(2), imu_stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!((imu_sample.linear_acceleration.unwrap().x - 9.80665).abs() < 1e-3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_external_control_enforces_session_token() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    let shared = Arc::new(SharedBrain::new(engine));
    {
        let now = shared.now_us();
        let mut g = shared.lock_engine();
        g.tick_200hz(now);
    }

    let bs_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bs_addr = bs_listener.local_addr().unwrap();
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotExternalControlServer::from_arc(bs_svc.clone()))
            .add_service(RobotRecoveryServer::from_arc(bs_svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(bs_listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut ext = rpc::robot_external_control_client::RobotExternalControlClient::connect(format!(
        "http://{bs_addr}"
    ))
    .await
    .unwrap();
    let enter_rep = ext
        .enter(rpc::ExternalEnterRequest {
            client_id: "algo".into(),
            request_id: "ext-e2e-1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    let tok = enter_rep.session_token;
    assert_eq!(enter_rep.session_id, "ext-e2e-1");
    assert!(!tok.is_empty() && tok != enter_rep.session_id);

    let pub_id_spoof = rpc::ExternalSession {
        session_token: enter_rep.session_id.clone(),
    };
    assert_eq!(
        ext.enable(pub_id_spoof).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    let bad = rpc::ExternalSession {
        session_token: "wrong-token".into(),
    };
    assert_eq!(
        ext.enable(bad.clone()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        ext.heartbeat(bad.clone()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        ext.disable(bad.clone()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        ext.exit(bad).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    // Control stream with wrong token must return PermissionDenied and stop.
    let bad_stream = tokio_stream::iter(vec![rpc::ExternalFrame {
        session_token: "wrong-token".into(),
        sequence: 1,
        targets: Vec::new(),
        input_window: 0,
    }]);
    let mut ctrl_stream = ext.control(bad_stream).await.unwrap().into_inner();
    let err = ctrl_stream.message().await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);

    // Valid token allows 0-target heartbeat frame and rejects partial target vectors (e.g. len=3).
    let good = rpc::ExternalSession {
        session_token: tok.clone(),
    };
    let enabled = ext.enable(good.clone()).await.unwrap().into_inner();
    assert!(enabled.motor_output_enabled);
    let partial_stream = tokio_stream::iter(vec![
        rpc::ExternalFrame {
            session_token: tok.clone(),
            sequence: 1,
            targets: Vec::new(),
            input_window: 0,
        },
        rpc::ExternalFrame {
            session_token: tok,
            sequence: 2,
            targets: vec![rpc::ExternalJointCommand::default(); 3],
            input_window: 0,
        },
    ]);
    let mut partial_ctrl = ext.control(partial_stream).await.unwrap().into_inner();
    let hb_ack = partial_ctrl.message().await.unwrap().unwrap();
    assert!(hb_ack.active);
    let partial_err = partial_ctrl.message().await.unwrap_err();
    assert_eq!(partial_err.code(), tonic::Code::InvalidArgument);

    let exited = ext.exit(good).await.unwrap().into_inner();
    assert!(!exited.selected);
    assert!(!exited.motor_output_enabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_exposes_rt_alive_and_shutdown_returns_503_on_mutations() {
    let mut engine = BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    let shared = Arc::new(SharedBrain::new(engine));
    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router(shared.clone());
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });

    shared.mark_rt_tick(shared.now_us());
    let (code, body) = admin_http("GET", admin_addr, "/health", None).await;
    assert_eq!(code, 200);
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["rt_alive"], true);

    shared.begin_shutdown();
    let (mut_code, _) = admin_http(
        "POST",
        admin_addr,
        "/v1/policies/switch",
        Some(r#"{"target":"flat"}"#),
    )
    .await;
    assert_eq!(mut_code, 503);

    shared.mark_rt_exited();
    let (down_code, down_body) = admin_http("GET", admin_addr, "/health", None).await;
    assert_eq!(down_code, 503);
    let down_health: serde_json::Value = serde_json::from_str(&down_body).unwrap();
    assert_eq!(down_health["rt_alive"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn walk_checked_rejects_nan_and_grounded_and_release_verifies_token() {
    let mut engine = BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    let shared = Arc::new(SharedBrain::new(engine));
    let bs_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bs_addr = bs_listener.local_addr().unwrap();
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(bs_svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(bs_listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut ctrl = RobotControlClient::connect(format!("http://{bs_addr}"))
        .await
        .unwrap();
    let lease = ctrl
        .acquire_control(rpc::AcquireControlRequest {
            client_id: "owner-1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(lease.accepted);

    // Wrong caller token cannot release_control.
    let bad_rel = ctrl
        .release_control(rpc::ControlLeaseRequest {
            token: "wrong-caller".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(bad_rel.grpc_lease_active);

    // Non-finite velocity -> InvalidVector (1).
    let nan_ack = ctrl
        .walk_checked(rpc::WalkRequest {
            token: lease.token.clone(),
            sequence: 1,
            direction: Some(rpc::Vector3 {
                x: f64::NAN,
                y: 0.0,
                z: 0.0,
            }),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!nan_ack.accepted);
    assert_eq!(
        nan_ack.reason,
        rpc::CommandRejectReason::InvalidVector as i32
    );

    // Valid finite non-zero walk in Grounded -> FsmNotReady (3).
    let fsm_ack = ctrl
        .walk_checked(rpc::WalkRequest {
            token: lease.token.clone(),
            sequence: 2,
            direction: Some(rpc::Vector3 {
                x: 0.2,
                y: 0.0,
                z: 0.0,
            }),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!fsm_ack.accepted);
    assert_eq!(fsm_ack.reason, rpc::CommandRejectReason::FsmNotReady as i32);

    // True owner releases control.
    let ok_rel = ctrl
        .release_control(rpc::ControlLeaseRequest { token: lease.token })
        .await
        .unwrap()
        .into_inner();
    assert!(!ok_rel.grpc_lease_active);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_vbus_uses_pack_median_ignoring_single_stale_low_motor() {
    let mut engine = BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    let now_us = 10_000u64;
    let mut joints = [JointFeedback {
        vbus_v: 51.0,
        vbus_updated_us: now_us,
        temp_c: 28.0,
        last_seen_us: now_us,
        online: true,
        ..JointFeedback::default()
    }; NUM_JOINTS];
    joints[0].vbus_v = 9.5; // Single outlier motor
    engine.inject_sim_state(ProprioFrame {
        sequence: 1,
        monotonic_us: now_us,
        imu: ImuState {
            projected_gravity: [0.0, 0.0, -1.0],
            quat_wxyz: [1.0, 0.0, 0.0, 0.0],
            timestamp_us: now_us,
            online: true,
            ..ImuState::default()
        },
        joints,
    });

    let shared = Arc::new(SharedBrain::new(engine));
    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let router = build_hot_deploy_router(shared);
    tokio::spawn(async move {
        let _ = axum::serve(admin_listener, router).await;
    });

    let (code, body) = admin_http("GET", admin_addr, "/health", None).await;
    assert_eq!(code, 200);
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        (health["vbus_min_v"].as_f64().unwrap() - 51.0).abs() < 1e-4,
        "expected pack median 51.0V ignoring single 9.5V outlier, got {}",
        health["vbus_min_v"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_control_empty_token_and_walk_yunzhuo_preemption() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    engine.switch_profile("flat").unwrap();
    let mut now_us = 10_000u64;
    let mut frame = ProprioFrame {
        sequence: 1,
        monotonic_us: now_us,
        imu: ImuState {
            projected_gravity: [0.0, 0.0, -1.0],
            quat_wxyz: [1.0, 0.0, 0.0, 0.0],
            timestamp_us: now_us,
            online: true,
            ..ImuState::default()
        },
        joints: [JointFeedback {
            vbus_v: 51.0,
            vbus_updated_us: now_us,
            temp_c: 28.0,
            last_seen_us: now_us,
            online: true,
            ..JointFeedback::default()
        }; NUM_JOINTS],
    };
    engine.inject_sim_state(frame);
    engine.enable_motors().unwrap();
    for j in &mut frame.joints {
        j.status_code = 2;
    }
    engine.stand_up().unwrap();
    for _ in 0..800 {
        now_us += 5_000;
        frame.sequence += 1;
        frame.monotonic_us = now_us;
        frame.imu.timestamp_us = now_us;
        for j in &mut frame.joints {
            j.last_seen_us = now_us;
            j.vbus_updated_us = now_us;
        }
        engine.inject_sim_state(frame);
        engine.tick_200hz(now_us);
        if engine.status_snapshot(now_us).fsm_state == doso_core::FsmState::Standing {
            break;
        }
    }
    assert_eq!(
        engine.status_snapshot(now_us).fsm_state,
        doso_core::FsmState::Standing
    );

    let shared = Arc::new(SharedBrain::new(engine));
    let bs_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bs_addr = bs_listener.local_addr().unwrap();
    let bs_svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(bs_svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(bs_listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut ctrl = RobotControlClient::connect(format!("http://{bs_addr}"))
        .await
        .unwrap();

    // Empty client_id acquires "local-grpc@bsrl1", and empty token releases it cleanly.
    let lease = ctrl
        .acquire_control(rpc::AcquireControlRequest {
            client_id: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(lease.accepted);
    assert_eq!(lease.token, "local-grpc@bsrl1");
    let rel = ctrl
        .release_control(rpc::ControlLeaseRequest {
            token: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!rel.grpc_lease_active);

    // Preempt to YunZhuo on non-handstand policy ("flat"): gRPC walk() and walk_checked() must yield.
    {
        let t = shared.now_us();
        let mut guard = shared.lock_engine();
        guard.arbiter.preempt_yunzhuo(t);
        guard
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.7,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
    }
    ctrl.walk(rpc::Vector3 {
        x: -0.4,
        y: 0.2,
        z: 0.5,
    })
    .await
    .unwrap();
    assert!(
        (shared.lock_engine().walk_command().vx - 0.7).abs() < 1e-6,
        "non-handstand gRPC walk() must yield to YunZhuo"
    );
    let ack = ctrl
        .walk_checked(rpc::WalkRequest {
            token: "local-grpc@bsrl1".into(),
            sequence: 1,
            direction: Some(rpc::Vector3 {
                x: -0.4,
                y: 0.0,
                z: 0.0,
            }),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!ack.accepted);
    assert_eq!(ack.reason, rpc::CommandRejectReason::Preempted as i32);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_overwrite_active_refused_and_activation_failure_rolls_back_slot() {
    let tmp_dir = tempfile::tempdir().expect("temp packages dir");
    let src_pkgs = packages_root();

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &src_pkgs).expect("preload packages");
    engine.switch_profile("flat").unwrap();
    let active_name = engine.policies.active_name().to_string();

    let shared = Arc::new(SharedBrain::new(engine));
    let cfg = HotDeployConfig {
        packages_dir: Some(tmp_dir.path().to_path_buf()),
        admin_token: Some("tok".into()),
        ..HotDeployConfig::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_hot_deploy_router_with_config(shared.clone(), cfg);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let flat_dir = src_pkgs.join("thunder_flat_v1_0_0");
    let base_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
    let parsed_manifest = doso_policy::PolicyManifest::from_yaml_str(&base_yaml).unwrap();
    let onnx_b64 = B64.encode(std::fs::read(flat_dir.join(&parsed_manifest.model.file)).unwrap());
    let good_golden = std::fs::read_to_string(flat_dir.join("golden.json")).unwrap();

    // 1. Seed custom_v1 into custom_slot while Grounded and disabled.
    let yaml_v1 = base_yaml.replacen(
        &format!("name: {}", parsed_manifest.name),
        "name: custom_v1",
        1,
    );
    let payload_v1 = serde_json::json!({
        "manifest_yaml": yaml_v1,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "custom_slot",
        "shadow_frames": 0,
        "activate": true,
    })
    .to_string();
    let (c1, b1) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&payload_v1),
        Some("tok"),
    )
    .await;
    assert_eq!(c1, 200, "custom_v1 push failed: {b1}");

    // Switch back to flat so `active_name` is active and enable motors -> activate:false overwriting `active_name` must refuse.
    {
        let now = shared.now_us();
        let mut guard = shared.lock_engine();
        guard.switch_profile(&active_name).unwrap();
        guard.tick_200hz(now);
        guard.enable_motors().unwrap();
    }
    let overwrite_payload = serde_json::json!({
        "manifest_yaml": base_yaml,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "shadow_frames": 0,
        "activate": false,
    })
    .to_string();
    let (code_ow, body_ow) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&overwrite_payload),
        Some("tok"),
    )
    .await;
    assert_eq!(
        code_ow, 409,
        "activate:false overwriting active policy must fail: {body_ow}"
    );
    let v_ow: serde_json::Value = serde_json::from_str(&body_ow).unwrap();
    assert_eq!(v_ow["stage"], "safety_gate");

    // Pushing a new recovery policy (kind: recovery / slot: recovery) with activate:false while motors
    // are enabled must ALSO be blocked by safety_gate so live Recovery bindings are never mutated mid-motion.
    let yaml_rec_cand = base_yaml
        .replacen(
            &format!("name: {}", parsed_manifest.name),
            "name: recovery_unsafe_cand",
            1,
        )
        .replacen("kind: locomotion", "kind: recovery", 1);
    let rec_payload = serde_json::json!({
        "manifest_yaml": yaml_rec_cand,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "recovery",
        "shadow_frames": 0,
        "activate": false,
    })
    .to_string();
    let (code_rec, body_rec) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&rec_payload),
        Some("tok"),
    )
    .await;
    assert_eq!(
        code_rec, 409,
        "activate:false pushing recovery policy while motors enabled must fail: {body_rec}"
    );
    let v_rec: serde_json::Value = serde_json::from_str(&body_rec).unwrap();
    assert_eq!(v_rec["stage"], "safety_gate");

    // 2. Latch a safety fault while Grounded & disabled, then push a `kind: locomotion` candidate to
    //    `custom_slot` with `activate: true` -> passes safety_gate, fails switch_profile, and rolls back slot to `custom_v1`.
    {
        let now = shared.now_us();
        let mut guard = shared.lock_engine();
        let eng = &mut *guard;
        let p = *eng.latest_proprio();
        let mut nan_cmd = doso_core::MitCmd16::default();
        nan_cmd.0[0].q = f64::NAN;
        let _ = eng
            .safety
            .filter_and_dispatch(eng.hal.as_mut(), &p, now, None, &nan_cmd);
        assert!(!eng.safety.motor_output_enabled());
        assert!(eng.safety.latched_fault().is_some());
    }
    let yaml_v2 = base_yaml.replacen(
        &format!("name: {}", parsed_manifest.name),
        "name: custom_v2",
        1,
    );
    let payload_v2 = serde_json::json!({
        "manifest_yaml": yaml_v2,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "custom_slot",
        "shadow_frames": 0,
        "activate": true,
    })
    .to_string();
    let (c2, b2) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&payload_v2),
        Some("tok"),
    )
    .await;
    assert_eq!(
        c2, 409,
        "latched fault must fail switch_profile during activate: {b2}"
    );
    let v2: serde_json::Value = serde_json::from_str(&b2).unwrap();
    assert_eq!(v2["stage"], "activate");
    {
        let guard = shared.lock_engine();
        assert_eq!(
            guard
                .policies
                .slots()
                .get("custom_slot")
                .map(String::as_str),
            Some("custom_v1")
        );
        assert!(guard.policies.get("custom_v1").is_some());
        assert!(guard.policies.get("custom_v2").is_none());
    }

    // 3. Clear latched fault, then push a `kind: custom` policy with `activate: true` -> binds slot & succeeds (200)
    //    without touching the active locomotion profile.
    {
        shared.lock_engine().clear_motor_fault().unwrap();
    }
    let yaml_custom = base_yaml
        .replacen(
            &format!("name: {}", parsed_manifest.name),
            "name: custom_non_loco",
            1,
        )
        .replacen("kind: locomotion", "kind: custom", 1);
    let payload_custom = serde_json::json!({
        "manifest_yaml": yaml_custom,
        "onnx_base64": onnx_b64,
        "golden_json": good_golden,
        "slot": "backflip",
        "shadow_frames": 0,
        "activate": true,
    })
    .to_string();
    let (c3, b3) = admin_http_with_auth(
        "POST",
        addr,
        "/v1/policies/push",
        Some(&payload_custom),
        Some("tok"),
    )
    .await;
    assert_eq!(
        c3, 200,
        "custom policy push with activate:true must succeed: {b3}"
    );
    {
        let guard = shared.lock_engine();
        assert_eq!(
            guard.policies.slots().get("backflip").map(String::as_str),
            Some("custom_non_loco")
        );
        assert_eq!(guard.policies.active_name(), active_name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_status_grpc_serves_readonly_queries_and_rejects_mutations() {
    let mut engine = BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
    preload_packages(&mut engine, &packages_root()).expect("preload baseline packages");
    let gestures_dir = packages_root()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("data")
        .join("gestures");
    preload_gestures(&mut engine, Some(&gestures_dir), None, None);

    let shared = Arc::new(SharedBrain::new(engine));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = Arc::new(LocalStatusGrpcServer { shared });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });

    let mut client = RobotControlClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    assert_eq!(
        client
            .get_voltage(())
            .await
            .unwrap()
            .into_inner()
            .values
            .len(),
        NUM_JOINTS
    );
    assert_eq!(
        client
            .get_motor_status(())
            .await
            .unwrap()
            .into_inner()
            .motors
            .len(),
        NUM_JOINTS
    );
    assert!(
        client
            .list_gestures(())
            .await
            .unwrap()
            .into_inner()
            .gestures
            .len()
            >= 30
    );
    assert!(client
        .get_params(())
        .await
        .unwrap()
        .into_inner()
        .robot
        .is_some());
    assert_eq!(
        client
            .play_gesture(rpc::GestureRequest {
                name: "play_bow".into()
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
}

#[test]
fn proprio_snapshot_ring_concurrent_publish_and_read() {
    use doso_brainstem::brainstem_grpc::ProprioSnapshotRing;

    let ring = Arc::new(ProprioSnapshotRing::new(ProprioFrame::default()));
    assert!(ring.read_latest().is_none());

    let done = Arc::new(AtomicBool::new(false));
    let ring_w = Arc::clone(&ring);
    let done_w = Arc::clone(&done);
    let writer = std::thread::spawn(move || {
        for seq in 1..=10_000u64 {
            let mut f = ProprioFrame {
                sequence: seq,
                monotonic_us: seq * 5_000,
                ..ProprioFrame::default()
            };
            for (i, j) in f.joints.iter_mut().enumerate() {
                j.q = seq as f64 + i as f64 * 0.01;
            }
            ring_w.publish(f);
        }
        done_w.store(true, Ordering::Release);
    });

    let mut prev_seq = 0u64;
    while !done.load(Ordering::Acquire) {
        if let Some(f) = ring.read_latest() {
            assert!(f.sequence >= prev_seq);
            assert_eq!(f.monotonic_us, f.sequence * 5_000);
            for (i, j) in f.joints.iter().enumerate() {
                assert!((j.q - (f.sequence as f64 + i as f64 * 0.01)).abs() < 1e-9);
            }
            prev_seq = f.sequence;
        }
    }
    writer.join().unwrap();
    let final_frame = ring.read_latest().expect("final snapshot present");
    assert_eq!(final_frame.sequence, 10_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_disable_smoothly_sits_down_when_upright_and_disables_immediately_when_grounded() {
    use doso_core::FsmState;

    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload baseline packages");
    let shared = Arc::new(SharedBrain::new(engine));
    let mut now_us = shared.now_us();
    {
        let mut g = shared.lock_engine();
        g.tick_200hz(now_us);
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = RobotControlClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    // 1. Enable & StandUp via gRPC -> Standing
    client.enable(()).await.unwrap();
    client.stand_up(()).await.unwrap();
    {
        let mut g = shared.lock_engine();
        for _ in 0..160 {
            for _ in 0..4 {
                now_us += 5_000;
                g.tick_200hz(now_us);
            }
        }
        assert_eq!(g.status_snapshot(now_us).fsm_state, FsmState::Standing);
        assert!(g.safety.motor_output_enabled());
    }

    // 2. Calling gRPC Disable while Standing must NOT drop motors immediately — must smoothly SitDown first!
    client.disable(()).await.unwrap();
    {
        let g = shared.lock_engine();
        let st = g.status_snapshot(now_us);
        assert_eq!(
            st.fsm_state,
            FsmState::Transitioning,
            "gRPC Disable while Standing must enter smooth SitDown instead of cutting motors"
        );
        assert!(st.motor_output_enabled);
        assert!(g.pending_disable_after_sit());
    }

    // Drive SitDown ticks to completion -> Grounded & motors automatically disabled!
    {
        let mut g = shared.lock_engine();
        for _ in 0..200 {
            for _ in 0..4 {
                now_us += 5_000;
                g.tick_200hz(now_us);
            }
            let st = g.status_snapshot(now_us);
            if st.fsm_state == FsmState::Grounded && !st.motor_output_enabled {
                break;
            }
        }
        let st = g.status_snapshot(now_us);
        assert_eq!(st.fsm_state, FsmState::Grounded);
        assert!(!st.motor_output_enabled);
    }

    // 3. Calling gRPC Disable when already Grounded disables motors immediately!
    client.enable(()).await.unwrap();
    assert!(shared.lock_engine().safety.motor_output_enabled());
    client.disable(()).await.unwrap();
    assert!(!shared.lock_engine().safety.motor_output_enabled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_status_rpcs_do_not_block_on_engine_mutex() {
    let mut engine = BrainEngine::new(Box::new(BenchNullHal::new(false)), SafetyConfig::default());
    preload_packages(&mut engine, &packages_root()).expect("preload baseline packages");
    let shared = Arc::new(SharedBrain::new(engine));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut client = RobotControlClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    // Populate cached state with non-default speed mode and active gRPC lease.
    client
        .set_speed_mode(rpc::SpeedModeRequest {
            mode: rpc::SpeedMode::High as i32,
        })
        .await
        .unwrap();
    let lease = client
        .acquire_control(rpc::AcquireControlRequest {
            client_id: "lockfree-reader-test".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(lease.accepted);

    // Hold Mutex<BrainEngine> from a dedicated thread while serving read-only gRPC queries.
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let lock_shared = shared.clone();
    let locker = std::thread::spawn(move || {
        let _held_guard = lock_shared.lock_engine();
        let _ = locked_tx.send(());
        let _ = release_rx.recv();
    });
    locked_rx.await.unwrap();
    assert!(
        shared.engine.try_lock().is_err(),
        "engine mutex must be held by background thread during lock-free RPC check"
    );

    let timeout = Duration::from_millis(500);
    let ctrl_status = tokio::time::timeout(timeout, client.get_control_status(()))
        .await
        .expect("get_control_status timed out while engine mutex held")
        .unwrap()
        .into_inner();
    assert!(ctrl_status.grpc_lease_active);
    assert_eq!(ctrl_status.owner, doso_core::ControlOwner::Grpc as i32);

    let cms_state = tokio::time::timeout(timeout, client.get_cms_state(()))
        .await
        .expect("get_cms_state timed out while engine mutex held")
        .unwrap()
        .into_inner();
    assert_eq!(cms_state.kind, rpc::CmsStateKind::Grounded as i32);

    let speed_mode = tokio::time::timeout(timeout, client.get_speed_mode(()))
        .await
        .expect("get_speed_mode timed out while engine mutex held")
        .unwrap()
        .into_inner();
    assert_eq!(speed_mode.mode, rpc::SpeedMode::High as i32);

    let body_height = tokio::time::timeout(timeout, client.get_body_height_status(()))
        .await
        .expect("get_body_height_status timed out while engine mutex held")
        .unwrap()
        .into_inner();
    assert!(!body_height.supported);

    let _ = release_tx.send(());
    locker.join().unwrap();

    // Verify dynamic lease expiry recomputation works lock-free past grpc_lease_expires_us
    // and clears stale owner identity & sequence alongside lease_remaining_ms.
    let cached = shared.read_status_lockfree(shared.now_us());
    assert!(cached.grpc_lease_expires_us > 0);
    assert_eq!(cached.source_owner, doso_core::ControlOwner::Grpc);
    assert!(!cached.source_owner_id.is_empty());
    let expired = shared.read_status_lockfree(cached.grpc_lease_expires_us);
    assert!(!expired.grpc_lease_active);
    assert_eq!(expired.lease_remaining_ms, 0);
    assert_eq!(expired.source_owner, doso_core::ControlOwner::None);
    assert!(expired.source_owner_id.is_empty());
    assert_eq!(expired.last_accepted_sequence, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_walk_rpc_acquires_expiring_lease_and_respects_active_grpc_owner() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    preload_packages(&mut engine, &packages_root()).expect("preload packages");
    engine.enable_motors().unwrap();
    engine.stand_up().unwrap();
    let mut now = 0u64;
    for _ in 0..700 {
        now += 5_000;
        engine.tick_200hz(now);
    }
    assert_eq!(
        engine.status_snapshot(now).fsm_state,
        doso_core::FsmState::Standing
    );

    let shared = Arc::new(SharedBrain::new(engine));
    let svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(25)).await;

    let mut ctrl = rpc::robot_control_client::RobotControlClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    // 1. Non-zero legacy walk() acquires a gRPC lease so disconnect/crash expires cleanly.
    ctrl.walk(rpc::Vector3 {
        x: 0.6,
        y: 0.0,
        z: 0.0,
    })
    .await
    .unwrap();
    {
        let guard = shared.lock_engine();
        assert_eq!(guard.arbiter.owner(), doso_core::ControlOwner::Grpc);
        assert_eq!(guard.arbiter.owner_id(), "legacy-walk@grpc");
        assert!((guard.walk_command().vx - 0.6).abs() < 1e-6);
    }

    // 2. Expiring that lease zeroes walk_command on next tick.
    {
        let mut guard = shared.lock_engine();
        let exp = guard.arbiter.lease_expires_us();
        guard.tick_200hz(exp + 5_000);
        assert_eq!(guard.arbiter.owner(), doso_core::ControlOwner::None);
        assert!(guard.walk_command().vx.abs() < 1e-6);
    }

    // 3. When another gRPC principal holds the exclusive lease, non-zero legacy walk() is rejected,
    //    while zero-velocity stop walk(0,0,0) remains allowed.
    let lease = ctrl
        .acquire_control(rpc::AcquireControlRequest {
            client_id: "operator-g20".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(lease.accepted);
    let err = ctrl
        .walk(rpc::Vector3 {
            x: 0.5,
            y: 0.0,
            z: 0.0,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);

    ctrl.walk(rpc::Vector3 {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    })
    .await
    .expect("zero-velocity stop must always be permitted");
}

#[tokio::test]
async fn grpc_and_http_speed_limit_scale_sync_and_clamp_end_to_end() {
    let mut engine = BrainEngine::new(
        Box::new(BenchNullHal::new(true)),
        SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        },
    );
    let pkg_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("models")
        .join("packages");
    let stairs_pkg =
        doso_policy::LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_stairs_v0_0_13"))
            .unwrap();
    engine.register_policy(stairs_pkg, Some("stairs")).unwrap();
    engine.switch_profile("stairs").unwrap();
    let shared = Arc::new(SharedBrain::new(engine));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = Arc::new(BrainstemGrpcServer {
        shared: shared.clone(),
    });
    let _srv = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(RobotControlServer::from_arc(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    let mut ctrl = RobotControlClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    // 1. GetSpeedMode returns speed limit headers for stairs Normal (1.0 / high 3.8 / scale 1.0).
    let resp0 = ctrl.get_speed_mode(()).await.unwrap();
    assert_eq!(resp0.get_ref().mode, rpc::SpeedMode::Normal as i32);
    assert_eq!(
        resp0
            .metadata()
            .get(doso_brainstem::brainstem_grpc::SPEED_SCALE_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1.0000")
    );
    assert_eq!(
        resp0
            .metadata()
            .get(doso_brainstem::brainstem_grpc::NORMAL_VX_MAX_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1.0000")
    );
    assert_eq!(
        resp0
            .metadata()
            .get(doso_brainstem::brainstem_grpc::HIGH_VX_MAX_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("3.8000")
    );

    // 2. SetSpeedMode(High) with x-doso-speed-scale=0.50 sets both mode and scale and returns headers.
    let mut req = tonic::Request::new(rpc::SpeedModeRequest {
        mode: rpc::SpeedMode::High as i32,
    });
    req.metadata_mut().insert(
        doso_brainstem::brainstem_grpc::SPEED_SCALE_HEADER,
        "0.50".parse().unwrap(),
    );
    let set_resp = ctrl.set_speed_mode(req).await.unwrap();
    assert_eq!(
        set_resp
            .metadata()
            .get(doso_brainstem::brainstem_grpc::SPEED_SCALE_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("0.5000")
    );
    assert_eq!(
        set_resp
            .metadata()
            .get(doso_brainstem::brainstem_grpc::EFFECTIVE_VX_MAX_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1.9000")
    );

    // 3. Legacy SetSpeedMode(Normal) without scale header preserves existing 0.50 scale.
    let set_normal = ctrl
        .set_speed_mode(rpc::SpeedModeRequest {
            mode: rpc::SpeedMode::Normal as i32,
        })
        .await
        .unwrap();
    assert_eq!(
        set_normal
            .metadata()
            .get(doso_brainstem::brainstem_grpc::SPEED_SCALE_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("0.5000")
    );
    assert_eq!(
        set_normal
            .metadata()
            .get(doso_brainstem::brainstem_grpc::EFFECTIVE_VX_MAX_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("0.5000")
    );

    // 4. Out-of-range x-doso-speed-scale header is rejected with InvalidArgument.
    let mut bad_req = tonic::Request::new(rpc::SpeedModeRequest {
        mode: rpc::SpeedMode::Normal as i32,
    });
    bad_req.metadata_mut().insert(
        doso_brainstem::brainstem_grpc::SPEED_SCALE_HEADER,
        "0.05".parse().unwrap(),
    );
    let err = ctrl.set_speed_mode(bad_req).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}
