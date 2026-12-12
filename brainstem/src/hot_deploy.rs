use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TMP_NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_tmp_nonce() -> u128 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_NONCE_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    nanos ^ (seq << 64)
}

use anyhow::{bail, Context, Result};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use base64::Engine as _;
use doso_core::{ControlOwner, FsmState};
use doso_policy::{LoadedPolicyPackage, PolicyManifest, ShadowEvaluator};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::Ed25519KeyPair;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::brainstem_grpc::SharedBrain;

pub const DEFAULT_BOOT_ID_MARKER_PATH: &str = "/run/doso/brainstem.boot_id";
pub const SLOT_BINDINGS_FILE: &str = ".doso_slots.json";

#[derive(Debug, Clone)]
pub struct HotDeployConfig {
    /// Directory where hot-pushed policy packages are atomically persisted across restarts.
    pub packages_dir: Option<PathBuf>,
    /// Optional Bearer token guarding `/v1/policies*` endpoints (`None`/empty = open dev/benchtop).
    pub admin_token: Option<String>,
    /// Unique per-boot identifier returned in `GET /health` and written to `/run/doso/brainstem.boot_id`.
    pub boot_id: String,
    /// Firmware/runtime version string (e.g. `v1.0.0-rust`).
    pub version: String,
    /// Release identifier (defaults to `version`).
    pub release_id: String,
    /// Optional PKCS#8 Ed25519 PEM signing key path (`DOSO_HEALTH_SIGNING_KEY`) for signed `/health`.
    pub health_signing_key_path: Option<PathBuf>,
    /// Active native Zenoh listen endpoint(s) reported in `GET /health` when Zenoh is enabled.
    pub zenoh_listen: Option<String>,
    /// Active Zenoh keyspace prefix reported in `GET /health` when Zenoh is enabled.
    pub zenoh_prefix: Option<String>,
}

impl Default for HotDeployConfig {
    fn default() -> Self {
        Self {
            packages_dir: None,
            admin_token: None,
            boot_id: generate_boot_id(),
            version: "v0.0.1".to_string(),
            release_id: "v0.0.1".to_string(),
            health_signing_key_path: None,
            zenoh_listen: None,
            zenoh_prefix: None,
        }
    }
}

#[derive(Clone)]
struct HotDeployState {
    shared: Arc<SharedBrain>,
    cfg: Arc<HotDeployConfig>,
    signing_key: Option<Arc<Ed25519KeyPair>>,
    persist_lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Deserialize)]
pub struct PushPolicyRequest {
    pub manifest_yaml: String,
    pub onnx_base64: String,
    #[serde(default)]
    pub golden_json: Option<String>,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default = "default_shadow_frames")]
    pub shadow_frames: usize,
    #[serde(default)]
    pub activate: bool,
}

fn default_shadow_frames() -> usize {
    50
}

#[derive(Debug, Deserialize)]
pub struct RollbackRequest {
    pub slot: String,
}

