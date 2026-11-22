import 'dart:async';
import 'dart:io';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:frequency_watch/frequency_watch.dart';
import 'package:grpc/grpc.dart' as grpc;
import 'package:mocktail/mocktail.dart';
import 'package:robo_device/robo_device.dart';
import 'package:robo_device_proto/robo_device_proto.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';
import 'package:test/test.dart';
import 'package:thunder/src/app/local_controller.dart';
import 'package:thunder/thunder.dart';
import 'package:thunder_brain/thunder_brain.dart';
import 'package:vector_math/vector_math.dart';

class _MockCan extends Mock implements PcanController<RSEvent, RSState> {}

class _MockImu extends Mock implements RealImu {}

class _MockBrain extends Mock implements Brain {}

class _MockM extends Mock implements M {}

class _MockCall extends Mock implements grpc.ServiceCall {}

List<ExternalJointTarget> _validTargets() => List.generate(
  16,
  (i) => i < 12
      ? (q: 0.1 * (i + 1), dq: 0.25, kp: 60.0, kd: 2.5, tau: 1.5)
      : (q: 0.0, dq: 3.0, kp: 0.0, kd: 1.2, tau: 0.4),
);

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

RobotProfile _profile(String name) {
  final zeros = JointsMatrix.zero();
  return RobotProfile(
    name: name,
    description: '$name profile',
    modelPath: '$name.onnx',
    standingPose: zeros,
    sittingPose: zeros,
    inferKp: zeros,
    inferKd: zeros,
    standUpKp: zeros,
    standUpKd: zeros,
    sitDownKp: zeros,
    sitDownKd: zeros,
  );
}

