import 'dart:async';
import 'dart:ffi';
import 'dart:io';

import 'package:mocktail/mocktail.dart';
import 'package:robo_device/robo_device.dart';
import 'package:robo_device_proto/robo_device_proto.dart';
import 'package:test/test.dart';
import 'package:thunder/thunder.dart';
import 'package:thunder_brain/thunder_brain.dart' show A, Grounded, History, M;
import 'package:vector_math/vector_math.dart';

class _MockCan extends Mock implements PcanController<RSEvent, RSState> {}

class _MockImu extends Mock implements RealImu {}

class _MockM extends Mock implements M {}

RSState _report(int canId, {required bool enabled}) => RSState.report(
  hostId: 255,
  canId: canId,
  status: enabled ? RSStatus.motor : RSStatus.reset,
  position: 0,
  velocity: 0,
  torque: 0,
  temperature: 28,
  errors: RSErrors1(0),
);

Hi91State _imuSample() => Hi91State(
  status: HipnucStatusFlags(0),
  temperature: 30,
  airPressure: 101.3,
  timeStamp: 1,
  acceleration: Vector3(0, 0, 9.81),
  gyroscope: Vector3.zero(),
  magneticField: Vector3.zero(),
  roll: 0,
  pitch: 0,
  yaw: 0,
  quaternion: Quaternion.identity(),
);