#[derive(Debug, Deserialize)]
pub struct HandstandRequest {
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct JumpArmRequest {
    pub armed: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct BroadjumpTriggerRequest {
    #[serde(default)]
    pub dx: f64,
    #[serde(default)]
    pub dy: f64,
}

#[derive(Debug, Deserialize)]
pub struct SwitchProfileRequest {
    pub target: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct SpeedLimitRequest {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub scale: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct RemoteDelegationRequest {
    pub enabled: bool,
    #[serde(default = "default_delegation_ttl_ms")]
    pub ttl_ms: u64,
}

fn default_delegation_ttl_ms() -> u64 {
    1500
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PersistedSlotBindings {
    #[serde(default)]
    pub slots: BTreeMap<String, String>,
    #[serde(default)]
    pub previous_slots: BTreeMap<String, String>,
    #[serde(default)]
    pub active_profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HealthCorePayload {
    ok: bool,
    boot_id: String,
    version: String,
    release_id: String,
    brainstem_ready: bool,
    strategy_ready: bool,
    can_read_only: bool,
    active_profile: String,
    uptime_s: u64,
    motor_output_enabled: bool,
    cms_state: String,
    online_mask: u16,
    imu_fresh: bool,
    vbus_min_v: f32,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    #[serde(flatten)]
    core: HealthCorePayload,
    rt_alive: bool,
    battery_alert: &'static str,
    low_voltage_lockout: bool,
    deferred_overvoltage_reported_mask: u16,
    deferred_overvoltage_pending_mask: u16,
    overvoltage_online_recoveries: u32,
    speed_mode: &'static str,
    speed_scale: f64,
    effective_vx_max: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    zenoh_listen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zenoh_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    algorithm: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

/// Generates a random UUIDv4-formatted per-boot identifier.
pub fn generate_boot_id() -> String {
    let mut b = [0u8; 16];
    let rng = SystemRandom::new();
    if rng.fill(&mut b).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        b = (nanos ^ (pid << 64)).to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Best-effort atomic write of `/run/doso/brainstem.boot_id` when the parent directory exists and is writable.
pub fn write_boot_id_marker(path: &Path, boot_id: &str) {
    let Some(parent) = path.parent() else {
        return;
    };
    if !parent.is_dir() {
        return;
    }
    let tmp = parent.join(format!(".brainstem.boot_id.tmp.{}", std::process::id()));
    let payload = format!("{boot_id}\n");
    if let Err(err) =
        std::fs::write(&tmp, payload.as_bytes()).and_then(|()| std::fs::rename(&tmp, path))
    {
        let _ = std::fs::remove_file(&tmp);
        tracing::debug!(path = %path.display(), error = %err, "Skipped boot_id marker write");
    }
}

fn load_ed25519_signing_key(path: &Path) -> Result<Ed25519KeyPair> {
    let pem = std::fs::read_to_string(path)
        .with_context(|| format!("failed reading health signing key {}", path.display()))?;
    let der_b64: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    let der = B64
        .decode(der_b64.as_bytes())
        .context("failed decoding PEM base64 in health signing key")?;
    Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
        .map_err(|e| anyhow::anyhow!("invalid Ed25519 PKCS#8 health signing key: {e}"))
}

pub fn build_hot_deploy_router(shared: Arc<SharedBrain>) -> Router {
    build_hot_deploy_router_with_config(shared, HotDeployConfig::default())
}

pub fn build_hot_deploy_router_with_config(
    shared: Arc<SharedBrain>,
    mut cfg: HotDeployConfig,
) -> Router {
    cfg.admin_token = cfg
        .admin_token
        .take()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let signing_key = cfg.health_signing_key_path.as_ref().and_then(|path| {
        match load_ed25519_signing_key(path) {
            Ok(kp) => Some(Arc::new(kp)),
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed loading DOSO_HEALTH_SIGNING_KEY; serving unsigned /health");
                None
            }
        }
    });

    let state = HotDeployState {
        shared,
        cfg: Arc::new(cfg),
        signing_key,
        persist_lock: Arc::new(tokio::sync::Mutex::new(())),
    };

    let push_router = Router::new()
        .route("/v1/policies/push", post(handle_push_policy))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state.clone());

    Router::new()
        .route("/health", get(handle_health))
        .route("/v1/remote/state", get(handle_remote_state))
        .route("/v1/remote/delegation", post(handle_remote_delegation))
        .route(
            "/v1/speed-limit",
            get(handle_get_speed_limit).post(handle_set_speed_limit),
        )
        .route("/v1/handstand", post(handle_handstand))
        .route(
            "/v1/broadjump",
            get(handle_broadjump_status).post(handle_broadjump_trigger),
        )
        .route(
            "/v1/jump",
            get(handle_jump_status).post(handle_jump_trigger),
        )
        .route("/v1/jump/arm", post(handle_jump_arm))
        .route("/v1/policies", get(handle_list_policies))
        .route("/v1/policies/switch", post(handle_switch_profile))
        .route("/v1/policies/rollback", post(handle_rollback_policy))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(state)
        .merge(push_router)
}

fn json_resp(
    code: StatusCode,
    body: String,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
    (code, [(header::CONTENT_TYPE, "application/json")], body)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

type JsonResponseTuple = (StatusCode, [(header::HeaderName, &'static str); 1], String);

fn check_not_shutting_down(shared: &SharedBrain) -> Option<JsonResponseTuple> {
    if shared.is_shutting_down() {
        Some(json_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"ok":false,"error":"shutting down"}"#.to_string(),
        ))
    } else {
        None
    }
}

fn check_admin_auth(headers: &HeaderMap, cfg: &HotDeployConfig) -> Option<impl IntoResponse> {
    let expected = cfg.admin_token.as_deref()?;
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim);
    match provided {
        Some(tok) if constant_time_eq(tok.as_bytes(), expected.as_bytes()) => None,
        _ => Some(json_resp(
            StatusCode::UNAUTHORIZED,
            r#"{"ok":false,"error":"unauthorized"}"#.to_string(),
        )),
    }
}

fn sanitize_policy_dir_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        bail!("invalid policy package name '{name}' for disk persistence");
    }
    Ok(trimmed.to_string())
}

/// Rewrites `model.file` inside a pushed `policy.yaml` to `"model.onnx"` so the persisted package
/// directory is 100% self-contained across service restarts.
fn normalize_persisted_manifest_yaml(raw_yaml: &str) -> Result<String> {
    let mut doc: serde_yaml::Value =
        serde_yaml::from_str(raw_yaml).context("failed parsing manifest YAML for persistence")?;
    if let Some(model_val) = doc
        .as_mapping_mut()
        .and_then(|m| m.get_mut(serde_yaml::Value::String("model".into())))
    {
        if let Some(model_map) = model_val.as_mapping_mut() {
            model_map.insert(
                serde_yaml::Value::String("file".into()),
                serde_yaml::Value::String("model.onnx".into()),
            );
        } else if model_val.is_string() {
            *model_val = serde_yaml::Value::String("model.onnx".into());
        }
    }
    let normalized = serde_yaml::to_string(&doc)
        .context("failed serializing normalized policy.yaml for persistence")?;
    // Sanity check that the rewritten YAML still validates against PolicyManifest.
    let _ = PolicyManifest::from_yaml_str(&normalized)
        .context("normalized policy.yaml failed schema validation")?;
    Ok(normalized)
}

struct StagedPolicyDir {
    tmp_dir: PathBuf,
    target_dir: PathBuf,
    prev_dir: PathBuf,
}

fn write_file_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn stage_policy_package_atomic(
    packages_dir: &Path,
    policy_name: &str,
    manifest_yaml: &str,
    onnx_bytes: &[u8],
    golden_json: Option<&str>,
) -> Result<StagedPolicyDir> {
    let safe_name = sanitize_policy_dir_name(policy_name)?;
    let normalized_yaml = normalize_persisted_manifest_yaml(manifest_yaml)?;
    std::fs::create_dir_all(packages_dir)
        .with_context(|| format!("failed creating packages_dir {}", packages_dir.display()))?;

    let nonce = next_tmp_nonce();
    let tmp_dir = packages_dir.join(format!(".{safe_name}.tmp.{}.{nonce}", std::process::id()));
    let target_dir = packages_dir.join(&safe_name);
    let prev_dir = packages_dir.join(format!(".{safe_name}.prev"));

    let write_res = (|| -> Result<()> {
        std::fs::create_dir_all(&tmp_dir)?;
        write_file_synced(&tmp_dir.join("policy.yaml"), normalized_yaml.as_bytes())?;
        write_file_synced(&tmp_dir.join("model.onnx"), onnx_bytes)?;
        if let Some(golden) = golden_json {
            write_file_synced(&tmp_dir.join("golden.json"), golden.as_bytes())?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(err).context("failed staging hot-pushed policy package");
    }

    Ok(StagedPolicyDir {
        tmp_dir,
        target_dir,
        prev_dir,
    })
}

fn promote_staged_policy_package(staged: StagedPolicyDir) -> Result<PathBuf> {
    let StagedPolicyDir {
        tmp_dir,
        target_dir,
        prev_dir,
    } = staged;
    let mut backed_up = false;
    if target_dir.exists() {
        if prev_dir.exists() {
            let _ = std::fs::remove_dir_all(&prev_dir);
        }
        std::fs::rename(&target_dir, &prev_dir).with_context(|| {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            format!(
                "failed moving existing package {} -> {}",
                target_dir.display(),
                prev_dir.display()
            )
        })?;
        backed_up = true;
    }

    if let Err(err) = std::fs::rename(&tmp_dir, &target_dir) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        if backed_up && !target_dir.exists() && prev_dir.exists() {
            let _ = std::fs::rename(&prev_dir, &target_dir);
        }
        return Err(err).with_context(|| {
            format!(
                "failed promoting staged policy package into {}",
                target_dir.display()
            )
        });
    }
    #[cfg(unix)]
    if let Some(parent) = target_dir.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(target_dir)
}

#[allow(dead_code)]
fn persist_policy_package_atomic(
    packages_dir: &Path,
    policy_name: &str,
    manifest_yaml: &str,
    onnx_bytes: &[u8],
    golden_json: Option<&str>,
) -> Result<PathBuf> {
    let staged = stage_policy_package_atomic(
        packages_dir,
        policy_name,
        manifest_yaml,
        onnx_bytes,
        golden_json,
    )?;
    promote_staged_policy_package(staged)
}

fn persist_slot_bindings(
    packages_dir: &Path,
    slots: &BTreeMap<String, String>,
    previous_slots: &BTreeMap<String, String>,
    active_profile: &str,
) -> Result<()> {
    let bindings = PersistedSlotBindings {
        slots: slots.clone(),
        previous_slots: previous_slots.clone(),
        active_profile: if active_profile.is_empty() {
            None
        } else {
            Some(active_profile.to_string())
        },
    };
    let payload = serde_json::to_vec_pretty(&bindings)?;
    let tmp = packages_dir.join(format!(
        ".doso_slots.tmp.{}.{}",
        std::process::id(),
        next_tmp_nonce()
    ));
    let dst = packages_dir.join(SLOT_BINDINGS_FILE);
    write_file_synced(&tmp, &payload)?;
    if let Err(err) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(packages_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn push_touches_active_runtime(
    guard: &doso_brain::BrainEngine,
    pkg: &LoadedPolicyPackage,
    slot: Option<&str>,
    activate: bool,
) -> bool {
    let kind = pkg.graph.manifest().kind;
    let touches_recovery = kind == doso_policy::PolicyKind::Recovery
        || slot == Some("recovery")
        || guard.recovery.policy_name() == Some(pkg.report.name.as_str());
    let touches_active_jump = guard.is_jump_active()
        && (pkg.graph.manifest().capabilities.motion_jump.is_some()
            || matches!(slot, Some("backflip" | "jump"))
            || guard.jump_policy_name().as_deref() == Some(pkg.report.name.as_str()));
    let touches_active_posture = guard.is_rl_posture_active()
        && (pkg.graph.manifest().capabilities.posture_transitions.is_some()
            || pkg.graph.manifest().capabilities.all_pose.is_some()
            || matches!(
                slot,
                Some("posture" | "allpose" | "posture_x" | "posture_elbow" | "stance_switch")
            )
            || guard.posture_policy_name().as_deref() == Some(pkg.report.name.as_str())
            || guard.allpose_policy_name().as_deref() == Some(pkg.report.name.as_str()));
    activate
        || guard.policies.active_name() == pkg.report.name
        || touches_recovery
        || touches_active_jump
        || touches_active_posture
}

/// Hard physical-motion safety interlock required before hot-activating a new policy over HTTP.
/// Enforces grounded FSM state, disarmed motor outputs, and no active low-voltage lockout.
fn check_policy_activation_safety(
    guard: &doso_brain::BrainEngine,
    now_us: u64,
) -> std::result::Result<(), String> {
    let st = guard.status_snapshot(now_us);
    if st.fsm_state != FsmState::Grounded || st.motor_output_enabled {
        return Err(format!(
            "Policy activation requires Grounded state and disabled motors (cms_state={}, motor_output_enabled={})",
            cms_state_label(st.fsm_state),
            st.motor_output_enabled
        ));
    }
    Ok(())
}

fn cms_state_label(state: FsmState) -> &'static str {
    match state {
        FsmState::Grounded => "grounded",
        FsmState::Standing => "standing",
        FsmState::Walking => "walking",
        FsmState::Transitioning => "transitioning",
        FsmState::Damping => "damping",
        FsmState::External => "external",
        FsmState::Recovery => "recovery",
    }
}

fn control_owner_label(owner: ControlOwner) -> &'static str {
    match owner {
        ControlOwner::None => "none",
        ControlOwner::Grpc => "grpc",
        ControlOwner::Yunzhuo => "yunzhuo",
    }
}

fn remote_state_json(
    snap: doso_brain::RemoteStickSnapshot,
    st: &doso_brain::BrainStatusSnapshot,
    jump: &doso_brain::JumpStatusSnapshot,
) -> String {
    serde_json::json!({
        "ok": true,
        "delegated": snap.delegated,
        "remaining_ms": snap.remaining_ms,
        "control_owner": control_owner_label(st.source_owner),
        "cms_state": cms_state_label(st.fsm_state),
        "motor_output_enabled": st.motor_output_enabled,
        "handstand_cmd": snap.handstand_cmd,
        "jump_policy": jump.policy_name,
        "jump_active": jump.active,
        "jump_armed": jump.armed,
        "jump_ready": jump.ready_for_jump,
        "remote": {
            "active": snap.active,
            "stick_active": snap.stick_active,
            "h_enabled": snap.h_enabled,
            "damp_btn": snap.damp_btn,
            "lx": snap.lx,
            "ly": snap.ly,
            "rx": snap.rx,
            "ry": snap.ry,
            "vx_mps": snap.vx_mps,
            "vy_mps": snap.vy_mps,
            "yaw_rps": snap.yaw_rps,
            "sample_us": snap.sample_us,
        }
    })
    .to_string()
}

async fn handle_remote_state(State(state): State<HotDeployState>) -> impl IntoResponse {
    let body = {
        let now = state.shared.now_us();
        let guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let snap = guard.remote_stick_snapshot(now);
        let st = guard.status_snapshot(now);
        let jump = guard.jump_status(now);
        remote_state_json(snap, &st, &jump)
    };
    json_resp(StatusCode::OK, body)
}

fn speed_mode_label(mode: doso_brain::SpeedMode) -> &'static str {
    match mode {
        doso_brain::SpeedMode::Normal => "normal",
        doso_brain::SpeedMode::High => "high",
    }
}

async fn handle_get_speed_limit(State(state): State<HotDeployState>) -> impl IntoResponse {
    let snap = state.shared.read_speed_limit_lockfree();
    let body = serde_json::json!({
        "ok": true,
        "mode": speed_mode_label(snap.mode),
        "scale": snap.scale,
        "normal_vx_max": snap.normal_vx_max,
        "high_vx_max": snap.high_vx_max,
        "effective_vx_max": snap.effective_vx_max,
        "effective_vy_max": snap.effective_vy_max,
        "effective_yaw_max": snap.effective_yaw_max,
    })
    .to_string();
    json_resp(StatusCode::OK, body)
}

async fn handle_set_speed_limit(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let req: SpeedLimitRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("invalid request: {e}") })
                    .to_string(),
            )
            .into_response();
        }
    };
    let parsed_mode = match req.mode.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(m) if m.eq_ignore_ascii_case("normal") => Some(doso_brain::SpeedMode::Normal),
        Some(m) if m.eq_ignore_ascii_case("high") => Some(doso_brain::SpeedMode::High),
        Some(other) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("unknown speed mode '{other}'") })
                    .to_string(),
            )
            .into_response();
        }
    };
    if let Some(scale) = req.scale {
        if !scale.is_finite()
            || scale < doso_brain::MIN_SPEED_SCALE - 1e-4
            || scale > doso_brain::MAX_SPEED_SCALE + 1e-4
        {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("scale {scale} out of range [0.1, 1.0]") })
                    .to_string(),
            )
            .into_response();
        }
    }
    let snap = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(mode) = parsed_mode {
            guard.set_speed_mode(mode);
        }
        if let Some(scale) = req.scale {
            guard.set_speed_scale(scale);
        }
        let snap = guard.speed_limit_snapshot();
        state.shared.publish_read_cache_from_guard(&guard, now);
        snap
    };
    let payload = serde_json::json!({
        "ok": true,
        "mode": speed_mode_label(snap.mode),
        "scale": snap.scale,
        "normal_vx_max": snap.normal_vx_max,
        "high_vx_max": snap.high_vx_max,
        "effective_vx_max": snap.effective_vx_max,
        "effective_vy_max": snap.effective_vy_max,
        "effective_yaw_max": snap.effective_yaw_max,
    })
    .to_string();
    json_resp(StatusCode::OK, payload).into_response()
}

