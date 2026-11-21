# Brainstem 架构与板 A 数据字典（Thunder 16 轴轮足主线）

> 更新日期：2026-11-21 · 适用对象：RDK S100 运控板 A（`thunder` / `thunder_brain`，基线 `31af705-step1.3+`）  
> 相关总纲：见 `DOSO-SDK/docs/architecture.md` 与 `DOSO-SDK/docs/architecture-v3-dds-migration.md`

---

## 一、 运控板 A 的核心定位与演进边界

`brainstem` 是机器狗本体硬件与实时运动的**唯一物理持有者（Sole Hardware Owner）**，运行于隔离 CPU 核心（`Core 4-5`，`Nice=-20`，无桌面服务争抢）：

- **物理独占边界**：只有 `thunder` 进程打开 4 路 SocketCAN（`can0..can3` @ 1 Mbps）、Hi91 串口 IMU（`100Hz`）和 YUNZHUO 串口遥控器；上层 `LingTu`、`DOSO-SDK`、Gateway 与云端严禁直接打开 CAN 或串口设备。
- **双平面演进路线**：
  1. **机内 / 板间通信（板 A ↔ 板 B `LingTu`）**：从当前的 `:13145` gRPC 中转逐步过渡为原生 **CycloneDDS（`rt/imu/raw`、`rt/robot/joint_states`、`rt/driver/*`）**，通过板 A 的原子快照采样器（`ProprioceptiveSampler`）消除逐电机碎包。
  2. **对外 / 客户通信（`DOSO-SDK`）**：保持 **gRPC/Protobuf** 对外暴露（无线/App 统一经板 B `:5052`；本地开发经统一机器人客户端 `RobotClient`），不在 Wi-Fi 上裸跑 DDS 多播。

---

## 二、 仓库模块分类（保留 / 可选默认关闭 / 历史归档）

当前工作区包含 11 个有效工程包及若干历史模块：

| 分类 | 包 / 目录 | 状态与职责说明 |
| :--- | :--- | :--- |
| **现行生产核心（板 A 必选）** | `thunder` | 主程序（`bin/thunder.dart`）、硬件驱动（`RealJoint`/`RealImu`/`RealController`）、`ControlArbiter`、`UnifiedCmsServer`、`:13146` `LocalStatusService`、原子遥测 `ProprioceptiveSampler` |
| **现行生产核心（纯逻辑）** | `thunder_brain` | 无硬件/无网络依赖的状态机（`Zero`/`Grounded`/`Standing`/`Walking`/`Damping`/`Transitioning`）、`Brain` 50Hz ONNX 推理调度、手势库 |
| **现行底层依赖** | `robo_device`、`robo_device_proto`、`pcan`、`serial_port`、`protoframe` | 4 路 SocketCAN（256KB 缓冲 + 单周期 64 帧批量排空）、Robstride MIT 编解码、Hi91 IMU 帧解析 |
| **基础数学与推理** | `skinny_dog_algebra`、`onnx_runtime`、`frequency_watch`、`brainstem_api` | `JointsMatrix`（16 轴标准序）、libonnxruntime FFI、频率滑窗、`brainstem.api.v1` v2.4.0 协议 |
| **可选模块（默认关闭）** | `web_controller*`、`xbox*` | 由环境变量开关门控（`THUNDER_XBOX_ENABLED=false`、`THUNDER_WEB_CONTROL_ENABLED=false`、`THUNDER_PROFILE_HOT_RELOAD=false`） |
| **冻结模块（待整机收敛后复核）** | `thunder/lib/src/external/*`、`thunder/lib/src/recovery/*` | 生产环境配置 `THUNDER_EXTERNAL_ENABLED=false`、`THUNDER_RECOVERY_MODEL_CONFIG` 置空；单元测试保留 |
| **历史遗留（禁止新功能耦合）** | `han_dog`、`han_dog_brain`、`sirius`、`arm_teleop_*` | 早期 12 轴点足版本、`Flutter Desktop` 旧 UI、机械臂遥操作实验代码；后续按步骤移至 `_archive/` |

---

## 三、 规范 16 轴关节索引映射真值表（全栈唯一基准）

> [!IMPORTANT]
> **必须严格区分“标准矩阵序（`JointsMatrix` 0..15）”与“CAN 原始汇报槽位（`leg * 4 + (canId - 1)`）”**！  
> 凡是涉及 `Brain` 观测、动作、`GetMotorStatus`、`GetVoltage`、`ListenJoint`、`BootSelfCheck`、传感器频率监控与 `ProprioceptiveSnapshot`，**一律使用下表左侧的标准索引 `0..15`**。CAN 原始槽位只允许在 `RealJoint` 内部及 `proto_convert.dart` 的 `jointReportIdToMatrixIndex()` 边界存在。

