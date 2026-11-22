import 'dart:async';

import '../app/motor_health.dart';
import '../real_imu.dart';
import '../real_joint.dart';

/// Calibrated IMU state sampled at one monotonic instant on Board A.
class ImuTelemetrySnapshot {
  final double qw;
  final double qx;
  final double qy;
  final double qz;
  final double gx;
  final double gy;
  final double gz;
  final double ax;
  final double ay;
  final double az;
  final double pgx;
  final double pgy;
  final double pgz;
  final bool fresh;
  final int hz;

  const ImuTelemetrySnapshot({
    required this.qw,
    required this.qx,
    required this.qy,
    required this.qz,
    required this.gx,
    required this.gy,
    required this.gz,
    required this.ax,
    required this.ay,
    required this.az,
    required this.pgx,
    required this.pgy,
    required this.pgz,
    required this.fresh,
    required this.hz,
  });
}

/// One actuator's telemetry in canonical `JointsMatrix` flat order (`0..15`).
class JointTelemetrySample {
  final int index;
  final String name;
  final double positionRad;
  final double velocityRadPerSec;
  final double torqueNm;
  final double temperatureC;
  final double voltageV;
  final double kpCmd;
  final double kdCmd;
  final bool online;
  final int statusCode;
  final int errorBits;
  final int hz;

  const JointTelemetrySample({
    required this.index,
    required this.name,
    required this.positionRad,
    required this.velocityRadPerSec,
    required this.torqueNm,
    required this.temperatureC,
    required this.voltageV,
    required this.kpCmd,
    required this.kdCmd,
    required this.online,
    required this.statusCode,
    required this.errorBits,
    required this.hz,
  });
}

/// Motion state-machine and arbitration status captured in the same frame.
class ControlTelemetrySnapshot {
  final String cmsState;
  final bool motorOutputEnabled;
  final String controlOwner;
  final bool criticalMotorFault;
  final String activeProfile;

  const ControlTelemetrySnapshot({
    required this.cmsState,
    required this.motorOutputEnabled,
    required this.controlOwner,
    required this.criticalMotorFault,
    required this.activeProfile,
  });
}

/// Atomic Board A proprioceptive frame aligned to one monotonic timestamp.
class ProprioceptiveSnapshot {
  final int sequence;
  final int monotonicUs;
  final ImuTelemetrySnapshot imu;
  final List<JointTelemetrySample> joints;
  final ControlTelemetrySnapshot control;

  ProprioceptiveSnapshot({
    required this.sequence,
    required this.monotonicUs,
    required this.imu,
    required List<JointTelemetrySample> joints,
    required this.control,
  }) : joints = List<JointTelemetrySample>.unmodifiable(joints) {
    if (this.joints.length != jointCount) {
      throw ArgumentError.value(
        this.joints.length,
        'joints',
        'Expected $jointCount joints in canonical order',
      );
    }
  }

  /// Leg joints `0..11` in LingTu URDF order: `FR, FL, RR, RL x (hip, thigh, calf)`.
  List<JointTelemetrySample> get legJoints12 => joints.sublist(0, 12);

  /// Foot wheel actuators `12..15` (`FR, FL, RR, RL`).
  List<JointTelemetrySample> get wheelJoints4 => joints.sublist(12, 16);
}

class _LazyWatcher {
  final StreamController<ProprioceptiveSnapshot> controller;
  Timer? timer;

  _LazyWatcher(this.controller);
}

/// Samples Board A hardware state into canonical [ProprioceptiveSnapshot] frames.
///
/// Streams returned by [watch] run periodic timers only while active listeners
/// are subscribed, keeping idle overhead at zero.
class ProprioceptiveSampler {
  final ImuTelemetrySnapshot Function() _readImu;
  final JointTelemetrySample Function(int index, double voltageV) _readJoint;
  final ControlTelemetrySnapshot Function() _readControl;
  final Stopwatch _clock;
  final List<double> _voltages = List<double>.filled(jointCount, 0.0);
  final List<_LazyWatcher> _watchers = <_LazyWatcher>[];

  int _sequence = 0;
  bool _disposed = false;