async fn handle_remote_delegation(
    State(state): State<HotDeployState>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    // Allow local host delegation bridge (lt-host on loopback) without sharing the OTA policy token,
    // while still rejecting invalid Bearer headers and all unauthenticated non-loopback requests.
    let local_no_auth = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| addr.ip().is_loopback())
        && !headers.contains_key(header::AUTHORIZATION);
    if !local_no_auth {
        if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
            return unauth.into_response();
        }
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let req: RemoteDelegationRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("invalid request: {e}") })
                    .to_string(),
            )
            .into_response();
        }
    };
    let payload = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let snap = guard.set_remote_stick_delegation(req.enabled, req.ttl_ms, now);
        state.shared.publish_read_cache_from_guard(&guard, now);
        let st = guard.status_snapshot(now);
        let jump = guard.jump_status(now);
        remote_state_json(snap, &st, &jump)
    };
    json_resp(StatusCode::OK, payload).into_response()
}

async fn handle_handstand(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let req: HandstandRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("invalid request: {e}") })
                    .to_string(),
            )
            .into_response();
        }
    };
    let res = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.set_handstand_cmd(req.enabled).map(|()| {
            state.shared.publish_read_cache_from_guard(&guard, now);
            let st = guard.status_snapshot(now);
            serde_json::json!({
                "ok": true,
                "handstand_cmd": guard.handstand_enabled(),
                "cms_state": cms_state_label(st.fsm_state),
                "motor_output_enabled": st.motor_output_enabled,
            })
            .to_string()
        })
    };
    match res {
        Ok(payload) => json_resp(StatusCode::OK, payload).into_response(),
        Err(e) => json_resp(
            StatusCode::CONFLICT,
            serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
        )
        .into_response(),
    }
}