| 标准索引 `0..15` | 标准名称 (`jointNames`) | 部位 / 关节 | CAN 总线 & USB 物理端口 | 腿组 `legId` | 电机 `CAN ID` | CAN 原始槽位 `reportId` | `LingTu` `/robot/joint_states` |
| :---: | :--- | :--- | :--- | :---: | :---: | :---: | :---: |
| **0** | `FR Hip` | 右前髋 (`frHip`) | `can0` (`usbbus1`, USB `1-1.1`) | `0` (FR) | `1` | `0` | `legJoints12[0]` |
| **1** | `FR Thigh` | 右前大腿 (`frThigh`) | `can0` (`usbbus1`, USB `1-1.1`) | `0` (FR) | `2` | `1` | `legJoints12[1]` |
| **2** | `FR Calf` | 右前小腿 (`frCalf`) | `can0` (`usbbus1`, USB `1-1.1`) | `0` (FR) | `3` | `2` | `legJoints12[2]` |
| **3** | `FL Hip` | 左前髋 (`flHip`) | `can2` (`usbbus3`, USB `1-1.2`) | `1` (FL) | `1` | `4` | `legJoints12[3]` |
| **4** | `FL Thigh` | 左前大腿 (`flThigh`) | `can2` (`usbbus3`, USB `1-1.2`) | `1` (FL) | `2` | `5` | `legJoints12[4]` |
| **5** | `FL Calf` | 左前小腿 (`flCalf`) | `can2` (`usbbus3`, USB `1-1.2`) | `1` (FL) | `3` | `6` | `legJoints12[5]` |
| **6** | `RR Hip` | 右后髋 (`rrHip`) | `can1` (`usbbus2`, USB `1-2.1`) | `2` (RR) | `1` | `8` | `legJoints12[6]` |
| **7** | `RR Thigh` | 右后大腿 (`rrThigh`) | `can1` (`usbbus2`, USB `1-2.1`) | `2` (RR) | `2` | `9` | `legJoints12[7]` |
| **8** | `RR Calf` | 右后小腿 (`rrCalf`) | `can1` (`usbbus2`, USB `1-2.1`) | `2` (RR) | `3` | `10` | `legJoints12[8]` |
| **9** | `RL Hip` | 左后髋 (`rlHip`) | `can3` (`usbbus4`, USB `1-1.3`) | `3` (RL) | `1` | `12` | `legJoints12[9]` |
| **10** | `RL Thigh` | 左后大腿 (`rlThigh`) | `can3` (`usbbus4`, USB `1-1.3`) | `3` (RL) | `2` | `13` | `legJoints12[10]` |
| **11** | `RL Calf` | 左后小腿 (`rlCalf`) | `can3` (`usbbus4`, USB `1-1.3`) | `3` (RL) | `3` | `14` | `legJoints12[11]` |
| **12** | `FR Foot` | 右前足轮 (`frFoot`) | `can0` (`usbbus1`, USB `1-1.1`) | `0` (FR) | `4` | `3` | `wheelJoints4[0]` |
| **13** | `FL Foot` | 左前足轮 (`flFoot`) | `can2` (`usbbus3`, USB `1-1.2`) | `1` (FL) | `4` | `7` | `wheelJoints4[1]` |
| **14** | `RR Foot` | 右后足轮 (`rrFoot`) | `can1` (`usbbus2`, USB `1-2.1`) | `2` (RR) | `4` | `11` | `wheelJoints4[2]` |
| **15** | `RL Foot` | 左后足轮 (`rlFoot`) | `can3` (`usbbus4`, USB `1-1.3`) | `3` (RL) | `4` | `15` | `wheelJoints4[3]` |

**换算公式**（统一实现于 `thunder/lib/src/server/proto_convert.dart`）：
- `reportId -> matrixIndex`：`canOffset = reportId % 4; canOffset < 3 ? (reportId ~/ 4) * 3 + canOffset : 12 + (reportId ~/ 4)`
- `matrixIndex -> reportId`：`i < 12 ? (i ~/ 3) * 4 + (i % 3) : (i - 12) * 4 + 3`

---

## 四、 板 A 全量本体数据字典（`ProprioceptiveSnapshot`）

新增于 `thunder/lib/src/telemetry/proprioceptive_snapshot.dart`，每次采样将同一单调时刻的板 A 数据打包为一帧不可变快照：