  ProprioceptiveSampler({
    required ImuTelemetrySnapshot Function() readImu,
    required JointTelemetrySample Function(int index, double voltageV) readJoint,
    required ControlTelemetrySnapshot Function() readControl,
    Stopwatch? clock,
  }) : _readImu = readImu,
       _readJoint = readJoint,
       _readControl = readControl,
       _clock = clock ?? (Stopwatch()..start()) {
    if (!_clock.isRunning) {
      _clock.start();
    }
  }

  /// Creates a sampler bound directly to Board A hardware drivers.
  factory ProprioceptiveSampler.fromHardware({
    required RealImu imu,
    required RealJoint joint,
    required ControlTelemetrySnapshot Function() readControl,
    Stopwatch? clock,
  }) {
    return ProprioceptiveSampler(
      clock: clock,
      readControl: readControl,
      readImu: () {
        final q = imu.quaternion;
        final g = imu.gyroscope;
        final a = imu.linearAcceleration;
        final pg = imu.projectedGravity;
        return ImuTelemetrySnapshot(
          qw: q.w,
          qx: q.x,
          qy: q.y,
          qz: q.z,
          gx: g.x,
          gy: g.y,
          gz: g.z,
          ax: a.x,
          ay: a.y,
          az: a.z,
          pgx: pg.x,
          pgy: pg.y,
          pgz: pg.z,
          fresh: !imu.isStale,
          hz: imu.hz.value,
        );
      },
      readJoint: (index, voltageV) {
        final report = joint.latestReport(index);
        final kpValues = joint.kpExt.values;
        final kdValues = joint.kdExt.values;
        return JointTelemetrySample(
          index: index,
          name: jointNames[index],
          positionRad: report?.position ?? 0.0,
          velocityRadPerSec: report?.velocity ?? 0.0,
          torqueNm: report?.torque ?? 0.0,
          temperatureC: report?.temperature ?? 0.0,
          voltageV: voltageV,
          kpCmd: index < kpValues.length ? kpValues[index] : 0.0,
          kdCmd: index < kdValues.length ? kdValues[index] : 0.0,
          online: joint.isOnline(index),
          statusCode: report?.status.value ?? 0,
          errorBits: report?.errors.value ?? 0,
          hz: joint.feedbackFrequency(index),
        );
      },
    );
  }

  /// Updates the cached bus voltages in canonical `0..15` order.
  void updateVoltages(List<double> voltages) {
    final count = voltages.length < jointCount ? voltages.length : jointCount;
    for (var i = 0; i < count; i++) {
      final v = voltages[i];
      _voltages[i] = v.isFinite ? v : 0.0;
    }
  }

  /// Captures one atomic Board A proprioceptive snapshot.
  ProprioceptiveSnapshot sample() {
    final seq = ++_sequence;
    final monotonicUs = _clock.elapsedMicroseconds;
    final imu = _readImu();
    final control = _readControl();
    final joints = <JointTelemetrySample>[
      for (var i = 0; i < jointCount; i++) _readJoint(i, _voltages[i]),
    ];
    return ProprioceptiveSnapshot(
      sequence: seq,
      monotonicUs: monotonicUs,
      imu: imu,
      joints: joints,
      control: control,
    );
  }

  /// Returns a lazy broadcast stream sampling at [period] while listened to.
  Stream<ProprioceptiveSnapshot> watch({
    Duration period = const Duration(milliseconds: 10),
  }) {
    if (period <= Duration.zero) {
      throw ArgumentError.value(period, 'period', 'must be positive');
    }
    if (_disposed) {
      return const Stream<ProprioceptiveSnapshot>.empty();
    }
    late final _LazyWatcher entry;
    late final StreamController<ProprioceptiveSnapshot> controller;
    controller = StreamController<ProprioceptiveSnapshot>.broadcast(
      onListen: () {
        if (_disposed || controller.isClosed) return;
        entry.timer ??= Timer.periodic(period, (_) {
          if (_disposed || controller.isClosed) return;
          controller.add(sample());
        });
      },
      onCancel: () {
        entry.timer?.cancel();
        entry.timer = null;
      },
    );
    entry = _LazyWatcher(controller);
    _watchers.add(entry);
    return controller.stream;
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    for (final watcher in _watchers) {
      watcher.timer?.cancel();
      watcher.timer = null;
      if (!watcher.controller.isClosed) {
        watcher.controller.close();
      }
    }
    _watchers.clear();
  }
}