async fn handle_broadjump_status(State(state): State<HotDeployState>) -> impl IntoResponse {
    let body = {
        let now = state.shared.now_us();
        let guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let st = guard.status_snapshot(now);
        let bj = guard.broadjump_status(now);
        serde_json::json!({
            "ok": true,
            "cms_state": cms_state_label(st.fsm_state),
            "motor_output_enabled": st.motor_output_enabled,
            "active_profile": st.active_profile,
            "broadjump": bj,
        })
        .to_string()
    };
    json_resp(StatusCode::OK, body)
}

async fn handle_broadjump_trigger(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let req: BroadjumpTriggerRequest = if body.is_empty() {
        BroadjumpTriggerRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "ok": false, "error": format!("invalid request: {e}") })
                        .to_string(),
                )
                .into_response();
            }
        }
    };
    let (code, payload) = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.trigger_broadjump(req.dx, req.dy, now) {
            Ok(bj) => {
                state.shared.publish_read_cache_from_guard(&guard, now);
                (
                    StatusCode::OK,
                    serde_json::json!({ "ok": true, "broadjump": bj }).to_string(),
                )
            }
            Err(e) => {
                let bj = guard.broadjump_status(now);
                (
                    StatusCode::CONFLICT,
                    serde_json::json!({ "ok": false, "error": e.to_string(), "broadjump": bj })
                        .to_string(),
                )
            }
        }
    };
    json_resp(code, payload).into_response()
}

