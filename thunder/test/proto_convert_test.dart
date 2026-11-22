import 'dart:math' as math;
import 'dart:typed_data';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:robo_device_proto/robo_device_proto.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';
import 'package:test/test.dart';
import 'package:thunder/src/server/proto_convert.dart';
import 'package:thunder/src/telemetry/proprioceptive_snapshot.dart';
import 'package:thunder_brain/thunder_brain.dart';
import 'package:vector_math/vector_math.dart' as vm;

void main() {
  group('Vector3', () {
    test('VM → Proto round-trip', () {
      final v = vm.Vector3(1.5, -2.3, 0.7);
      final p = v.toProto();
      // Proto uses float32, so closeTo for precision
      expect(p.x, closeTo(1.5, 1e-6));
      expect(p.y, closeTo(-2.3, 1e-6));
      expect(p.z, closeTo(0.7, 1e-6));

      final back = p.toVM();
      expect(back.x, closeTo(v.x, 1e-6));
      expect(back.y, closeTo(v.y, 1e-6));
      expect(back.z, closeTo(v.z, 1e-6));
    });

    test('zero vector', () {
      final v = vm.Vector3.zero();
      final p = v.toProto();
      expect(p.x, 0.0);
      expect(p.y, 0.0);
      expect(p.z, 0.0);
    });
  });

  group('Quaternion', () {
    test('Hamilton convention (w,x,y,z)', () {
      final q = vm.Quaternion(0.1, 0.2, 0.3, 0.9); // x, y, z, w
      final p = q.toProto();
      expect(p.w, q.w); // 0.9
      expect(p.x, q.x); // 0.1
      expect(p.y, q.y); // 0.2
      expect(p.z, q.z); // 0.3
    });

    test('identity quaternion', () {
      final q = vm.Quaternion.identity();
      final p = q.toProto();
      expect(p.w, 1.0);
      expect(p.x, 0.0);
      expect(p.y, 0.0);
      expect(p.z, 0.0);
    });
  });

  group('JointsMatrix', () {
    test('16 values → Matrix4 Proto', () {
      final values = List.generate(16, (i) => i * 0.1);
      final m = JointsMatrix.fromList(values);
      final p = m.toProto();
      expect(p.values, values);
    });

    test('zero matrix', () {
      final m = JointsMatrix.zero();
      final p = m.toProto();
      expect(p.values, List.filled(16, 0.0));
    });
  });

  group('Command', () {
    test('idle', () {
      const cmd = Command.idle();
      final p = cmd.toProto();
      expect(p.hasIdle(), isTrue);
    });

    test('standUp', () {
      const cmd = Command.standUp();
      final p = cmd.toProto();
      expect(p.hasStandUp(), isTrue);
    });

    test('sitDown', () {
      const cmd = Command.sitDown();
      final p = cmd.toProto();
      expect(p.hasSitDown(), isTrue);
    });

    test('damp', () {
      const cmd = Command.damp();
      final p = cmd.toProto();
      expect(p.hasDamp(), isTrue);
    });

    test('walk preserves direction', () {
      final cmd = Command.walk(vm.Vector3(1, 2, 3));
      final p = cmd.toProto();
      expect(p.hasWalk(), isTrue);
      expect(p.walk.x, 1.0);
      expect(p.walk.y, 2.0);
      expect(p.walk.z, 3.0);
    });
  });

  group('History', () {
    test('toProto includes all fields', () {
      final h = History(
        gyroscope: vm.Vector3(1, 2, 3),
        projectedGravity: vm.Vector3(0, 0, -1),
        command: const Command.standUp(),
        jointPosition: JointsMatrix.fromList(List.filled(16, 0.5)),
        jointVelocity: JointsMatrix.fromList(List.filled(16, 0.1)),
        action: JointsMatrix.fromList(List.filled(16, 0.2)),
        nextAction: JointsMatrix.fromList(List.filled(16, 0.3)),
      );
      final p = h.toProto();

      expect(p.gyroscope.x, 1.0);
      expect(p.gyroscope.y, 2.0);
      expect(p.gyroscope.z, 3.0);
      expect(p.projectedGravity.z, -1.0);
      expect(p.command.hasStandUp(), isTrue);
      expect(p.jointPosition.values.first, 0.5);
      expect(p.jointVelocity.values.first, 0.1);
      expect(p.action.values.first, 0.2);
      expect(p.nextAction.values.first, 0.3);
    });

    test('toProto with timestamp present', () {
      final h = History.zero();
      final p = h.toProto(timestamp: proto.Duration());

      expect(p.hasTimestamp(), isTrue);
    });

    test('toProto without timestamp', () {
      final h = History.zero();
      final p = h.toProto();
      expect(p.hasTimestamp(), isFalse);
    });
  });

  group('imuSnapshot', () {
    test('builds Imu proto from service', () {
      final imu = _FakeImu(
        gyroscope: vm.Vector3(0.1, 0.2, 0.3),
        projectedGravity: vm.Vector3(0, 0, -1),
      );
      final q = vm.Quaternion.identity();
      final p = imuSnapshot(imu, quaternion: q);

      // Proto uses float32, so closeTo for precision
      expect(p.gyroscope.x, closeTo(0.1, 1e-6));
      expect(p.gyroscope.y, closeTo(0.2, 1e-6));
      expect(p.gyroscope.z, closeTo(0.3, 1e-6));
      expect(p.quaternion.w, closeTo(1.0, 1e-6));
    });
  });

  group('hi91StateToProto', () {
    test('converts gyro deg/s to rad/s, accel g to m/s^2, quaternion and ts', () {
      const example =
          '91 08 15 23 09 A2 C4 47 08 15 1C 00 CC E8 61 BE 9A 35 56 3E 65 EA 72 3F 31 D0 7C BD'
          ' '
          '75 DD C5 BB 6B D7 24 BC 89 88 FC 40 01 00 6A 41 AB 2A 70 C2 96 D4 50 41 ED 03 43 41 41 F4 F4 C2 CC CA'
          ' '
          'F8 BE 73 6A 19 BE F0 00 1C 3D 8D 37 5C 3F';
      final bytes = example
          .split(' ')
          .map((e) => int.parse(e, radix: 16))
          .toList();
      final state = Hi91State.fromBytes(Uint8List.fromList(bytes));
      final ts = proto.Duration.fromDart(
        const Duration(seconds: 12, microseconds: 345),
      );
      final p = hi91StateToProto(state, timestamp: ts);

      const degToRad = math.pi / 180.0;
      expect(p.gyroscope.x, closeTo(-0.061722 * degToRad, 1e-6));
      expect(p.gyroscope.y, closeTo(-0.0060384 * degToRad, 1e-6));
      expect(p.gyroscope.z, closeTo(-0.0100611 * degToRad, 1e-6));

      expect(p.linearAcceleration.x, closeTo(-0.220615 * standardGravityMps2, 1e-4));
      expect(p.linearAcceleration.y, closeTo(0.209189 * standardGravityMps2, 1e-4));
      expect(p.linearAcceleration.z, closeTo(0.948889 * standardGravityMps2, 1e-4));

      expect(p.quaternion.w, closeTo(-0.485922, 1e-5));
      expect(p.quaternion.x, closeTo(-0.14982, 1e-5));
      expect(p.quaternion.y, closeTo(0.0380868, 1e-6));
      expect(p.quaternion.z, closeTo(0.860223, 1e-5));

      expect(p.timestamp.seconds.toInt(), 12);
      expect(p.timestamp.nanos, 345000);
    });
  });

  group('jointSnapshot', () {
    test('builds Joint proto from service', () {
      final joint = _FakeJoint(
        position: JointsMatrix.fromList(List.filled(16, 1.0)),
        velocity: JointsMatrix.fromList(List.filled(16, 0.5)),
      );
      final p = jointSnapshot(joint);

      expect(p.allJoints.position.values.first, 1.0);
      expect(p.allJoints.velocity.values.first, 0.5);
      expect(p.allJoints.torque.values.first, 0.0); // default zero
    });

    test('with explicit torque', () {
      final joint = _FakeJoint(
        position: JointsMatrix.zero(),
        velocity: JointsMatrix.zero(),
      );
      final torque = JointsMatrix.fromList(List.filled(16, 0.3));
      final p = jointSnapshot(joint, torque: torque);

      expect(p.allJoints.torque.values.first, 0.3);
    });
  });

  group('jointReportIdToMatrixIndex', () {
    test('maps all 16 raw CAN slots (0..15) to canonical JointsMatrix order', () {
      // Raw CAN slot = leg * 4 + (canId - 1)
      // Canonical matrix = 0..11 leg joints (3 per leg), 12..15 wheels
      const expected = [
        0, 1, 2, 12, // FR leg (can0, leg=0)
        3, 4, 5, 13, // FL leg (can2, leg=1)
        6, 7, 8, 14, // RR leg (can1, leg=2)
        9, 10, 11, 15, // RL leg (can3, leg=3)
      ];
      for (var reportId = 0; reportId < 16; reportId++) {
        final matrixIdx = jointReportIdToMatrixIndex(reportId);
        expect(matrixIdx, expected[reportId], reason: 'reportId=$reportId');
        expect(matrixIndexToJointReportId(matrixIdx), reportId);
      }

      // Specifically verify FL leg slots [4, 5, 6, 7] map to [3, 4, 5, 13]
      expect(
        [4, 5, 6, 7].map(jointReportIdToMatrixIndex).toList(),
        [3, 4, 5, 13],
      );
    });

    test('throws RangeError for out-of-range IDs', () {
      expect(() => jointReportIdToMatrixIndex(-1), throwsRangeError);
      expect(() => jointReportIdToMatrixIndex(16), throwsRangeError);
      expect(() => matrixIndexToJointReportId(-1), throwsRangeError);
      expect(() => matrixIndexToJointReportId(16), throwsRangeError);
    });
  });

  group('proprioceptiveSnapshotToJointProto', () {
    test('packs all 16 canonical joints and monotonic timestamp atomically', () {
      final snapshot = ProprioceptiveSnapshot(
        sequence: 42,
        monotonicUs: 12_345_678,
        imu: const ImuTelemetrySnapshot(
          qw: 1.0,
          qx: 0.0,
          qy: 0.0,
          qz: 0.0,
          gx: 0.0,
          gy: 0.0,
          gz: 0.0,
          ax: 0.0,
          ay: 0.0,
          az: 9.81,
          pgx: 0.0,
          pgy: 0.0,
          pgz: -1.0,
          fresh: true,
          hz: 400,
        ),
        joints: [
          for (var i = 0; i < 16; i++)
            JointTelemetrySample(
              index: i,
              name: 'j$i',
              positionRad: i * 0.1,
              velocityRadPerSec: i * -0.2,
              torqueNm: i * 0.3,
              temperatureC: 35.0 + i,
              voltageV: 48.0,
              kpCmd: 40.0,
              kdCmd: 1.5,
              online: true,
              statusCode: 0x100 + i,
              errorBits: 0,
              hz: 200,
            ),
        ],
        control: const ControlTelemetrySnapshot(
          cmsState: 'standing',
          motorOutputEnabled: true,
          controlOwner: 'grpc',
          criticalMotorFault: false,
          activeProfile: 'flat_w5',
        ),
      );

      final protoJoint = proprioceptiveSnapshotToJointProto(snapshot);
      expect(protoJoint.hasAllJoints(), isTrue);
      expect(protoJoint.hasSingleJoint(), isFalse);
      expect(protoJoint.allJoints.position.values.length, 16);
      expect(protoJoint.allJoints.velocity.values.length, 16);
      expect(protoJoint.allJoints.torque.values.length, 16);
      expect(protoJoint.allJoints.status.values.length, 16);
      for (var i = 0; i < 16; i++) {
        expect(protoJoint.allJoints.position.values[i], closeTo(i * 0.1, 1e-9));
        expect(
          protoJoint.allJoints.velocity.values[i],
          closeTo(i * -0.2, 1e-9),
        );
        expect(protoJoint.allJoints.torque.values[i], closeTo(i * 0.3, 1e-9));
        expect(protoJoint.allJoints.status.values[i], 0x100 + i);
      }
      expect(protoJoint.timestamp.seconds.toInt(), 12);
      expect(protoJoint.timestamp.nanos, 345_678_000);
    });
  });
}

// ── Minimal fakes for snapshot helpers ─────────────────────────

class _FakeImu implements ImuService {
  @override
  final vm.Vector3 gyroscope;
  @override
  final vm.Vector3 projectedGravity;
  @override
  vm.Vector3 get initialGyroscope => vm.Vector3.zero();
  @override
  vm.Vector3 get initialProjectedGravity => vm.Vector3(0, 0, -1);

  _FakeImu({required this.gyroscope, required this.projectedGravity});
}

class _FakeJoint implements JointService {
  @override
  final JointsMatrix position;
  @override
  final JointsMatrix velocity;
  @override
  JointsMatrix get initialPosition => .zero();
  @override
  JointsMatrix get initialVelocity => .zero();

  _FakeJoint({required this.position, required this.velocity});
}