void main() {
  setUpAll(() {
    registerFallbackValue(RSEvent.disable(1));
    registerFallbackValue(const A.init());
  });

  test('ABI-frozen native struct sizes match doso_shm_ipc.h exactly', () {
    expect(sizeOf<NativeDosoProprioPayload>(), 592);
    expect(sizeOf<NativeDosoExternalCmdPayload>(), 672);
  });

  final libPath = Platform.environment['DOSO_SHM_IPC_LIB_PATH'];
  final hasNativeLib = libPath != null && File(libPath).existsSync();

  group(
    'Live Dart FFI <-> Rust doso_shm_ipc roundtrip',
    () {
      test('proprioception SPMC ring publishes and reads atomically', () {
        final shmName =
            '/doso_dart_proprio_test_${pid}_${DateTime.now().microsecondsSinceEpoch}';
        final writer = ShmProprioPublisher.tryOpen(
          shmName: shmName,
          libraryPath: libPath,
        );
        expect(writer, isNotNull);
        addTearDown(writer!.dispose);

        final reader = ShmProprioReader.tryOpen(
          shmName: shmName,
          libraryPath: libPath,
        );
        expect(reader, isNotNull);
        addTearDown(reader!.dispose);

        expect(reader.readLatest(), isNull);

        final snapshot = ProprioceptiveSnapshot(
          sequence: 77,
          monotonicUs: 9_876_543,
          imu: const ImuTelemetrySnapshot(
            qw: 0.99,
            qx: 0.01,
            qy: -0.02,
            qz: 0.03,
            gx: 0.11,
            gy: -0.22,
            gz: 0.33,
            ax: 0.05,
            ay: -0.04,
            az: 9.806,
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
                positionRad: i * 0.05,
                velocityRadPerSec: -i * 0.1,
                torqueNm: i * 0.25,
                temperatureC: 32.5 + i,
                voltageV: 48.2,
                kpCmd: 40.0,
                kdCmd: 1.5,
                online: i.isEven,
                statusCode: 0x200 + i,
                errorBits: 0,
                hz: 200,
              ),
          ],
          control: const ControlTelemetrySnapshot(
            cmsState: 'walking',
            motorOutputEnabled: true,
            controlOwner: 'grpc',
            criticalMotorFault: false,
            activeProfile: 'flat_w5',
          ),
        );

        expect(writer.publish(snapshot), isTrue);
        expect(writer.writeSequence, 1);

        final frame = reader.readLatest();
        expect(frame, isNotNull);
        expect(frame!.sequence, 77);
        expect(frame.monotonicUs, 9_876_543);
        expect(frame.imuQuatWxyz, [0.99, 0.01, -0.02, 0.03]);
        expect(frame.imuGyroRadS, [0.11, -0.22, 0.33]);
        expect(frame.imuAccelMS2, [0.05, -0.04, 9.806]);
        expect(frame.imuFresh, isTrue);
        expect(frame.cmsState, 3); // walking
        expect(frame.controlOwner, 1); // grpc
        expect(frame.motorOutputEnabled, isTrue);
        expect(frame.criticalMotorFault, isFalse);
        expect(frame.jointOnlineMask, 0x5555); // even bits set
        for (var i = 0; i < 16; i++) {
          expect(frame.jointQ[i], closeTo(i * 0.05, 1e-9));
          expect(frame.jointDq[i], closeTo(-i * 0.1, 1e-9));
          expect(frame.jointTau[i], closeTo(i * 0.25, 1e-9));
          expect(frame.jointTempC[i], closeTo(32.5 + i, 1e-4));
          expect(frame.jointStatus[i], 0x200 + i);
        }

        // Passing current writeSequence reports no new data.
        expect(reader.readLatest(lastSeenSeq: reader.writeSequence), isNull);
      });

      test('external MIT command Latest-Wins ring coalesces bursts', () {
        final shmName =
            '/doso_dart_cmd_test_${pid}_${DateTime.now().microsecondsSinceEpoch}';
        final writer = ShmExternalCmdWriter.tryOpen(
          shmName: shmName,
          libraryPath: libPath,
        );
        expect(writer, isNotNull);
        addTearDown(writer!.dispose);

        final reader = ShmExternalCmdReader.tryOpen(
          shmName: shmName,
          libraryPath: libPath,
        );
        expect(reader, isNotNull);
        addTearDown(reader!.dispose);

        final sessionHash = writer.hashSessionId('ext-session-alpha');
        expect(sessionHash, reader.hashSessionId('ext-session-alpha'));

        // Burst 5 frames; reader must see the latest frame (#5) immediately.
        for (var seq = 1; seq <= 5; seq++) {
          final ok = writer.publish(
            ShmExternalCmdFrame(
              sessionIdHash: sessionHash,
              inputWindow: 3,
              sequence: seq,
              monotonicUs: seq * 5000,
              q: List<double>.filled(16, seq * 0.1),
              dq: List<double>.filled(16, 0.0),
              kp: List<double>.filled(16, 40.0),
              kd: List<double>.filled(16, 1.5),
              tau: List<double>.filled(16, 0.25),
            ),
          );
          expect(ok, isTrue);
        }

        final latest = reader.readLatest();
        expect(latest, isNotNull);
        expect(latest!.sessionIdHash, sessionHash);
        expect(latest.inputWindow, 3);
        expect(latest.sequence, 5);
        expect(latest.monotonicUs, 25_000);
        expect(latest.q.first, closeTo(0.5, 1e-9));
        expect(latest.kp.last, closeTo(40.0, 1e-9));
        expect(latest.kd.last, closeTo(1.5, 1e-9));
        expect(latest.tau.last, closeTo(0.25, 1e-9));
      });

      test(
        'HardwareExternal ingests SHM MIT frames with session/window/SafetyGate enforcement',
        () async {
          final shmName =
              '/doso_dart_hw_ext_test_${pid}_${DateTime.now().microsecondsSinceEpoch}';
          final writer = ShmExternalCmdWriter.tryOpen(
            shmName: shmName,
            libraryPath: libPath,
          );
          expect(writer, isNotNull);
          addTearDown(writer!.dispose);

          final feeds = List.generate(
            4,
            (_) => StreamController<RSState>.broadcast(),
          );
          final sentEvents = <int, List<RSEvent>>{0: [], 1: [], 2: [], 3: []};
          var hwMotorsEnabled = false;
          final pcans = List.generate(4, (leg) {
            final p = _MockCan();
            when(() => p.state).thenAnswer((_) => feeds[leg].stream);
            when(() => p.clearPendingWrites()).thenReturn(null);
            when(() => p.add(any())).thenAnswer((inv) {
              final ev = inv.positionalArguments.single as RSEvent;
              sentEvents[leg]!.add(ev);
              if (ev is RSEventEnable) {
                hwMotorsEnabled = true;
              } else if (ev is RSEventDisable) {
                hwMotorsEnabled = false;
              }
            });
            return p;
          });
          final joint = RealJoint.withControllers(
            pcans,
            allowMotorCommands: true,
          );
          final imuFeed = StreamController<List<Hi91State>>.broadcast();
          final imu = _MockImu();
          when(() => imu.stateStream).thenAnswer((_) => imuFeed.stream);

          final emptySub = Stream<History>.empty().listen((_) {});
          final machine = _MockM();
          when(() => machine.state).thenReturn(Grounded(emptySub));
          when(() => machine.add(any())).thenReturn(null);
          final arbiter = ControlArbiter(machine, timeout: Duration.zero);

          var motorOutputEnabled = false;
          final hwExt = HardwareExternal.create(
            joint: joint,
            imu: imu,
            arbiter: arbiter,
            enabled: () => motorOutputEnabled,
            setEnabled: (v) => motorOutputEnabled = v,
            canEnter: () => !motorOutputEnabled,
            healthy: () => true,
            lower: () => List<double>.filled(16, -2.5),
            upper: () => List<double>.filled(16, 2.5),
            shmCmdName: shmName,
            shmLibraryPath: libPath,
            shmPollPeriod: const Duration(milliseconds: 2),
          );

          // Periodically feed healthy IMU + 16-motor CAN reports during test.
          void pumpSensors() {
            imuFeed.add([_imuSample()]);
            for (var leg = 0; leg < 4; leg++) {
              for (var cid = 1; cid <= 4; cid++) {
                feeds[leg].add(_report(cid, enabled: hwMotorsEnabled));
              }
            }
          }

          final sensorTimer = Timer.periodic(
            const Duration(milliseconds: 10),
            (_) => pumpSensors(),
          );

          addTearDown(() async {
            sensorTimer.cancel();
            await hwExt.close();
            arbiter.dispose();
            await emptySub.cancel();
            joint.dispose();
            await imuFeed.close();
            for (final f in feeds) {
              await f.close();
            }
          });

          pumpSensors();
          await Future<void>.delayed(const Duration(milliseconds: 20));

          const owner = 'local-grpc@bsrl1';
          const sessionId = 'shm-ext-session-01';
          await hwExt.runtime.enter(owner, 'rl-runner', sessionId);
          final token = hwExt.runtime.tokenFor(owner);
          final window1 = hwExt.runtime.grantWindow(owner, token);
          final sessionHash = writer.hashSessionId(sessionId);

          // 1. Wrong session hash must be ignored without faulting session.
          expect(
            writer.publish(
              ShmExternalCmdFrame(
                sessionIdHash: writer.hashSessionId('stale-other-session'),
                inputWindow: window1,
                sequence: 1,
                monotonicUs: 1000,
                q: List<double>.filled(16, 0.2),
                dq: List<double>.filled(16, 0.0),
                kp: List<double>.filled(16, 30.0),
                kd: List<double>.filled(16, 1.0),
                tau: List<double>.filled(16, 0.0),
              ),
            ),
            isTrue,
          );
          await Future<void>.delayed(const Duration(milliseconds: 20));
          expect(hwExt.runtime.sequence, 0);
          expect(hwExt.runtime.active, isTrue);

          // 2. Wrong input_window must be ignored.
          expect(
            writer.publish(
              ShmExternalCmdFrame(
                sessionIdHash: sessionHash,
                inputWindow: window1 + 99,
                sequence: 2,
                monotonicUs: 2000,
                q: List<double>.filled(16, 0.2),
                dq: List<double>.filled(16, 0.0),
                kp: List<double>.filled(16, 30.0),
                kd: List<double>.filled(16, 1.0),
                tau: List<double>.filled(16, 0.0),
              ),
            ),
            isTrue,
          );
          await Future<void>.delayed(const Duration(milliseconds: 20));
          expect(hwExt.runtime.sequence, 0);

          // 3. Valid SHM frame primes ExternalRuntime and enables hardware MIT delivery.
          final qLeg = [
            for (var i = 0; i < 16; i++) i < 12 ? 0.15 : 0.0,
          ];
          final kpLeg = [
            for (var i = 0; i < 16; i++) i < 12 ? 45.0 : 0.0,
          ];
          expect(
            writer.publish(
              ShmExternalCmdFrame(
                sessionIdHash: sessionHash,
                inputWindow: window1,
                sequence: 3,
                monotonicUs: 3000,
                q: qLeg,
                dq: List<double>.filled(16, 0.1),
                kp: kpLeg,
                kd: List<double>.filled(16, 1.5),
                tau: List<double>.filled(16, 0.2),
              ),
            ),
            isTrue,
          );
          await Future<void>.delayed(const Duration(milliseconds: 25));
          expect(hwExt.runtime.sequence, 3);

          // Now enable motors via gRPC control plane, then stream seq 4 via SHM!
          await hwExt.runtime.enable(owner, token);
          expect(motorOutputEnabled, isTrue);
          for (final l in sentEvents.values) {
            l.clear();
          }

          final window2 = hwExt.runtime.grantWindow(owner, token);
          expect(
            writer.publish(
              ShmExternalCmdFrame(
                sessionIdHash: sessionHash,
                inputWindow: window2,
                sequence: 4,
                monotonicUs: 8000,
                q: [for (var i = 0; i < 16; i++) i < 12 ? 0.25 : 0.0],
                dq: List<double>.filled(16, 0.2),
                kp: kpLeg,
                kd: List<double>.filled(16, 1.8),
                tau: List<double>.filled(16, 0.35),
              ),
            ),
            isTrue,
          );
          await Future<void>.delayed(const Duration(milliseconds: 25));
          expect(hwExt.runtime.sequence, 4);
          final controls = sentEvents[0]!.whereType<RSEventControl>().toList();
          expect(controls, isNotEmpty);
          expect(controls.first.position, closeTo(0.25, 1e-6));
          expect(controls.first.kp, closeTo(45.0, 1e-6));
          expect(controls.first.kd, closeTo(1.8, 1e-6));
          expect(controls.first.torque, closeTo(0.35, 1e-6));

          // 4. Out-of-limits SHM target must fail closed via SafetyGate and disable motors.
          expect(
            writer.publish(
              ShmExternalCmdFrame(
                sessionIdHash: sessionHash,
                inputWindow: window2,
                sequence: 5,
                monotonicUs: 13000,
                q: List<double>.filled(16, 9.9), // exceeds +-2.5 limit!
                dq: List<double>.filled(16, 0.0),
                kp: kpLeg,
                kd: List<double>.filled(16, 1.5),
                tau: List<double>.filled(16, 0.0),
              ),
            ),
            isTrue,
          );
          await Future<void>.delayed(const Duration(milliseconds: 30));
          expect(hwExt.runtime.active, isFalse);
          expect(hwExt.runtime.reason, 'external_shm_invalid_targets');
          expect(motorOutputEnabled, isFalse);
        },
      );

      test('zero-alloc readLatestView reuses single view instance across frames', () {
        final shmName =
            '/doso_dart_view_test_${pid}_${DateTime.now().microsecondsSinceEpoch}';
        final writer = ShmExternalCmdWriter.tryOpen(
          shmName: shmName,
          libraryPath: libPath,
        );
        expect(writer, isNotNull);
        addTearDown(writer!.dispose);

        final reader = ShmExternalCmdReader.tryOpen(
          shmName: shmName,
          libraryPath: libPath,
        );
        expect(reader, isNotNull);
        addTearDown(reader!.dispose);

        expect(reader.readLatestView(), isNull);

        expect(
          writer.publish(
            ShmExternalCmdFrame(
              sessionIdHash: 0x1234,
              inputWindow: 1,
              sequence: 10,
              monotonicUs: 1000,
              q: List<double>.filled(16, 0.25),
              dq: List<double>.filled(16, 0.5),
              kp: List<double>.filled(16, 40.0),
              kd: List<double>.filled(16, 1.5),
              tau: List<double>.filled(16, 0.1),
            ),
          ),
          isTrue,
        );
        final v1 = reader.readLatestView(lastSeenSeq: 0);
        expect(v1, isNotNull);
        expect(v1!.sequence, 10);
        expect(v1.q[0], closeTo(0.25, 1e-9));

        expect(
          writer.publish(
            ShmExternalCmdFrame(
              sessionIdHash: 0x1234,
              inputWindow: 1,
              sequence: 11,
              monotonicUs: 2000,
              q: List<double>.filled(16, -0.35),
              dq: List<double>.filled(16, -0.2),
              kp: List<double>.filled(16, 35.0),
              kd: List<double>.filled(16, 2.0),
              tau: List<double>.filled(16, 0.2),
            ),
          ),
          isTrue,
        );
        final v2 = reader.readLatestView(lastSeenSeq: 1);
        expect(v2, isNotNull);
        // Must return the exact same pre-allocated view instance (zero alloc).
        expect(identical(v1, v2), isTrue);
        expect(v2!.sequence, 11);
        expect(v2.q[0], closeTo(-0.35, 1e-9));
        expect(v2.kd[15], closeTo(2.0, 1e-9));
      });
    },
    skip: hasNativeLib
        ? false
        : 'Set DOSO_SHM_IPC_LIB_PATH to run live Rust FFI roundtrip tests',
  );
}