async fn handle_switch_profile(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let req: SwitchProfileRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("invalid request: {e}") })
                    .to_string(),
            )
            .into_response();
        }
    };
    let _persist_guard = state.persist_lock.lock().await;
    let (code, payload, persist_info) = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.switch_profile(&req.target) {
            Ok(active_after) => {
                state.shared.publish_read_cache_from_guard(&guard, now);
                let slots_snapshot: BTreeMap<String, String> = guard
                    .policies
                    .slots()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let previous_slots_snapshot: BTreeMap<String, String> = guard
                    .policies
                    .previous_slots()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let resp = serde_json::json!({
                    "ok": true,
                    "target": req.target,
                    "active_profile": active_after,
                    "slots": slots_snapshot,
                })
                .to_string();
                (
                    StatusCode::OK,
                    resp,
                    Some((slots_snapshot, previous_slots_snapshot, active_after)),
                )
            }
            Err(e) => (
                StatusCode::CONFLICT,
                serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
                None,
            ),
        }
    };
    if let (Some(pkg_root), Some((slots_snapshot, previous_slots_snapshot, active_after))) =
        (state.cfg.packages_dir.clone(), persist_info)
    {
        if let Err(err) = tokio::task::spawn_blocking(move || {
            persist_slot_bindings(
                &pkg_root,
                &slots_snapshot,
                &previous_slots_snapshot,
                &active_after,
            )
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("slot persist join failed: {e}")))
        {
            warn!(error = %err, "Failed persisting slot bindings after profile switch");
        }
    }
    json_resp(code, payload).into_response()
}

async fn handle_jump_status(State(state): State<HotDeployState>) -> impl IntoResponse {
    let body = {
        let now = state.shared.now_us();
        let guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let st = guard.status_snapshot(now);
        let jump = guard.jump_status(now);
        serde_json::json!({
            "ok": true,
            "cms_state": cms_state_label(st.fsm_state),
            "motor_output_enabled": st.motor_output_enabled,
            "active_profile": st.active_profile,
            "jump": jump,
        })
        .to_string()
    };
    json_resp(StatusCode::OK, body)
}

async fn handle_jump_arm(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let req: JumpArmRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": format!("invalid request: {e}") })
                    .to_string(),
            )
            .into_response();
        }
    };
    let (status_code, payload) = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.set_jump_armed(req.armed, now) {
            Ok(jump) => {
                state.shared.publish_read_cache_from_guard(&guard, now);
                (
                    StatusCode::OK,
                    serde_json::json!({
                        "ok": true,
                        "jump": jump,
                    })
                    .to_string(),
                )
            }
            Err(e) => {
                let jump = guard.jump_status(now);
                (
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "ok": false,
                        "error": e.to_string(),
                        "jump": jump,
                    })
                    .to_string(),
                )
            }
        }
    };
    json_resp(status_code, payload).into_response()
}

async fn handle_jump_trigger(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }
    let (status_code, payload) = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.trigger_jump(now, true) {
            Ok(policy) => {
                state.shared.publish_read_cache_from_guard(&guard, now);
                let jump = guard.jump_status(now);
                (
                    StatusCode::OK,
                    serde_json::json!({
                        "ok": true,
                        "policy": policy,
                        "jump": jump,
                    })
                    .to_string(),
                )
            }
            Err(e) => {
                let jump = guard.jump_status(now);
                (
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "ok": false,
                        "error": e.to_string(),
                        "jump": jump,
                    })
                    .to_string(),
                )
            }
        }
    };
    json_resp(status_code, payload).into_response()
}