| 域 / 类 | 字段 | 物理单位 / 取值语义 | 来源与频率 | 下游目标（Step 2 CycloneDDS） |
| :--- | :--- | :--- | :--- | :--- |
| **帧头** | `sequence`, `monotonicUs` | 自增序号；`Stopwatch` 单调微秒时钟 | 与 `ListenImu` 同源 | `rt/imu/raw` & `rt/robot/joint_states` 时间戳 |
| **`ImuTelemetrySnapshot`** | `qw, qx, qy, qz` | Hamilton 四元数 (`world -> body`) | `RealImu` (~100 Hz) | `lingtu.dds.Imu.orientation` |
| | `gx, gy, gz` | 机体系三轴角速度 (`rad/s`，已从 `deg/s` 换算) | `RealImu` (~100 Hz) | `lingtu.dds.Imu.angular_velocity` |
| | `ax, ay, az` | 机体系线加速度 (`m/s²`，已从 `g × 9.80665` 换算) | `RealImu` (~100 Hz) | `lingtu.dds.Imu.linear_acceleration` |
| | `pgx, pgy, pgz` | 重力投影单位向量 | `RealImu` (~100 Hz) | 运控策略内部观测 |
| | `fresh`, `hz` | 新鲜度（200ms 窗口）、实际串口帧率 | `RealImu` | 传感器健康判定 |
| **`JointTelemetrySample[16]`** | `index`, `name` | 标准索引 `0..15` 与规范关节名 | `jointNames` | — |
| | `positionRad`, `velocityRadPerSec`, `torqueNm` | 弧度 `rad`、角速度 `rad/s`、力矩 `N·m` | 4 路 SocketCAN (~100 Hz/轴) | `legJoints12` -> `rt/robot/joint_states` |
| | `kpCmd`, `kdCmd` | 当前下发 MIT 刚度/阻尼参数 | `RealJoint.kpExt/kdExt` | 运控调试与健康监控 |
| | `temperatureC`, `voltageV` | 绕组温度 `°C`（随 CAN 上报）；母线电压 `V`（10s 周期采样缓存） | CAN 反馈 + `readVoltage()` | 系统监控与低电趴下保护 (`<42.0V`) |
| | `online`, `statusCode`, `errorBits`, `hz` | 在线标志（`hz > 0`）、电机状态字、错误位图、反馈频率 | `RealJoint` | 故障诊断 / `BootSelfCheck` |
| **`ControlTelemetrySnapshot`** | `cmsState` | `zero` / `grounded` / `standing` / `walking` / `damping` / `transitioning` | `ControlArbiter.state` | `rt/driver/control_state` |
| | `motorOutputEnabled`, `criticalMotorFault` | 输出门控开关、严重关节故障标志 | `thunder.dart` & `MotorHealthManager` | 整机健康 / 安全门 |
| | `controlOwner`, `activeProfile` | `none` / `yunzhuo` / `grpc`；当前策略名 | `ControlArbiter` & `ProfileManager` | 统一控制权审计 |

> [!NOTE]
> `ProprioceptiveSampler.watch()` 采用**按需惰性广播定时器**（仅当存在活跃订阅者时才按 `period` 启动采集定时器；无订阅者时 CPU 占用严格为 0）。

---

## 五、 运控闭环、状态机与仲裁真相表

1. **双时钟并行链路**：
   - **硬件接收 & 排空**：`RealImu` 事件驱动串口读取；`PcanController` `1ms` 周期每次最多批量排空 64 帧 CAN，SocketCAN `SO_RCVBUF/SNDBUF=256KB`。
   - **50Hz 推理发令**：`20ms` `clock` 驱动 `Brain` 观测拼装与 ONNX 推理，经 `GroundedHold`、`GainManager`（含 `100ms` `Damp` 斜坡）、`MotorHealthManager.gateAction` 后下发至 `RealJoint`。
2. **CMS 状态机**：
   - `Zero + Init -> Grounded <-> Transitioning <-> Standing <-> Walking`
   - `Standing / Walking / Transitioning + Damp / Fault -> Damping`（腿部 $K_p=0, K_d=K_{d,\text{damp}}$ 柔顺卸力，足轮 $\dot{q}_{des}=0, K_d=3.0$ 制动；静止 1 秒自动进入 `Grounded` 并关闭电机使能门）。
3. **控制权仲裁（`ControlArbiter`）**：
   - `安全故障 / Fault` > `YUNZHUO 物理遥控器` > `gRPC Lease`。
   - `YUNZHUO` 抢占 `gRPC` 时同步清理残留行走速度状态，避免后续 `SitDown`/`StandUp` 被误拦截。

---

## 六、 安全渐进演进路线（下一步对接 `LingTu` 与 `DOSO-SDK`）

1. **Step 1（已完成，本阶段）**：理顺 `brainstem` 16 轴标准映射、修复 3 处索引错位、补齐 `ProprioceptiveSnapshot`、明确模块去留与生产开关收敛。
2. **Step 2（下一阶段）**：新建独立 Rust 旁路桥接进程 `brainstem-dds-bridge`，在不改动 Dart 实时运控核心的前提下，消费板 A `ProprioceptiveSnapshot` / gRPC 流，向 `LingTu` 原生 `CycloneDDS` 发布对齐的 `rt/imu/raw`（`rad/s` + `m/s²`）、`rt/robot/joint_states`（12 腿轴 `legJoints12` + 足轮拓展）与 `rt/driver/control_state`，打通本体数据进入 SLAM 与 `navd`。
3. **Step 3**：在 `DOSO-SDK` 统一面向外部客户的 `RobotClient` 名称与入口语义，区分内网 `CycloneDDS` 与外网/Wi-Fi `gRPC` 边界。
4. **Step 4**：待旁路与上层全绿稳定后，通过离线录制数据包 `1:1` 对拍，再把底层 CAN/IMU 与策略核心分阶段平滑迁入 Rust `brainstemd`，靠 `/opt/brainstem/current` 软链实现 3 秒可回滚切换。
