import 'dart:math' as math;

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:robo_device_proto/robo_device_proto.dart' show Hi91State;
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';
import 'package:thunder_brain/thunder_brain.dart';
import 'package:vector_math/vector_math.dart' as vm;

import '../telemetry/proprioceptive_snapshot.dart';

/// Standard gravity ($m/s^2$) used to convert Hi91 accelerometer readings ($g$).
const double standardGravityMps2 = 9.80665;
const double _degToRad = math.pi / 180.0;

// ─── 基础类型转换 ────────────────────────────────────────────

extension VMVector3X on vm.Vector3 {
  proto.Vector3 toProto() => proto.Vector3(x: x, y: y, z: z);
}

extension VMQuaternionX on vm.Quaternion {
  /// Hamilton 约定: q = w + xi + yj + zk
  proto.Quaternion toProto() =>
      proto.Quaternion(w: w, x: x, y: y, z: z);
}

extension JointsMatrixX on JointsMatrix {
  proto.Matrix4 toProto() => proto.Matrix4(values: values);
}

// ─── History 转换 ────────────────────────────────────────────

extension HistoryX on History {
  proto.History toProto({
    proto.Duration? timestamp,
    JointsMatrix? kp,
    JointsMatrix? kd,
    List<double>? observation,
  }) =>
      proto.History(
        gyroscope: gyroscope.toProto(),
        projectedGravity: projectedGravity.toProto(),
        command: command.toProto(),
        jointPosition: jointPosition.toProto(),
        jointVelocity: jointVelocity.toProto(),
        action: action.toProto(),
        nextAction: nextAction.toProto(),
        timestamp: timestamp,
        kp: kp?.toProto(),
        kd: kd?.toProto(),
        observation: observation ?? [],
      );
}

// ─── Command 转换 ────────────────────────────────────────────

extension CommandX on Command {
  proto.Command toProto() => switch (this) {
        IdleCommand() => proto.Command(idle: proto.Empty()),
        StandUpCommand() => proto.Command(standUp: proto.Empty()),
        SitDownCommand() => proto.Command(sitDown: proto.Empty()),
        WalkCommand(:final direction) =>
          proto.Command(walk: direction.toProto()),
        // Gesture 暂无对应 proto 字段，映射为 idle + 注释标记
        GestureCommand() => proto.Command(idle: proto.Empty()),
        DampCommand() => proto.Command(damp: proto.Empty()),
      };
}

// ─── 传感器快照转换 ──────────────────────────────────────────

/// Converts a hardware [Hi91State] sample (gyro in deg/s, acceleration in g)
/// to [proto.Imu] (gyro in rad/s, linearAcceleration in m/s²).
proto.Imu hi91StateToProto(
  Hi91State state, {
  proto.Duration? timestamp,
}) =>
    proto.Imu(
      gyroscope: proto.Vector3(
        x: state.gyroscope.x * _degToRad,
        y: state.gyroscope.y * _degToRad,
        z: state.gyroscope.z * _degToRad,
      ),
      quaternion: state.quaternion.toProto(),
      timestamp: timestamp,
      linearAcceleration: proto.Vector3(
        x: state.acceleration.x * standardGravityMps2,
        y: state.acceleration.y * standardGravityMps2,
        z: state.acceleration.z * standardGravityMps2,
      ),
    );

/// 从 [ImuService] 当前读数构造 [proto.Imu]。
/// [quaternion] 来自 [SimStateInjector.quaternion]（不在 ImuService 接口中）。
proto.Imu imuSnapshot(
  ImuService imu, {
  required vm.Quaternion quaternion,
  proto.Duration? timestamp,
}) =>
    proto.Imu(
      gyroscope: imu.gyroscope.toProto(),
      quaternion: quaternion.toProto(),
      timestamp: timestamp,
    );

/// Converts a raw CAN report slot (`leg * 4 + (canId - 1)`, 0..15)
/// into the canonical `JointsMatrix` flat index (0..11 legs, 12..15 wheels).
int jointReportIdToMatrixIndex(int reportId) {
  RangeError.checkValueInInterval(reportId, 0, 15, 'reportId');
  final legId = reportId ~/ 4;
  final canOffset = reportId % 4;
  return canOffset < 3 ? legId * 3 + canOffset : 12 + legId;
}

/// Converts a canonical `JointsMatrix` flat index (0..15) back to the
/// raw CAN report slot (`leg * 4 + (canId - 1)`, 0..15).
int matrixIndexToJointReportId(int matrixIndex) {
  RangeError.checkValueInInterval(matrixIndex, 0, 15, 'matrixIndex');
  if (matrixIndex < 12) {
    return (matrixIndex ~/ 3) * 4 + (matrixIndex % 3);
  }
  return (matrixIndex - 12) * 4 + 3;
}

/// 从 [JointService] 当前读数构造全量 [proto.Joint]。
/// 仿真模式力矩始终为零（JointService 接口不含 torque）。
proto.Joint jointSnapshot(
  JointService joint, {
  JointsMatrix? torque,
  proto.Duration? timestamp,
}) =>
    proto.Joint(
      allJoints: proto.AllJoints(
        position: joint.position.toProto(),
        velocity: joint.velocity.toProto(),
        torque: (torque ?? JointsMatrix.zero()).toProto(),
      ),
      timestamp: timestamp,
    );

/// Converts an atomic [ProprioceptiveSnapshot] into a single [proto.Joint]
/// carrying [proto.AllJoints] in canonical `JointsMatrix` order (`0..15`).
///
/// Streaming 100Hz [proto.AllJoints] frames reduces gRPC frame rate 16x
/// compared to per-motor [proto.SingleJoint] fragments (1,600/s -> 100/s)
/// while guaranteeing all 16 joints share one aligned monotonic timestamp.
proto.Joint proprioceptiveSnapshotToJointProto(ProprioceptiveSnapshot snapshot) {
  final joints = snapshot.joints;
  return proto.Joint(
    allJoints: proto.AllJoints(
      position: proto.Matrix4(
        values: [for (final j in joints) j.positionRad],
      ),
      velocity: proto.Matrix4(
        values: [for (final j in joints) j.velocityRadPerSec],
      ),
      torque: proto.Matrix4(
        values: [for (final j in joints) j.torqueNm],
      ),
      status: proto.Matrix4Int32(
        values: [for (final j in joints) j.statusCode],
      ),
    ),
    timestamp: proto.Duration.fromDart(
      Duration(microseconds: snapshot.monotonicUs),
    ),
  );
}

// ─── SimState 反向转换（proto → core）────────────────────────

extension ProtoVector3X on proto.Vector3 {
  vm.Vector3 toVM() => vm.Vector3(x, y, z);
}

extension ProtoSimStateX on proto.SimState {
  /// 将 proto SimState 分解为 [SimStateInjector.injectSim] 所需的参数。
  void injectInto(SimStateInjector injector) => injector.injectSim(
        gyroscope: gyroscope.toVM(),
        quaternion: vm.Quaternion(
          quaternion.x,
          quaternion.y,
          quaternion.z,
          quaternion.w,
        ),
        position: JointsMatrix.fromList(
          jointPosition.values.map((v) => v.toDouble()).toList(),
        ),
        velocity: JointsMatrix.fromList(
          jointVelocity.values.map((v) => v.toDouble()).toList(),
        ),
      );
}