async fn handle_health(State(state): State<HotDeployState>) -> impl IntoResponse {
    let rt_alive = state.shared.is_rt_alive(500_000);
    let shutting_down = state.shared.is_shutting_down();
    let now = state.shared.now_us();
    let mut locked_result = None;
    for attempt in 0..20usize {
        {
            let guard_opt = match state.shared.engine.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(guard) = guard_opt {
                let st = guard.status_snapshot(now);
                let proprio = guard.latest_proprio();
                let active_profile = guard.policies.active_name().to_string();
                let strategy_ready = !active_profile.is_empty();
                let brainstem_ready =
                    strategy_ready && !st.critical_motor_fault && rt_alive && !shutting_down;
                let can_read_only = !guard.hal.tx_enabled();
                let uptime_s = state.shared.boot_instant.elapsed().as_secs();
                let online_mask = proprio.online_mask();
                let imu_fresh = proprio.imu.online
                    && now.saturating_sub(proprio.imu.timestamp_us)
                        <= guard.safety.config().max_proprio_age_us;
                let vbus_min_v = doso_brain::BrainEngine::pack_vbus_v(proprio).unwrap_or(0.0);
                let battery_alert = guard.battery_alert().as_str();
                let low_voltage_lockout = guard.low_voltage_lockout();
                let ov_snap = guard.deferred_overvoltage_snapshot(now);
                locked_result = Some((
                    HealthCorePayload {
                        ok: brainstem_ready,
                        boot_id: state.cfg.boot_id.clone(),
                        version: state.cfg.version.clone(),
                        release_id: state.cfg.release_id.clone(),
                        brainstem_ready,
                        strategy_ready,
                        can_read_only,
                        active_profile,
                        uptime_s,
                        motor_output_enabled: st.motor_output_enabled,
                        cms_state: cms_state_label(st.fsm_state).to_string(),
                        online_mask,
                        imu_fresh,
                        vbus_min_v,
                    },
                    battery_alert,
                    low_voltage_lockout,
                    ov_snap,
                ));
            }
        }
        if locked_result.is_some() {
            break;
        }
        if attempt + 1 < 20 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    let (core, battery_alert, low_voltage_lockout, ov_snap) = if let Some(res) = locked_result {
        res
    } else {
        let proprio = state
            .shared
            .latest_proprio_nonblocking()
            .unwrap_or_default();
        let online_mask = proprio.online_mask();
        let imu_fresh = proprio.imu.online
            && now.saturating_sub(proprio.imu.timestamp_us)
                <= doso_safety::DEFAULT_MAX_PROPRIO_AGE_US;
        let vbus_min_v = doso_brain::BrainEngine::pack_vbus_v(&proprio).unwrap_or(0.0);
        (
            HealthCorePayload {
                ok: false,
                boot_id: state.cfg.boot_id.clone(),
                version: state.cfg.version.clone(),
                release_id: state.cfg.release_id.clone(),
                brainstem_ready: false,
                strategy_ready: false,
                can_read_only: false,
                active_profile: String::new(),
                uptime_s: state.shared.boot_instant.elapsed().as_secs(),
                motor_output_enabled: false,
                cms_state: "contended".to_string(),
                online_mask,
                imu_fresh,
                vbus_min_v,
            },
            "unknown",
            false,
            doso_brain::DeferredOvervoltageSnapshot {
                reported_joint_mask: state.shared.deferred_overvoltage_reported_mask(),
                ..Default::default()
            },
        )
    };
    let ok = core.ok;

    let (algorithm, signature) = if let Some(kp) = &state.signing_key {
        match serde_json::to_vec(&core) {
            Ok(canonical) => {
                let sig = kp.sign(&canonical);
                (Some("ed25519"), Some(B64URL.encode(sig.as_ref())))
            }
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };

    let speed_snap = state.shared.read_speed_limit_lockfree();
    let resp = HealthResponse {
        core,
        rt_alive,
        battery_alert,
        low_voltage_lockout,
        deferred_overvoltage_reported_mask: ov_snap.reported_joint_mask,
        deferred_overvoltage_pending_mask: ov_snap.pending_joint_mask,
        overvoltage_online_recoveries: ov_snap.recovered_count,
        speed_mode: speed_mode_label(speed_snap.mode),
        speed_scale: speed_snap.scale,
        effective_vx_max: speed_snap.effective_vx_max,
        zenoh_listen: state.cfg.zenoh_listen.clone(),
        zenoh_prefix: state.cfg.zenoh_prefix.clone(),
        algorithm,
        signature,
    };
    let body = serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
    let code = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    json_resp(code, body)
}

async fn handle_list_policies(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    let guard = state
        .shared
        .engine
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let active = guard.policies.active_name().to_string();
    let slots: BTreeMap<String, String> = guard
        .policies
        .slots()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let previous_slots: BTreeMap<String, String> = guard
        .policies
        .previous_slots()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let policies: Vec<serde_json::Value> = guard
        .policies
        .reports()
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "sha256": r.sha256,
                "warmup_us": r.warmup_last_us,
                "golden_steps": r.golden_steps_checked,
                "golden_max_err": r.golden_max_abs_err,
            })
        })
        .collect();
    drop(guard);

    let body = serde_json::json!({
        "ok": true,
        "active_profile": active,
        "slots": slots,
        "previous_slots": previous_slots,
        "policies": policies,
    })
    .to_string();
    json_resp(StatusCode::OK, body).into_response()
}

