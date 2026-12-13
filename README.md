# DOSO Brainstem

单进程、硬实时、声明式策略热部署的四足轮腿机器人主控运行时（全面取代旧版 Dart Brainstem）。

> 历史 Dart v2 代码已完整归档于不可变标签 [`v2.2.0-dart-final`](../../tree/v2.2.0-dart-final)（以及 `archive/dart-bodyheightctrl`、`archive/dart-sync-w5-recovery`）。

## 架构与目录（扁平两层 Rust Workspace）

```text
brainstem/
├── Cargo.toml                  # Rust Workspace (thin-LTO + strip release)
├── core/                       # L0 (doso-core) 16 轴运动学、FSM、控制租约仲裁
├── hal/                        # L1 (doso-hal) SocketCAN RS04/RS02、Hi91 IMU、云卓、Bench/Replay
├── safety/                     # L2 (doso-safety) #![forbid(unsafe_code)] 唯一硬件下发门控
├── policy/                     # L3 (doso-policy) blocks.rs 积木总表、预绑零分配 ORT、Golden/Shadow
├── brain/                      # L4 (doso-brain) 200Hz/50Hz 主控、动作库、站高、11 阶段跌倒恢复
├── brainstem/                  # (doso-brainstem) 单进程服务 (:5052 / :5054 / :13145 / :13146 / SHM)
├── cli/                        # (doso-cli) 策略校验、热推送与一键回滚 CLI
├── data/gestures/              # 35 套 Thunder V4 站姿稀疏关键帧动作库 (library.json + index.json)
├── deploy/                     # 板端 /opt/doso + /etc/doso + Core 4-5 硬实时配置
├── models/packages/            # 10 套声明式策略包（统一命名 <robot>_<slot>_vX_Y_Z，详见 models/README.md）
└── tools/export_doso_policy.py # 一条命令自动嗅探 ONNX -> 生成 Golden -> 零重启热推送
```

## 核心特性

- **单进程全栈 Rust**：集成 `:5052`（DOSO-SDK Base Gateway）、`:5054`（策略热部署与 `/health` OTA 健康门禁）、`:13145`（兼容 gRPC）、`:13146`（只读状态给 `doso-cloud-link`）、`/dev/shm/doso_proprio_v1`（`MAP_POPULATE + mlock` 无锁共享内存）与 AskMe 语音代理。
- **硬实时确定性**：`mlockall` + 主控线程 `SCHED_FIFO 80` + `clock_nanosleep(TIMER_ABSTIME)` + 预绑零分配 `OrtValue`；无锁 Shadow 评估不阻塞 200Hz 主控环。
- **零重启毫秒级热推策略**：热推模型经 SHA-256 + Golden（`< 1e-4`）+ 50 帧影子试跑后原子生效并落盘持久化，支持一键回滚。

## 策略槽位与命名规范

所有上线策略包统一采用 **`<robot>_<slot>_v<major>_<minor>_<patch>`** 命名（全小写、下划线分隔）：

- **四处一致**：`models/packages/<name>/` 目录名、`policy.yaml` 的 `name` 字段、`models/operator_modes.json` 映射值、Channel B OTA 包名（`doso-policy-<name>-<tag>.tar.gz`）必须完全相同。
- **去掉训练尾巴**：包名只保留机型、槽位与三段语义版本号，不拼接训练步数（如 `m1500`、`model89999`）、日期或超参代号（如 `exactsym_wkd16`）；训练溯源、指标与变更说明统一写在 `policy.yaml` 的 `description` 字段。
- **语义版本约定**：`major` = 架构或动作形态大改，`minor` = 新增能力或观测/控制接口扩展，`patch` = 同架构重训与参数调优。
- **上层只认槽位**：App、云端、语音和遥控器统一通过槽位名切模，策略升版不破坏外部接口。

| 槽位 (`slot`) | 当前策略包 | 用途 |
| :--- | :--- | :--- |
| `flat` | `thunder_flat_v1_0_0` | 平地行走 |
| `stairs` *(默认)* | `thunder_stairs_v0_0_13` | 盲走全地形 / 梯中 180° 与边走边转 / 急停零踏步（`v0.0.13l m1501`） |
| `platform` | `thunder_platform_v2_8_0` | `0.2–1.2 m` 高台攀爬与下台（`v0.4.6 m2001`） |
| `handstand` | `thunder_handstand_v3_0_0` | 倒立与旋转 |
| `broadjump` | `thunder_broadjump_v0_0_19` | 原地 360° 摇杆定向跳（30 A / 900 W） |
| `runjump` | *(已下线，待 `v0.0.20` 重训)* | `thunder_runjump_v0_0_19` 因落地后姿态锁定失控已移除，详见 [失败记录池 FC-2026-12-13-001](docs/failure_pool/FC-2026-12-13-001_thunder_runjump_v0_0_19_post_jump_lockin.md) |
| `elbow` | `thunder_elbow_v0_6_5` | 全肘姿（`>>`）0.43 m 全地形盲走（`v0.6.5 m1501`） |
| `height` | `thunder_height_v1_0_0` | 站高无级调节（`0.15–0.44057 m`） |
| `backflip` | `thunder_backflip_v5_1_0` | 原地后空翻（宽落地修复版） |
| `recovery` | `thunder_recovery_v0_0_13` | 全姿态全地形跌倒自恢复（L2R 轮辅助 + 坡道/台阶制动） |

## 构建与测试

```bash
export CYCLONEDDS_ROOT=off
export ONNXRUNTIME_DLL_PATH=/path/to/libonnxruntime.so

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## 硬件与电机装调测试（`doso-cli hw`）

```bash
# 1. 拉起 4 路 1Mbps SocketCAN + 绑定 /dev/imu 与 /dev/yunzhuo
sudo python3 deploy/can-up.py
sudo bash deploy/setup-udev.sh --list

# 2. 扫全总线（含出厂默认 ID 127）、改电机 ID（防冲突 + MCU 校验 + 写后验证）
doso-cli hw scan --bus can0
doso-cli hw set-id --bus can0 --from 127 --to 1

# 3. 16 电机 Ping（MCU_ID / 固件版本 / 上报 Hz / Vbus / 故障详情 + 无上报自动诊断）与参数读写/清故障
doso-cli hw ping
doso-cli hw param --bus can0 --id 1 get all
doso-cli hw param --bus can0 --id 1 set zero_sta 1 --save
doso-cli hw clear-fault
doso-cli hw voltage
doso-cli hw joints --count 10
doso-cli hw verify-legs          # 失能状态下手动扳腿核对 FR/FL/RR/RL 线序
doso-cli hw imu
doso-cli hw remote

# 4. 悬空带限幅与安全锁单轴/轮毂测试（必须显式确认已悬空，结束自动失能）
doso-cli hw wheel-test --leg fr --dq 2.0 --kd 0.5 --i-confirm-robot-is-suspended
doso-cli hw joint-jog --joint 0 --delta-rad 0.12 --i-confirm-robot-is-suspended

# 5. 整机 16 电机标零（48 帧三阶段：SetZero + zero_sta=1 [-pi..pi] + SaveData 落盘 + 写后回读核对）
doso-cli hw set-zero --i-confirm-calibrate-zero
```

## 一条命令热推新模型

```bash
python tools/export_doso_policy.py deploy ./new_model.onnx \
  --preset flat_53d \
  --joint-order thunder_leg_major \
  --admin-url http://192.168.66.13:5054 \
  --slot flat --shadow-frames 50 --activate
```
