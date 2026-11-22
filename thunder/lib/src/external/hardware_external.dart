import 'dart:async';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:logging/logging.dart';
import 'package:thunder_brain/thunder_brain.dart' show Grounded;

import '../control_arbiter.dart';
import '../real_imu.dart';
import '../real_joint.dart';
import '../telemetry/shm_ipc_bridge.dart';
import 'runtime.dart';

final _log = Logger('thunder.hardware_external');

/// Shares the existing CAN/IMU/ControlArbiter instances.
///
/// This class never opens a second CAN or serial device and never owns a
/// parallel motor-enable flag outside Thunder's single execution kernel.
class HardwareExternal {
  static const int _sensorStaleUs = 100000;
  static const int _shmAttachRetryUs = 250000;

  final _clock = Stopwatch()..start();
  final _reports = List<int?>.filled(16, null);
  int? _imuAt;
  final _subs = <StreamSubscription<Object?>>[];
  Timer? _shmTimer;
  ShmExternalCmdReader? _ownedShmReader;
  late final ExternalRuntime runtime;

  HardwareExternal._();

  factory HardwareExternal.create({
    required RealJoint joint,
    required RealImu imu,
    required ControlArbiter arbiter,
    required bool Function() enabled,
    required void Function(bool) setEnabled,
    required bool Function() canEnter,
    required bool Function() healthy,
    List<double> Function()? lower,
    List<double> Function()? upper,
    ShmExternalCmdReader? shmCmdReader,
    String? shmCmdName,
    String? shmLibraryPath,
    Duration shmPollPeriod = const Duration(milliseconds: 5),
  }) {
    final result = HardwareExternal._();
    var savedKp = joint.kpExt;
    var savedKd = joint.kdExt;
    int now() => result._clock.elapsedMicroseconds;

    int canEventToFlatIndex(int rawIndex) {
      final leg = rawIndex ~/ 4;
      final motor = rawIndex % 4;
      return motor == 3 ? 12 + leg : leg * 3 + motor;
    }

    result._subs.add(
      joint.reportStream.listen(
        (event) {
          final flatIndex = canEventToFlatIndex(event.$1);
          if (flatIndex >= 0 && flatIndex < 16) {
            result._reports[flatIndex] = now();
          }
        },
        onError: (Object error, StackTrace stack) {
          result.runtime.interrupt('external_joint_stream_error');
        },
      ),
    );

    result._subs.add(
      imu.stateStream.listen(
        (values) {
          if (values.isNotEmpty) result._imuAt = now();
        },
        onError: (Object error, StackTrace stack) {
          result.runtime.interrupt('external_imu_stream_error');
        },
      ),
    );

    result._subs.add(
      arbiter.ownerStream.listen(
        (owner) {
          if (owner == ControlSource.yunzhuo && result.runtime.selected) {
            result.runtime.interrupt('preempted_by_yunzhuo');
          }
        },
        onError: (Object error, StackTrace stack) {
          result.runtime.interrupt('external_arbiter_stream_error');
        },
      ),
    );

    bool sensorsHealthy() {
      if (!healthy()) return false;
      if (arbiter.state is! Grounded) return false;
      if (arbiter.owner != null) return false;
      final imuAt = result._imuAt;
      if (imuAt == null || now() - imuAt > _sensorStaleUs) return false;
      for (var i = 0; i < 16; i++) {
        final last = result._reports[i];
        final report = joint.latestReport(i);
        if (last == null || report == null || now() - last > _sensorStaleUs) {
          return false;
        }
        if (report.errors.value != 0 ||
            report.status.value == 1 ||
            report.status.value == 3 ||
            (enabled() && report.status.value != 2)) {
          return false;
        }
      }
      return true;
    }

    // Reusable 16-joint scratch buffer avoids per-tick List allocations on 200Hz-1kHz SHM loops.
    final targetScratch = List<ExternalJointTarget>.filled(
      16,
      (q: 0.0, dq: 0.0, kp: 0.0, kd: 0.0, tau: 0.0),
      growable: false,
    );

    List<ExternalJointTarget> toTargets(
      List<proto.ExternalJointCommand> commands,
    ) {
      if (commands.length == 16) {
        for (var i = 0; i < 16; i++) {
          final cmd = commands[i];
          targetScratch[i] = (
            q: cmd.q,
            dq: cmd.dq,
            kp: cmd.kp,
            kd: cmd.kd,
            tau: cmd.tau,
          );
        }
        return targetScratch;
      }
      return [
        for (final cmd in commands)
          (q: cmd.q, dq: cmd.dq, kp: cmd.kp, kd: cmd.kd, tau: cmd.tau),
      ];
    }

    Future<bool> waitForStatus(int status, int since) async {
      final deadline = now() + 1000000;
      while (now() < deadline) {
        if (!result.runtime.active) return false;
        var allReady = true;
        for (var i = 0; i < 16; i++) {
          final seen = result._reports[i];
          if (seen == null ||
              seen <= since ||
              now() - seen > _sensorStaleUs ||
              joint.latestReport(i)?.status.value != status) {
            allReady = false;
            break;
          }
        }
        if (allReady) return true;
        await Future<void>.delayed(const Duration(milliseconds: 20));
      }
      return false;
    }

    result.runtime = ExternalRuntime(
      canEnter: () => canEnter() && sensorsHealthy(),
      healthy: sensorsHealthy,
      enabled: enabled,
      suspendBuiltin: () async {
        savedKp = joint.kpExt;
        savedKd = joint.kdExt;
      },
      resumeBuiltin: () async {
        joint.kpExt = savedKp;
        joint.kdExt = savedKd;
      },
      enableHardware: () async {
        final at = now();
        if (!result.runtime.active) {
          throw StateError('External authority expired');
        }
        await joint.enable();
        if (!result.runtime.active) {
          throw StateError('External enable cancelled');
        }
        if (!await waitForStatus(2, at) || !result.runtime.active) {
          throw StateError('External motor enable unconfirmed');
        }
        setEnabled(true);
      },
      disableHardware: () async {
        setEnabled(false);
        await joint.disable();
        if (!joint.lastDisableConfirmed) {
          throw StateError(
            'External motor disable unconfirmed: '
            '${joint.unconfirmedDisableJoints}',
          );
        }
      },
      sendHardware: (targets) => joint.sendExternalTargets(toTargets(targets)),
      validateHardware: (targets) => joint.validateExternalTargets(
        toTargets(targets),
        lower: lower?.call(),
        upper: upper?.call(),
      ),
      nowUs: now,
    );

    final lazyShmName = shmCmdName?.trim();
    if (shmCmdReader != null || (lazyShmName != null && lazyShmName.isNotEmpty)) {
      var activeReader = shmCmdReader;
      var cachedSessionId = '';
      var cachedSessionHash = 0;
      var lastObservedWriteSeq = 0;
      var lastAttachAttemptUs = -_shmAttachRetryUs;

      result._shmTimer = Timer.periodic(shmPollPeriod, (_) {
        if (!result.runtime.selected) {
          cachedSessionId = '';
          lastObservedWriteSeq = 0;
          return;
        }
        if (activeReader == null && lazyShmName != null) {
          final t = now();
          if (t - lastAttachAttemptUs < _shmAttachRetryUs) return;
          lastAttachAttemptUs = t;
          activeReader = ShmExternalCmdReader.tryOpen(
            shmName: lazyShmName,
            libraryPath: shmLibraryPath,
          );
          if (activeReader != null) {
            result._ownedShmReader = activeReader;
            _log.info('Attached POSIX SHM external command reader on "$lazyShmName"');
          } else {
            return;
          }
        }
        final reader = activeReader;
        if (reader == null || !result.runtime.active) return;

        final sid = result.runtime.sessionId;
        if (sid != cachedSessionId) {
          cachedSessionId = sid;
          cachedSessionHash = reader.hashSessionId(sid);
          lastObservedWriteSeq = 0;
        }

        // Single Acquire atomic check: zero copy / zero allocation when idle.
        final w0 = reader.writeSequence;
        if (w0 == 0 || w0 == lastObservedWriteSeq) return;
        final frame = reader.readLatestView(lastSeenSeq: 0);
        if (frame == null) return;
        // Advance only to the pre-read write_seq so a concurrent newer frame
        // written during readLatest is guaranteed to be seen on the next tick.
        lastObservedWriteSeq = w0;

        try {
          result.runtime.ingestShmFrame(
            expectedSessionIdHash: cachedSessionHash,
            sessionIdHash: frame.sessionIdHash,
            inputWindow: frame.inputWindow,
            sequence: frame.sequence,
            q: frame.q,
            dq: frame.dq,
            kp: frame.kp,
            kd: frame.kd,
            tau: frame.tau,
          );
        } on ArgumentError catch (error) {
          _log.severe('SHM external frame rejected (fail-closed): $error');
        } on StateError catch (error) {
          _log.severe('SHM external frame violated SafetyGate (fail-closed): $error');
        }
      });
    }

    return result;
  }

  Future<void> close() async {
    _shmTimer?.cancel();
    _shmTimer = null;
    await runtime.shutdown();
    for (final sub in _subs) {
      await sub.cancel();
    }
    _ownedShmReader?.dispose();
    _ownedShmReader = null;
  }
}