void main() {
  setUpAll(() {
    registerFallbackValue(RSEvent.disable(1));
    registerFallbackValue(const A.init());
    registerFallbackValue(JointsMatrix.zero());
  });

  group('RealJoint External SafetyGate & 5-term MIT Mux', () {
    test(
      'validateExternalTargets enforces finite, RS04/RS02 MIT and profile limits',
      () {
        final feeds = List.generate(
          4,
          (_) => StreamController<RSState>.broadcast(),
        );
        final sentEvents = <int, List<RSEvent>>{0: [], 1: [], 2: [], 3: []};
        final pcans = List.generate(4, (leg) {
          final p = _MockCan();
          when(() => p.state).thenAnswer((_) => feeds[leg].stream);
          when(() => p.add(any())).thenAnswer((inv) {
            sentEvents[leg]!.add(inv.positionalArguments.single as RSEvent);
          });
          return p;
        });
        final joint = RealJoint.withControllers(pcans, allowMotorCommands: true);
        addTearDown(() async {
          joint.dispose();
          for (final f in feeds) {
            await f.close();
          }
        });

        final lower = List<double>.filled(16, -2.5);
        final upper = List<double>.filled(16, 2.5);

        final valid = _validTargets();
        joint.validateExternalTargets(valid, lower: lower, upper: upper);
        joint.sendExternalTargets(valid);

        expect(sentEvents.values.map((l) => l.length), [4, 4, 4, 4]);
        final frHip = sentEvents[0]![0] as RSEventControl;
        expect(frHip.canId, 1);
        expect(frHip.position, closeTo(0.1, 1e-6));
        expect(frHip.velocity, closeTo(0.25, 1e-6));
        expect(frHip.kp, closeTo(60.0, 1e-6));
        expect(frHip.kd, closeTo(2.5, 1e-6));
        expect(frHip.torque, closeTo(1.5, 1e-6));

        final frWheel = sentEvents[3]![3] as RSEventControl;
        expect(frWheel.canId, 4);
        expect(frWheel.velocity, closeTo(3.0, 1e-6));
        expect(frWheel.kd, closeTo(1.2, 1e-6));
        expect(frWheel.torque, closeTo(0.4, 1e-6));

        expect(
          () => joint.validateExternalTargets(valid.sublist(0, 15)),
          throwsArgumentError,
        );

        final badNan = _validTargets()
          ..[2] = (q: double.nan, dq: 0, kp: 10, kd: 1, tau: 0);
        expect(() => joint.validateExternalTargets(badNan), throwsArgumentError);

        // RS04 leg torque max is 120.0 Nm.
        final badLegTorque = _validTargets()
          ..[1] = (q: 0, dq: 0, kp: 10, kd: 1, tau: 120.5);
        expect(
          () => joint.validateExternalTargets(badLegTorque),
          throwsArgumentError,
        );

        // RS02 wheel torque max is 17.0 Nm and kd max is 5.0.
        final badWheelTorque = _validTargets()
          ..[12] = (q: 0, dq: 0, kp: 0, kd: 1, tau: 18.0);
        expect(
          () => joint.validateExternalTargets(badWheelTorque),
          throwsArgumentError,
        );
        final badWheelKd = _validTargets()
          ..[13] = (q: 0, dq: 0, kp: 0, kd: 6.0, tau: 0);
        expect(
          () => joint.validateExternalTargets(badWheelKd),
          throwsArgumentError,
        );

        // Profile joint lower/upper bounds checked when kp > 0.
        final outsideProfile = _validTargets()
          ..[0] = (q: 2.8, dq: 0, kp: 10, kd: 1, tau: 0);
        expect(
          () => joint.validateExternalTargets(
            outsideProfile,
            lower: lower,
            upper: upper,
          ),
          throwsArgumentError,
        );

        // Pure damping (kp == 0) is allowed anywhere inside MIT +-12.57 rad.
        final pureDamp = _validTargets()
          ..[0] = (q: 4.0, dq: 0, kp: 0, kd: 2, tau: 0);
        joint.validateExternalTargets(pureDamp, lower: lower, upper: upper);
      },
    );

    test(
      'sendExternalTargets fails closed when motor commands are blocked',
      () async {
        final feeds = List.generate(
          4,
          (_) => StreamController<RSState>.broadcast(),
        );
        final sent = <RSEvent>[];
        final pcans = List.generate(4, (leg) {
          final p = _MockCan();
          when(() => p.state).thenAnswer((_) => feeds[leg].stream);
          when(() => p.add(any())).thenAnswer(
            (inv) => sent.add(inv.positionalArguments.single as RSEvent),
          );
          return p;
        });
        final joint = RealJoint.withControllers(
          pcans,
          allowMotorCommands: false,
        );
        addTearDown(() async {
          joint.dispose();
          for (final f in feeds) {
            await f.close();
          }
        });

        joint.sendExternalTargets(_validTargets());
        expect(sent, isEmpty);
      },
    );
  });

  group('Two-Layer SDK Service Arbiter (Builtin + External + Safety)', () {
    const loopbackPrincipal = 'local-grpc@bsrl1';
    const devPrincipal = 'lan-0123456789abcdef0123456789abcdef@dev';
    final callOptions = grpc.CallOptions(timeout: const Duration(seconds: 3));

    late List<StreamController<RSState>> canFeeds;
    late StreamController<Iterable<Hi91State>> imuFeed;
    late RealJoint joint;
    late _MockImu imu;
    late _MockBrain brain;
    late _MockM machine;
    late StreamSubscription<History> emptySub;
    late ControlArbiter arbiter;
    late HardwareExternal hardwareExternal;
    late UnifiedCmsServer cmsServer;
    late grpc.Server grpcServer;
    late grpc.ClientChannel channel;
    late proto.RobotControlClient controlClient;
    late proto.RobotExternalControlClient externalClient;
    late void Function() pumpOnce;
    late Timer sensorPump;
    late bool motorOutputEnabled;
    late bool hardwareMotorsActive;
    late List<List<RSEvent>> recordedCan;

    setUp(() async {
      motorOutputEnabled = false;
      hardwareMotorsActive = false;
      canFeeds = List.generate(4, (_) => StreamController<RSState>.broadcast());
      imuFeed = StreamController<Iterable<Hi91State>>.broadcast();
      recordedCan = List.generate(4, (_) => <RSEvent>[]);

      final pcans = List.generate(4, (leg) {
        final p = _MockCan();
        when(() => p.state).thenAnswer((_) => canFeeds[leg].stream);
        when(() => p.clearPendingWrites()).thenReturn(null);
        when(() => p.add(any())).thenAnswer((inv) {
          final ev = inv.positionalArguments.single as RSEvent;
          recordedCan[leg].add(ev);
          if (ev is RSEventEnable) {
            hardwareMotorsActive = true;
          } else if (ev is RSEventDisable) {
            hardwareMotorsActive = false;
          }
        });
        return p;
      });
      joint = RealJoint.withControllers(pcans, allowMotorCommands: true);

      imu = _MockImu();
      when(() => imu.stateStream).thenAnswer((_) => imuFeed.stream);
      when(() => imu.gyroscope).thenReturn(Vector3.zero());
      when(() => imu.projectedGravity).thenReturn(Vector3(0, 0, -1));

      brain = _MockBrain();
      machine = _MockM();
      emptySub = Stream<History>.empty().listen((_) {});
      final gestures = GestureLibrary(standingPose: JointsMatrix.zero())
        ..registerDefaults();
      when(() => brain.gestureLibrary).thenReturn(gestures);
      when(() => brain.isModelLoaded).thenReturn(true);
      when(() => brain.standingPose).thenReturn(JointsMatrix.zero());
      when(() => machine.state).thenReturn(Grounded(emptySub));
      when(() => machine.groundedPose).thenReturn(GesturePose.lying);
      when(() => machine.profileSwitchInProgress).thenReturn(false);
      when(() => machine.isHandlingEvent).thenReturn(false);
      when(() => machine.isClosed).thenReturn(false);
      when(() => machine.commandVersion).thenReturn(0);
      when(() => machine.add(any())).thenReturn(null);

      arbiter = ControlArbiter(machine, timeout: Duration.zero);

      cmsServer = UnifiedCmsServer(
        brain: brain,
        m: machine,
        mode: CmsMode.hardware,
        arbiter: arbiter,
        motor: joint,
      );
      cmsServer.joint = joint;
      cmsServer.motorOutputEnabledProvider = () => motorOutputEnabled;
      cmsServer.onMotorEnableChanged = (v) => motorOutputEnabled = v;
      cmsServer.profileManager = ProfileManager(
        profiles: {'flat_p': _profile('flat_p'), 'stairs_p': _profile('stairs_p')},
        brain: brain,
        initial: 'flat_p',
        operatorSlots: OperatorModeSlots.fromJson({
          'flat': 'flat_p',
          'stairs': 'stairs_p',
        }),
      );

      final lower = List<double>.filled(16, -3.5);
      final upper = List<double>.filled(16, 3.5);
      hardwareExternal = HardwareExternal.create(
        joint: joint,
        imu: imu,
        arbiter: arbiter,
        enabled: () => motorOutputEnabled,
        setEnabled: (v) => motorOutputEnabled = v,
        canEnter: () =>
            !motorOutputEnabled &&
            cmsServer.profileManager?.hasFault != true &&
            !cmsServer.hasActiveGrpcLease,
        healthy: () => cmsServer.profileManager?.hasFault != true,
        lower: () => lower,
        upper: () => upper,
      );
      cmsServer.externalControl = hardwareExternal.runtime;

      grpcServer = grpc.Server.create(
        services: [
          cmsServer,
          cmsServer.recoveryService,
          cmsServer.externalService,
        ],
      );
      await grpcServer.serve(address: InternetAddress.loopbackIPv4, port: 0);
      channel = grpc.ClientChannel(
        '127.0.0.1',
        port: grpcServer.port!,
        options: const grpc.ChannelOptions(
          credentials: grpc.ChannelCredentials.insecure(),
        ),
      );
      controlClient = proto.RobotControlClient(channel);
      externalClient = proto.RobotExternalControlClient(channel);

      pumpOnce = () {
        imuFeed.add([_imuSample()]);
        for (var leg = 0; leg < 4; leg++) {
          for (var canId = 1; canId <= 4; canId++) {
            canFeeds[leg].add(_report(canId, enabled: hardwareMotorsActive));
          }
        }
      };

      // Warm up loopback HTTP/2 + gRPC JIT before starting the 100ms sensor window.
      await externalClient.getStatus(proto.Empty(), options: callOptions);
      await controlClient.getProfile(proto.Empty(), options: callOptions);

      pumpOnce();
      await Future<void>.delayed(const Duration(milliseconds: 20));
      sensorPump = Timer.periodic(
        const Duration(milliseconds: 10),
        (_) => pumpOnce(),
      );
    });

    tearDown(() async {
      await hardwareExternal.close();
      await cmsServer.dispose();
      await channel.terminate();
      await grpcServer.shutdown();
      sensorPump.cancel();
      arbiter.dispose();
      joint.dispose();
      await emptySub.cancel();
      await imuFeed.close();
      for (final f in canFeeds) {
        await f.close();
      }
    });

    test(
      'External lifecycle gates Builtin, allows Disable/Damp, and Exit restores Builtin',
      () async {
        // LAN-dev authorization fails closed without allowlisted peer + principal header.
        final lanDevServer = UnifiedCmsServer(
          brain: brain,
          m: machine,
          mode: CmsMode.hardware,
          arbiter: arbiter,
          motor: joint,
          developmentPlaintext: true,
          hardwareMotionPeerAddresses: {'192.168.66.62'},
        )..externalControl = hardwareExternal.runtime;
        addTearDown(lanDevServer.dispose);
        final unauthCall = _MockCall();
        when(() => unauthCall.remoteAddress).thenReturn(
          InternetAddress('192.168.66.62'),
        );
        when(() => unauthCall.clientCertificate).thenReturn(null);
        when(() => unauthCall.clientMetadata).thenReturn(const {});
        await expectLater(
          lanDevServer.externalService.enter(
            unauthCall,
            proto.ExternalEnterRequest(clientId: 'c', requestId: 'r0'),
          ),
          throwsA(
            isA<grpc.GrpcError>().having(
              (e) => e.code,
              'code',
              grpc.StatusCode.permissionDenied,
            ),
          ),
        );
        when(() => unauthCall.clientMetadata).thenReturn({
          'x-doso-dev-client': devPrincipal,
        });
        expect(
          await lanDevServer.externalService.getStatus(unauthCall, proto.Empty()),
          isA<proto.ExternalStatus>(),
        );

        // Authorized Enter succeeds and blocks Builtin motion/mode switching.
        pumpOnce();
        final entered = await externalClient.enter(
          proto.ExternalEnterRequest(clientId: 'cust', requestId: 'req-1'),
          options: callOptions,
        );
        expect(entered.selected, isTrue);
        expect(entered.active, isTrue);
        expect(entered.sessionToken, isNotEmpty);

        final profileDuringExt = await controlClient.getProfile(
          proto.Empty(),
          options: callOptions,
        );
        expect(profileDuringExt.activeModeId, 'external');
        expect(
          canAttachLocalController(
            grounded: true,
            motorOutputEnabled: false,
            motorEnablePending: false,
            calibrationPending: false,
            recoverySelected: false,
            externalSelected: hardwareExternal.runtime.selected,
            healthy: true,
          ),
          isFalse,
        );

        final lease = await controlClient.acquireControl(
          proto.AcquireControlRequest(clientId: loopbackPrincipal),
          options: callOptions,
        );
        expect(lease.accepted, isFalse);
        expect(lease.reason, proto.CommandRejectReason.COMMAND_REJECT_REASON_CONTROL_BUSY);

        for (final op in [
          () => controlClient.standUp(proto.Empty(), options: callOptions),
          () => controlClient.sitDown(proto.Empty(), options: callOptions),
          () => controlClient.enable(proto.Empty(), options: callOptions),
          () => controlClient.switchProfile(
            proto.ProfileRequest(name: 'stairs'),
            options: callOptions,
          ),
          () => controlClient.playGesture(
            proto.GestureRequest(name: 'bow'),
            options: callOptions,
          ),
        ]) {
          await expectLater(
            op(),
            throwsA(
              isA<grpc.GrpcError>().having(
                (e) => e.code,
                'code',
                grpc.StatusCode.failedPrecondition,
              ),
            ),
          );
        }

        // Start External control stream -> receive window -> send frame -> Enable.
        final input = StreamController<proto.ExternalFrame>();
        final output = StreamIterator(
          externalClient.control(input.stream, options: callOptions),
        );
        input.add(proto.ExternalFrame(sessionToken: entered.sessionToken));
        expect(await output.moveNext(), isTrue);
        final win = output.current.inputWindow.toInt();
        expect(win, greaterThan(0));

        final frame = proto.ExternalFrame(
          sessionToken: entered.sessionToken,
          sequence: output.current.lastSequence + 1,
          inputWindow: proto.ExternalFrame().inputWindow + win,
          targets: [
            for (var i = 0; i < 16; i++)
              proto.ExternalJointCommand(
                q: i < 12 ? 0.15 : 0.0,
                dq: i < 12 ? 0.1 : 2.0,
                kp: i < 12 ? 50.0 : 0.0,
                kd: i < 12 ? 2.0 : 1.0,
                tau: 0.5,
              ),
          ],
        );
        input.add(frame);
        while (output.current.lastSequence.toInt() < 1) {
          expect(await output.moveNext(), isTrue);
        }

        final enabledStatus = await externalClient.enable(
          proto.ExternalSession(sessionToken: entered.sessionToken),
          options: callOptions,
        );
        expect(enabledStatus.motorOutputEnabled, isTrue);
        expect(
          recordedCan.expand((l) => l).whereType<RSEventControl>().length,
          greaterThanOrEqualTo(16),
        );

        // Builtin emergency Disable / Damp always cuts External output immediately.
        await controlClient.damp(proto.Empty(), options: callOptions);
        await Future<void>.delayed(const Duration(milliseconds: 20));
        expect(hardwareExternal.runtime.active, isFalse);
        expect(motorOutputEnabled, isFalse);

        await input.close();
        while (await output.moveNext()) {}

        final exited = await externalClient.exit(
          proto.ExternalSession(sessionToken: entered.sessionToken),
          options: callOptions,
        );
        expect(exited.selected, isFalse);

        // Builtin authority is restored after Exit.
        final postExitProfile = await controlClient.getProfile(
          proto.Empty(),
          options: callOptions,
        );
        expect(postExitProfile.activeModeId, 'flat');
        // RealJoint.isOnline reads 1s frequency buckets; allow one tick after pumping.
        RealFrequency.manager.watch();
        await Future<void>.delayed(const Duration(milliseconds: 1100));
        await controlClient.enable(proto.Empty(), options: callOptions);
        expect(motorOutputEnabled, isTrue);
        when(() => machine.state).thenReturn(Standing(emptySub));
        final postLease = await controlClient.acquireControl(
          proto.AcquireControlRequest(clientId: loopbackPrincipal),
          options: callOptions,
        );
        expect(postLease.accepted, isTrue);
        await controlClient.releaseControl(
          proto.ControlLeaseRequest(token: postLease.token),
          options: callOptions,
        );
        await controlClient.disable(proto.Empty(), options: callOptions);
      },
    );

    test('YUNZHUO physical preemption immediately interrupts External', () async {
      final entered = await externalClient.enter(
        proto.ExternalEnterRequest(clientId: 'cust', requestId: 'req-yunzhuo'),
        options: callOptions,
      );
      expect(entered.active, isTrue);

      // Physical YUNZHUO stick overrides External immediately.
      expect(arbiter.command(const A.standUp(), ControlSource.yunzhuo), isTrue);
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(hardwareExternal.runtime.active, isFalse);
      expect(hardwareExternal.runtime.reason, 'preempted_by_yunzhuo');
      expect(motorOutputEnabled, isFalse);

      arbiter.release(ControlSource.yunzhuo);
      await externalClient.exit(
        proto.ExternalSession(sessionToken: entered.sessionToken),
        options: callOptions,
      );
    });
  });
}
