import 'package:fake_async/fake_async.dart';
import 'package:frequency_watch/frequency_watch.dart';
import 'package:logging/logging.dart';
import 'package:mocktail/mocktail.dart';
import 'package:robo_device_proto/robo_device_proto.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';
import 'package:test/test.dart';
import 'package:thunder/src/app/monitoring.dart';
import 'package:thunder/thunder.dart';
import 'package:vector_math/vector_math.dart' as vm;

class _MockRealImu extends Mock implements RealImu {}

class _MockRealJoint extends Mock implements RealJoint {}

class _MockControlArbiter extends Mock implements ControlArbiter {}

RSStateReport _report({
  required int canId,
  required double pos,
  required double vel,
  required double torque,
  double temp = 27.0,
  int status = 0,
  int errors = 0,
}) => RSStateReport(
  hostId: 0xFD,
  canId: canId,
  status: RSStatus.fromValue(status),
  position: pos,
  velocity: vel,
  torque: torque,
  temperature: temp,
  errors: RSErrors1(errors),
);

void main() {
  group('ProprioceptiveSampler.fromHardware', () {
    test(
      'packs aligned 16-axis joints (legJoints12 + wheelJoints4), IMU, control, and voltages',
      () {
        final imu = _MockRealImu();
        final joint = _MockRealJoint();
        final imuHz = RealFrequency()..add(100);
        addTearDown(imuHz.dispose);

        when(() => imu.quaternion).thenReturn(vm.Quaternion(0.1, 0.2, 0.3, 0.9));
        when(() => imu.gyroscope).thenReturn(vm.Vector3(0.01, -0.02, 0.03));
        when(() => imu.linearAcceleration).thenReturn(vm.Vector3(0.1, 0.2, 9.81));
        when(() => imu.projectedGravity).thenReturn(vm.Vector3(0.0, 0.0, -1.0));
        when(() => imu.isStale).thenReturn(false);
        when(() => imu.hz).thenReturn(imuHz);

        final kpValues = [
          for (var i = 0; i < 12; i++) 70.0 + i,
          0.0,
          0.0,
          0.0,
          0.0,
        ];
        final kdValues = [
          for (var i = 0; i < 12; i++) 5.0 + i * 0.1,
          3.0,
          3.0,
          3.0,
          3.0,
        ];
        when(() => joint.kpExt).thenReturn(JointsMatrix.fromList(kpValues));
        when(() => joint.kdExt).thenReturn(JointsMatrix.fromList(kdValues));

        for (var i = 0; i < jointCount; i++) {
          final isOffline = i == 3 || i == 4 || i == 5 || i == 13; // FL leg
          final canId = i < 12 ? (i % 3) + 1 : 4;
          when(() => joint.isOnline(i)).thenReturn(!isOffline);
          when(() => joint.feedbackFrequency(i)).thenReturn(isOffline ? 0 : 100);
          when(() => joint.latestReport(i)).thenReturn(
            isOffline
                ? null
                : _report(
                    canId: canId,
                    pos: i * 0.1,
                    vel: -i * 0.05,
                    torque: i * 0.2,
                    temp: 25.0 + i,
                  ),
          );
        }

        final clock = Stopwatch()..start();
        final sampler = ProprioceptiveSampler.fromHardware(
          imu: imu,
          joint: joint,
          clock: clock,
          readControl: () => const ControlTelemetrySnapshot(
            cmsState: 'grounded',
            motorOutputEnabled: false,
            controlOwner: 'none',
            criticalMotorFault: false,
            activeProfile: 'flat_w5_model89999_kp80_policy_zero_20260929',
          ),
        );
        addTearDown(sampler.dispose);

        sampler.updateVoltages([
          for (var i = 0; i < jointCount; i++)
            (i == 3 || i == 4 || i == 5 || i == 13) ? double.nan : 57.1 + i * 0.01,
        ]);

        final snap1 = sampler.sample();
        final snap2 = sampler.sample();

        expect(snap1.sequence, 1);
        expect(snap2.sequence, 2);
        expect(snap2.monotonicUs, greaterThanOrEqualTo(snap1.monotonicUs));

        expect(snap1.imu.qw, closeTo(0.9, 1e-6));
        expect(snap1.imu.gx, closeTo(0.01, 1e-6));
        expect(snap1.imu.az, closeTo(9.81, 1e-6));
        expect(snap1.imu.fresh, isTrue);

        expect(snap1.joints, hasLength(16));
        expect(() => snap1.joints.clear(), throwsUnsupportedError);
        expect(snap1.legJoints12.map((j) => j.name).toList(), [
          'FR Hip',
          'FR Thigh',
          'FR Calf',
          'FL Hip',
          'FL Thigh',
          'FL Calf',
          'RR Hip',
          'RR Thigh',
          'RR Calf',
          'RL Hip',
          'RL Thigh',
          'RL Calf',
        ]);
        expect(snap1.wheelJoints4.map((j) => j.name).toList(), [
          'FR Foot',
          'FL Foot',
          'RR Foot',
          'RL Foot',
        ]);

        // Verify FL leg offline joints reported under canonical slots [3, 4, 5, 13]
        for (final flIdx in const [3, 4, 5, 13]) {
          expect(snap1.joints[flIdx].online, isFalse);
          expect(snap1.joints[flIdx].voltageV, 0.0);
        }
        expect(snap1.joints[6].name, 'RR Hip');
        expect(snap1.joints[6].online, isTrue);
        expect(snap1.joints[6].positionRad, closeTo(0.6, 1e-6));
        expect(snap1.joints[6].voltageV, closeTo(57.16, 1e-6));
        expect(snap1.joints[6].kpCmd, closeTo(76.0, 1e-6));

        expect(snap1.control.cmsState, 'grounded');
        expect(snap1.control.motorOutputEnabled, isFalse);
      },
    );
  });

  group('ProprioceptiveSampler.watch', () {
    test(
      'starts sampling lazily on first listener and stops when cancelled',
      () {
        fakeAsync((async) {
          var sampleCalls = 0;
          final sampler = ProprioceptiveSampler(
            readImu: () {
              sampleCalls++;
              return const ImuTelemetrySnapshot(
                qw: 1,
                qx: 0,
                qy: 0,
                qz: 0,
                gx: 0,
                gy: 0,
                gz: 0,
                ax: 0,
                ay: 0,
                az: 9.8,
                pgx: 0,
                pgy: 0,
                pgz: -1,
                fresh: true,
                hz: 100,
              );
            },
            readJoint: (index, voltageV) => JointTelemetrySample(
              index: index,
              name: jointNames[index],
              positionRad: 0,
              velocityRadPerSec: 0,
              torqueNm: 0,
              temperatureC: 25,
              voltageV: voltageV,
              kpCmd: 0,
              kdCmd: 0,
              online: true,
              statusCode: 0,
              errorBits: 0,
              hz: 100,
            ),
            readControl: () => const ControlTelemetrySnapshot(
              cmsState: 'grounded',
              motorOutputEnabled: false,
              controlOwner: 'none',
              criticalMotorFault: false,
              activeProfile: 'flat',
            ),
          );

          final stream = sampler.watch(period: const Duration(milliseconds: 10));
          async.elapse(const Duration(milliseconds: 50));
          expect(sampleCalls, 0);

          final seen1 = <int>[];
          final seen2 = <int>[];
          final sub1 = stream.listen((snap) => seen1.add(snap.sequence));
          async.elapse(const Duration(milliseconds: 25));
          expect(seen1, [1, 2]);
          expect(sampleCalls, 2);

          final sub2 = stream.listen((snap) => seen2.add(snap.sequence));
          async.elapse(const Duration(milliseconds: 10));
          expect(seen1, [1, 2, 3]);
          expect(seen2, [3]);
          expect(sampleCalls, 3);

          sub1.cancel();
          async.elapse(const Duration(milliseconds: 10));
          expect(seen2, [3, 4]);
          expect(sampleCalls, 4);

          sub2.cancel();
          async.elapse(const Duration(milliseconds: 50));
          expect(sampleCalls, 4);

          sampler.dispose();
        });
      },
    );

    test('rejects non-positive watch period', () {
      final sampler = ProprioceptiveSampler(
        readImu: () => const ImuTelemetrySnapshot(
          qw: 1,
          qx: 0,
          qy: 0,
          qz: 0,
          gx: 0,
          gy: 0,
          gz: 0,
          ax: 0,
          ay: 0,
          az: 0,
          pgx: 0,
          pgy: 0,
          pgz: -1,
          fresh: false,
          hz: 0,
        ),
        readJoint: (i, v) => JointTelemetrySample(
          index: i,
          name: jointNames[i],
          positionRad: 0,
          velocityRadPerSec: 0,
          torqueNm: 0,
          temperatureC: 0,
          voltageV: v,
          kpCmd: 0,
          kdCmd: 0,
          online: false,
          statusCode: 0,
          errorBits: 0,
          hz: 0,
        ),
        readControl: () => const ControlTelemetrySnapshot(
          cmsState: 'zero',
          motorOutputEnabled: false,
          controlOwner: 'none',
          criticalMotorFault: false,
          activeProfile: '',
        ),
      );
      addTearDown(sampler.dispose);
      expect(() => sampler.watch(period: Duration.zero), throwsArgumentError);
    });
  });

  group('startSensorMonitoring canonical joint mapping', () {
    test('reports FL Hip/Thigh/Calf/Foot when FL leg (can2) drops to 0 Hz', () {
      fakeAsync((async) {
        final imu = _MockRealImu();
        final joint = _MockRealJoint();
        final arbiter = _MockControlArbiter();

        final imuHz = RealFrequency()..add(100);
        // Intentionally store raw CAN-slot order [4..7] = 0 inside frequencyWatches
        // so only feedbackFrequency(canonicalIndex) yields the canonical map.
        final rawWatches = [
          for (var slot = 0; slot < jointCount; slot++)
            RealFrequency()..add((slot >= 4 && slot <= 7) ? 0 : 100),
        ];

        when(() => imu.hz).thenReturn(imuHz);
        when(() => joint.frequencyWatches).thenReturn(rawWatches);
        for (var i = 0; i < jointCount; i++) {
          final flCanonical = i == 3 || i == 4 || i == 5 || i == 13;
          when(() => joint.feedbackFrequency(i)).thenReturn(flCanonical ? 0 : 100);
        }
        when(() => arbiter.fault(any())).thenReturn(null);

        final warnings = <String>[];
        final logSub = Logger('thunder.monitoring').onRecord.listen((rec) {
          if (rec.level == Level.WARNING) {
            warnings.add(rec.message);
          }
        });

        RealFrequency.manager.watch();
        final sub = startSensorMonitoring(
          imu: imu,
          joint: joint,
          arbiter: arbiter,
          threshold: 2,
        );

        async.elapse(const Duration(seconds: 2));

        expect(warnings, hasLength(1));
        expect(
          warnings.single,
          contains('[100, 100, 100, 0, 0, 0, 100, 100, 100, 100, 100, 100, 100, 0, 100, 100]'),
        );
        verify(
          () => arbiter.fault(
            any(
              that: contains(
                'FL Hip(0 Hz), FL Thigh(0 Hz), FL Calf(0 Hz), FL Foot(0 Hz)',
              ),
            ),
          ),
        ).called(1);

        sub.cancel();
        logSub.cancel();
        imuHz.dispose();
        for (final w in rawWatches) {
          w.dispose();
        }
        RealFrequency.manager.dispose();
      });
    });
  });
}