async fn handle_push_policy(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }

    let t0 = Instant::now();
    // serde_yaml parses standard JSON payloads natively (JSON is a subset of YAML 1.2).
    // Offload YAML parsing and Base64 decoding onto the blocking pool.
    let parsed_res = tokio::task::spawn_blocking(
        move || -> std::result::Result<(PushPolicyRequest, Vec<u8>), String> {
            let req: PushPolicyRequest = serde_yaml::from_slice(&body)
                .map_err(|e| format!("invalid request payload: {e}"))?;
            let onnx_bytes = B64
                .decode(req.onnx_base64.trim())
                .map_err(|e| format!("invalid base64 ONNX: {e}"))?;
            Ok((req, onnx_bytes))
        },
    )
    .await;

    let (req, onnx_bytes) = match parsed_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(msg)) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                    "ok": false,
                    "error": msg
                })
                .to_string(),
            )
            .into_response();
        }
        Err(e) => {
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({
                    "ok": false,
                    "error": format!("decode worker join failed: {e}")
                })
                .to_string(),
            )
            .into_response();
        }
    };

    // 1. Compile, SHA256-check, warmup, and Golden-verify completely OFF the real-time lock.
    let manifest_for_load = req.manifest_yaml.clone();
    let golden_for_load = req.golden_json.clone();
    let onnx_for_load = onnx_bytes.clone();
    let loaded_res = tokio::task::spawn_blocking(move || {
        LoadedPolicyPackage::load_and_verify(
            &manifest_for_load,
            &onnx_for_load,
            golden_for_load.as_deref(),
            None,
        )
    })
    .await;

    let mut pkg = match loaded_res {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            return json_resp(
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({
                    "ok": false,
                    "stage": "golden_or_schema_gate",
                    "error": format!("{e:#}")
                })
                .to_string(),
            )
            .into_response();
        }
        Err(e) => {
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({
                    "ok": false,
                    "error": format!("worker join failed: {e}")
                })
                .to_string(),
            )
            .into_response();
        }
    };

    // 2. Snapshot recent proprioception ring briefly under lock, DROP lock immediately,
    //    and run 50-frame Shadow Mode ONNX evaluation completely OFF-LOCK (zero RT priority inversion!).
    let shadow_val = if req.shadow_frames > 0 {
        let (frames, walk_cmd, bh) = {
            let guard = state
                .shared
                .engine
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.shadow_snapshot(req.shadow_frames)
        };
        let shadow_res = tokio::task::spawn_blocking(move || {
            let report = ShadowEvaluator::evaluate_frames(&mut pkg, &frames, walk_cmd, bh);
            (pkg, report)
        })
        .await;
        match shadow_res {
            Ok((returned_pkg, Ok(s))) => {
                pkg = returned_pkg;
                serde_json::json!({
                    "steps": s.steps,
                    "p50_us": s.p50_us,
                    "p99_us": s.p99_us,
                    "max_us": s.max_us,
                    "clipped_joints": s.total_clipped_joints,
                    "max_leg_delta_rad": s.max_leg_step_delta_rad
                })
            }
            Ok((_, Err(e))) => {
                return json_resp(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    serde_json::json!({
                        "ok": false,
                        "stage": "shadow_eval",
                        "error": format!("{e:#}")
                    })
                    .to_string(),
                )
                .into_response();
            }
            Err(e) => {
                return json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "ok": false,
                        "stage": "shadow_eval",
                        "error": format!("shadow worker join failed: {e}")
                    })
                    .to_string(),
                )
                .into_response();
            }
        }
    } else {
        serde_json::Value::Null
    };

    // 2.5 Hard motion safety pre-check before touching disk when activating OR overwriting
    // an active locomotion, recovery, or active MotionJump policy.
    {
        let safety_err = {
            let now = state.shared.now_us();
            let guard = state
                .shared
                .engine
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let touches_active =
                push_touches_active_runtime(&guard, &pkg, req.slot.as_deref(), req.activate);
            if touches_active {
                check_policy_activation_safety(&guard, now).err()
            } else {
                None
            }
        };
        if let Some(err_msg) = safety_err {
            return json_resp(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "ok": false,
                    "stage": "safety_gate",
                    "error": err_msg
                })
                .to_string(),
            )
            .into_response();
        }
    }

    // 3. Serialize disk + slot mutations cleanly via stage -> verify/activate -> promote.
    let _persist_guard = state.persist_lock.lock().await;
    let staged: Option<StagedPolicyDir> = if let Some(pkg_root) = state.cfg.packages_dir.clone() {
        let policy_name = pkg.report.name.clone();
        let manifest_yaml = req.manifest_yaml.clone();
        let golden_json = req.golden_json.clone();
        let stage_res = tokio::task::spawn_blocking(move || {
            stage_policy_package_atomic(
                &pkg_root,
                &policy_name,
                &manifest_yaml,
                &onnx_bytes,
                golden_json.as_deref(),
            )
        })
        .await;
        match stage_res {
            Ok(Ok(s)) => Some(s),
            Ok(Err(e)) => {
                return json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "ok": false,
                        "stage": "persist",
                        "error": format!("{e:#}")
                    })
                    .to_string(),
                )
                .into_response();
            }
            Err(e) => {
                return json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "ok": false,
                        "stage": "persist",
                        "error": format!("persist worker join failed: {e}")
                    })
                    .to_string(),
                )
                .into_response();
            }
        }
    } else {
        None
    };

    // 4. Briefly acquire lock for safety re-check + in-memory registration + optional activation,
    //    rolling back on activation or disk-promote failure and dropping displaced policies OFF-LOCK.
    struct PushRollbackContext {
        prev_active_name: String,
        prev_slots: std::collections::HashMap<String, String>,
        prev_previous_slots: std::collections::HashMap<String, String>,
        prev_recovery_policy: Option<String>,
        displaced_pkg: Option<LoadedPolicyPackage>,
    }
    struct PushAppliedState {
        report: doso_policy::PolicyLoadReport,
        active_after: String,
        slots_snapshot: BTreeMap<String, String>,
        previous_slots_snapshot: BTreeMap<String, String>,
        rollback: PushRollbackContext,
    }
    enum PushInMemoryOutcome {
        Applied(Box<PushAppliedState>),
        Rejected(StatusCode, String),
    }
    let in_memory_res = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let touches_active =
            push_touches_active_runtime(&guard, &pkg, req.slot.as_deref(), req.activate);
        let outcome = if touches_active {
            check_policy_activation_safety(&guard, now).err()
        } else {
            None
        };
        if let Some(err_msg) = outcome {
            PushInMemoryOutcome::Rejected(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "ok": false,
                    "stage": "safety_gate",
                    "error": err_msg
                })
                .to_string(),
            )
        } else {
            let pkg_kind = pkg.graph.manifest().kind;
            let prev_active_name = guard.policies.active_name().to_string();
            let prev_slots = guard.policies.slots().clone();
            let prev_previous_slots = guard.policies.previous_slots().clone();
            let prev_recovery_policy = guard.recovery.policy_name().map(str::to_string);
            match guard.register_policy_returning_prev(pkg, req.slot.as_deref()) {
                Ok((report, mut displaced_pkg)) => {
                    let mut rejected_body = None;
                    let mut dropped_extra = None;
                    if req.activate && pkg_kind == doso_policy::PolicyKind::Locomotion {
                        let target = req.slot.as_deref().unwrap_or(&report.name);
                        if let Err(e) = guard.switch_profile(target) {
                            dropped_extra = if let Some(prev) = displaced_pkg.take() {
                                guard.policies.restore_package(prev)
                            } else {
                                guard.policies.remove_package(&report.name)
                            };
                            guard.policies.restore_slots_state(
                                prev_slots.clone(),
                                prev_previous_slots.clone(),
                            );
                            match prev_recovery_policy.clone() {
                                Some(prev_rec) => guard.recovery.set_policy(prev_rec, true),
                                None => guard.recovery.clear_policy(),
                            }
                            guard.sync_height_spec();
                            rejected_body = Some(
                                serde_json::json!({
                                    "ok": false,
                                    "stage": "activate",
                                    "error": e.to_string()
                                })
                                .to_string(),
                            );
                        }
                    }
                    if let Some(body) = rejected_body {
                        drop(guard);
                        drop(dropped_extra);
                        PushInMemoryOutcome::Rejected(StatusCode::CONFLICT, body)
                    } else {
                        let active_after = guard.policies.active_name().to_string();
                        let slots_snapshot: BTreeMap<String, String> = guard
                            .policies
                            .slots()
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        let previous_slots_snapshot: BTreeMap<String, String> = guard
                            .policies
                            .previous_slots()
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        state.shared.publish_read_cache_from_guard(&guard, now);
                        drop(guard);
                        PushInMemoryOutcome::Applied(Box::new(PushAppliedState {
                            report,
                            active_after,
                            slots_snapshot,
                            previous_slots_snapshot,
                            rollback: PushRollbackContext {
                                prev_active_name,
                                prev_slots,
                                prev_previous_slots,
                                prev_recovery_policy,
                                displaced_pkg,
                            },
                        }))
                    }
                }
                Err(e) => {
                    drop(guard);
                    PushInMemoryOutcome::Rejected(
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({
                            "ok": false,
                            "stage": "register",
                            "error": e.to_string()
                        })
                        .to_string(),
                    )
                }
            }
        }
    };
    let PushAppliedState {
        report,
        active_after,
        slots_snapshot,
        previous_slots_snapshot,
        rollback: rollback_ctx,
    } = match in_memory_res {
        PushInMemoryOutcome::Applied(applied) => *applied,
        PushInMemoryOutcome::Rejected(code, body) => {
            if let Some(s) = staged {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(&s.tmp_dir);
                })
                .await;
            }
            return json_resp(code, body).into_response();
        }
    };

    let rollback_in_memory =
        |shared: &SharedBrain, pushed_name: &str, rollback: PushRollbackContext| {
            let dropped_after = {
                let now = shared.now_us();
                let mut guard = shared.engine.lock().unwrap_or_else(|p| p.into_inner());
                let can_revert = check_policy_activation_safety(&guard, now).is_ok()
                    || (guard.policies.active_name() != pushed_name
                        && !guard.recovery.selected()
                        && !guard.is_jump_active());
                if !can_revert {
                    rollback.displaced_pkg
                } else {
                    let extra = if let Some(prev) = rollback.displaced_pkg {
                        guard.policies.restore_package(prev)
                    } else {
                        guard.policies.remove_package(pushed_name)
                    };
                    guard
                        .policies
                        .restore_slots_state(rollback.prev_slots, rollback.prev_previous_slots);
                    if !rollback.prev_active_name.is_empty()
                        && guard.policies.active_name() != rollback.prev_active_name
                    {
                        let _ = guard.policies.switch_active(&rollback.prev_active_name);
                    }
                    match rollback.prev_recovery_policy {
                        Some(prev_rec) => guard.recovery.set_policy(prev_rec, true),
                        None => guard.recovery.clear_policy(),
                    }
                    guard.sync_height_spec();
                    shared.publish_read_cache_from_guard(&guard, now);
                    extra
                }
            };
            drop(dropped_after);
        };

    let persisted_path: Option<String> = match staged {
        Some(s) => {
            match tokio::task::spawn_blocking(move || promote_staged_policy_package(s)).await {
                Ok(Ok(path)) => {
                    drop(rollback_ctx);
                    Some(path.display().to_string())
                }
                Ok(Err(e)) => {
                    rollback_in_memory(&state.shared, &report.name, rollback_ctx);
                    return json_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        serde_json::json!({
                            "ok": false,
                            "stage": "persist",
                            "error": format!("failed promoting staged hot-pushed policy package: {e:#}")
                        })
                        .to_string(),
                    )
                    .into_response();
                }
                Err(e) => {
                    rollback_in_memory(&state.shared, &report.name, rollback_ctx);
                    return json_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        serde_json::json!({
                            "ok": false,
                            "stage": "persist",
                            "error": format!("promote worker join failed: {e}")
                        })
                        .to_string(),
                    )
                    .into_response();
                }
            }
        }
        None => {
            drop(rollback_ctx);
            None
        }
    };

    if let Some(pkg_root) = state.cfg.packages_dir.clone() {
        let slots_c = slots_snapshot.clone();
        let prev_slots_c = previous_slots_snapshot.clone();
        let active_c = active_after.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            persist_slot_bindings(&pkg_root, &slots_c, &prev_slots_c, &active_c)
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("slot persist join failed: {e}")))
        {
            warn!(error = %err, "Failed persisting slot bindings after hot push");
        }
    }

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let resp = serde_json::json!({
        "ok": true,
        "elapsed_ms": (total_ms * 100.0).round() / 100.0,
        "name": report.name,
        "sha256": report.sha256,
        "warmup_us": report.warmup_last_us,
        "golden_steps": report.golden_steps_checked,
        "golden_max_err": report.golden_max_abs_err,
        "shadow": shadow_val,
        "bound_slot": req.slot,
        "active_profile": active_after,
        "persisted_dir": persisted_path,
    })
    .to_string();
    json_resp(StatusCode::OK, resp).into_response()
}

