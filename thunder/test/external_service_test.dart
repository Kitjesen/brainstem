import 'dart:async';
import 'dart:io';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:grpc/grpc.dart' as grpc;
import 'package:test/test.dart';
import 'package:thunder/src/external/service.dart';

import 'external_runtime_test.dart' show Rig;

void main() {
  late Rig rig;
  late grpc.Server server;
  late grpc.ClientChannel channel;
  late proto.RobotExternalControlClient client;

  setUp(() async {
    rig = Rig();
    server = grpc.Server.create(
      services: [ExternalService(rig.runtime, (_) => 'driver')],
    );
    await server.serve(address: InternetAddress.loopbackIPv4, port: 0);
    channel = grpc.ClientChannel(
      '127.0.0.1',
      port: server.port!,
      options: const grpc.ChannelOptions(
        credentials: grpc.ChannelCredentials.insecure(),
      ),
    );
    client = proto.RobotExternalControlClient(
      channel,
      options: grpc.CallOptions(timeout: const Duration(seconds: 2)),
    );
    await client.enter(
      proto.ExternalEnterRequest(clientId: 'customer', requestId: 'request-1'),
    );
  });

  tearDown(() async {
    await channel.terminate();
    await server.shutdown();
    await rig.runtime.shutdown();
  });

  test(
    'stream windows accept full joint frames and disconnect closes output',
    () async {
      final input = StreamController<proto.ExternalFrame>();
      final output = StreamIterator(client.control(input.stream));
      input.add(proto.ExternalFrame(sessionToken: rig.token));
      expect(await output.moveNext(), isTrue);
      final window = output.current.inputWindow.toInt();
      expect(window, greaterThan(0));
      expect(output.current.sessionToken, isEmpty);
      input.add(rig.frame(window: window));
      while (output.current.lastSequence.toInt() < 1) {
        expect(await output.moveNext(), isTrue);
      }
      await client.enable(proto.ExternalSession(sessionToken: rig.token));
      expect(rig.enabled, isTrue);
      await input.close();
      while (await output.moveNext()) {}
      expect(rig.enabled, isFalse);
      expect(rig.runtime.selected, isTrue);
    },
  );

  test(
    'competing stream fails without interrupting the original owner',
    () async {
      final input = StreamController<proto.ExternalFrame>();
      final output = StreamIterator(client.control(input.stream));
      input.add(proto.ExternalFrame(sessionToken: rig.token));
      expect(await output.moveNext(), isTrue);
      await expectLater(
        client
            .control(Stream.value(proto.ExternalFrame(sessionToken: rig.token)))
            .toList(),
        throwsA(
          isA<grpc.GrpcError>().having(
            (e) => e.code,
            'code',
            grpc.StatusCode.failedPrecondition,
          ),
        ),
      );
      expect(rig.runtime.active, isTrue);
      rig.now = 300001;
      while (await output.moveNext()) {}
      expect(rig.runtime.active, isFalse);
      await input.close();
    },
  );

  test('nonempty handshake cannot provide initial actuator targets', () async {
    await expectLater(
      client.control(Stream.value(rig.frame())).toList(),
      throwsA(
        isA<grpc.GrpcError>().having(
          (e) => e.code,
          'code',
          grpc.StatusCode.invalidArgument,
        ),
      ),
    );
    expect(rig.runtime.sequence, 0);
    expect(rig.enabled, isFalse);
  });
}
