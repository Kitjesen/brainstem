import 'dart:async';
import 'dart:io';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:grpc/grpc.dart';
import 'package:mocktail/mocktail.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';
import 'package:test/test.dart';
import 'package:thunder/thunder.dart';
import 'package:thunder_brain/thunder_brain.dart';

class _MockBrain extends Mock implements Brain {}

class _MockM extends Mock implements M {}

class _MockServiceCall extends Mock implements ServiceCall {}

void main() {
  late _MockBrain brain;
  late _MockM m;

  setUpAll(() {
    registerFallbackValue(const A.init());
  });

  setUp(() {
    brain = _MockBrain();
    m = _MockM();
    when(() => m.profileSwitchInProgress).thenReturn(false);
    when(() => m.isHandlingEvent).thenReturn(false);
    when(() => m.commandVersion).thenReturn(0);
    when(() => m.isClosed).thenReturn(false);
    when(() => brain.isModelLoaded).thenReturn(true);
    when(() => brain.standingPose).thenReturn(JointsMatrix.zero());
  });

  test(
    'loopback server exposes GetControlStatus and leaves other RPCs unimplemented',
    () async {
      final historyCtrl = StreamController<History>();
      final sub = historyCtrl.stream.listen((_) {});
      when(() => m.state).thenReturn(Grounded(sub));
      final cms = UnifiedCmsServer(
        brain: brain,
        m: m,
        mode: CmsMode.simulation,
      );
      final server = Server.create(services: [LocalStatusService.fromCms(cms)]);
      await server.serve(address: InternetAddress.loopbackIPv4, port: 0);
      final channel = ClientChannel(
        '127.0.0.1',
        port: server.port!,
        options: const ChannelOptions(
          credentials: ChannelCredentials.insecure(),
        ),
      );
      final client = proto.RobotControlClient(channel);
      addTearDown(() async {
        await channel.shutdown();
        await server.shutdown();
        await cms.dispose();
        await sub.cancel();
        await historyCtrl.close();
      });

      final status = await client.getControlStatus(proto.Empty());
      expect(status.fsm.kind, proto.CmsStateKind.CMS_STATE_KIND_GROUNDED);
      expect(
        status.fsm.transition,
        proto.CmsTransitionKind.CMS_TRANSITION_KIND_NONE,
      );

      for (final call in [
        () => client.getProfile(proto.Empty()),
        () => client.acquireControl(
          proto.AcquireControlRequest(clientId: 'probe@tests'),
        ),
        () => client.enable(proto.Empty()),
        () => client.damp(proto.Empty()),
      ]) {
        await expectLater(
          call(),
          throwsA(
            isA<GrpcError>().having(
              (e) => e.code,
              'code',
              StatusCode.unimplemented,
            ),
          ),
        );
      }
    },
  );

  test(
    'projects Damping to Transitioning(SitDown) on :13146 while preserving Damping on CMS',
    () async {
      final historyCtrl = StreamController<History>();
      final sub = historyCtrl.stream.listen((_) {});
      when(() => m.state).thenReturn(Damping(sub));
      final cms = UnifiedCmsServer(
        brain: brain,
        m: m,
        mode: CmsMode.simulation,
      );
      final localStatus = LocalStatusService.fromCms(cms);
      final call = _MockServiceCall();
      when(() => call.remoteAddress).thenReturn(InternetAddress.loopbackIPv4);

      addTearDown(() async {
        await cms.dispose();
        await sub.cancel();
        await historyCtrl.close();
      });

      final cmsStatus = await cms.getControlStatus(call, proto.Empty());
      final projectedStatus = await localStatus.getControlStatus(
        call,
        proto.Empty(),
      );

      expect(cmsStatus.fsm.kind, proto.CmsStateKind.CMS_STATE_KIND_DAMPING);
      expect(
        projectedStatus.fsm.kind,
        proto.CmsStateKind.CMS_STATE_KIND_TRANSITIONING,
      );
      expect(
        projectedStatus.fsm.transition,
        proto.CmsTransitionKind.CMS_TRANSITION_KIND_SIT_DOWN,
      );
    },
  );

  test('rejects non-loopback caller with permissionDenied', () async {
    final historyCtrl = StreamController<History>();
    final sub = historyCtrl.stream.listen((_) {});
    when(() => m.state).thenReturn(Grounded(sub));
    final cms = UnifiedCmsServer(brain: brain, m: m, mode: CmsMode.simulation);
    final localStatus = LocalStatusService.fromCms(cms);
    final call = _MockServiceCall();
    when(() => call.remoteAddress).thenReturn(InternetAddress('192.168.66.62'));

    addTearDown(() async {
      await cms.dispose();
      await sub.cancel();
      await historyCtrl.close();
    });

    await expectLater(
      localStatus.getControlStatus(call, proto.Empty()),
      throwsA(
        isA<GrpcError>().having(
          (e) => e.code,
          'code',
          StatusCode.permissionDenied,
        ),
      ),
    );
  });
}