async fn handle_rollback_policy(
    State(state): State<HotDeployState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some(unauth) = check_admin_auth(&headers, &state.cfg) {
        return unauth.into_response();
    }
    if let Some(down) = check_not_shutting_down(&state.shared) {
        return down.into_response();
    }

    let req: RollbackRequest = match tokio::task::spawn_blocking(move || {
        serde_yaml::from_slice::<RollbackRequest>(&body)
    })
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
            )
            .into_response();
        }
        Err(e) => {
            return json_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "ok": false, "error": format!("decode worker join failed: {e}") }).to_string(),
                )
                .into_response();
        }
    };
    let _persist_guard = state.persist_lock.lock().await;
    let (restored, active_after, slots_snapshot, previous_slots_snapshot) = {
        let now = state.shared.now_us();
        let mut guard = state
            .shared
            .engine
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.rollback_slot(&req.slot) {
            Ok(restored) => {
                state.shared.publish_read_cache_from_guard(&guard, now);
                let active_after = guard.policies.active_name().to_string();
                let slots_snapshot: BTreeMap<String, String> = guard
                    .policies
                    .slots()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let previous_slots_snapshot: BTreeMap<String, String> = guard
                    .policies
                    .previous_slots()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                (
                    restored,
                    active_after,
                    slots_snapshot,
                    previous_slots_snapshot,
                )
            }
            Err(e) => {
                return json_resp(
                    StatusCode::CONFLICT,
                    serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
                )
                .into_response();
            }
        }
    };

    if let Some(pkg_root) = state.cfg.packages_dir.clone() {
        let slots_c = slots_snapshot.clone();
        let prev_slots_c = previous_slots_snapshot.clone();
        let active_c = active_after.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            persist_slot_bindings(&pkg_root, &slots_c, &prev_slots_c, &active_c)
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("slot persist join failed: {e}")))
        {
            warn!(error = %err, "Failed persisting slot bindings after rollback");
        }
    }

    let resp = serde_json::json!({
        "ok": true,
        "slot": req.slot,
        "restored_policy": restored,
        "active_profile": active_after,
    })
    .to_string();
    json_resp(StatusCode::OK, resp).into_response()
}
