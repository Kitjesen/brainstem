import 'dart:async';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:test/test.dart';
import 'package:thunder/src/external/runtime.dart';

class Rig {
  int now = 0, suspends = 0, resumes = 0, enables = 0, disables = 0;
  bool ready = true, healthy = true, enabled = false;
  Completer<void>? enabling;
  Completer<void>? resuming;
  final sent = <List<proto.ExternalJointCommand>>[];
  late final runtime = ExternalRuntime(
    canEnter: () => ready,
    healthy: () => healthy,
    enabled: () => enabled,
    suspendBuiltin: () async => suspends++,
    resumeBuiltin: () async {
      await resuming?.future;
      resumes++;
    },
    enableHardware: () async {
      enables++;
      await enabling?.future;
      enabled = true;
    },
    disableHardware: () async {
      disables++;
      enabled = false;
    },
    sendHardware: (targets) => sent.add(targets),
    validateHardware: (_) {},
    nowUs: () => now,
  );

  String get token => runtime.tokenFor('driver');
  Future<void> enter() => runtime.enter('driver', 'customer', 'request-1');
  proto.ExternalFrame frame({int sequence = 1, int? window, int count = 16}) =>
      proto.ExternalFrame(
        sessionToken: token,
        sequence: proto.ExternalFrame().sequence + sequence,
        inputWindow:
            proto.ExternalFrame().inputWindow +
            (window ?? runtime.grantWindow('driver', token)),
        targets: List.generate(
          count,
          (i) => proto.ExternalJointCommand(
            q: i / 10,
            dq: 0.2,
            kp: 2,
            kd: 0.1,
            tau: 0.3,
          ),
        ),
      );
  Future<void> start() async {
    await enter();
    runtime.frame('driver', frame());
    await runtime.enable('driver', token);
  }
}

void main() {
  late Rig rig;
  setUp(() => rig = Rig());
  tearDown(() => rig.runtime.shutdown());

  test(
    'enter suspends builtin without enabling and exact retry preserves session',
    () async {
      await rig.enter();
      final token = rig.token;
      await rig.enter();
      expect(rig.runtime.selected, isTrue);
      expect(rig.runtime.active, isTrue);
      expect(rig.suspends, 1);
      expect(rig.token, token);
      expect(rig.enables, 0);
      expect(rig.runtime.tokenFor('other'), isEmpty);
      await expectLater(
        rig.runtime.enter('driver', 'other', 'request-2'),
        throwsStateError,
      );
    },
  );

  test('entry needs grounded disabled and released hardware', () async {
    rig.ready = false;
    await expectLater(rig.enter(), throwsStateError);
    expect(rig.suspends, 0);
    rig.ready = true;
    rig.enabled = true;
    await expectLater(rig.enter(), throwsStateError);
    expect(rig.suspends, 0);
  });

  test(
    'fresh full frame precedes explicit enable and all five columns survive',
    () async {
      await rig.enter();
      await expectLater(
        rig.runtime.enable('driver', rig.token),
        throwsStateError,
      );
      rig.runtime.frame('driver', rig.frame());
      expect(rig.sent, isEmpty);
      await rig.runtime.enable('driver', rig.token);
      expect(rig.enabled, isTrue);
      expect(rig.sent.single[15].q, 1.5);
      expect(rig.sent.single[15].dq, 0.2);
      expect(rig.sent.single[15].tau, 0.3);
      expect(rig.resumes, 0);
    },
  );

  test('session token and frame sequence protect the active owner', () async {
    await rig.start();
    expect(
      () => rig.runtime.frame('other', rig.frame(sequence: 2)),
      throwsStateError,
    );
    expect(() => rig.runtime.frame('driver', rig.frame()), throwsArgumentError);
    expect(rig.sent, hasLength(1));
    expect(rig.runtime.sequence, 1);
  });

  test(
    'window expiry and malformed targets do not change accepted sequence',
    () async {
      await rig.enter();
      final old = rig.frame();
      rig.now = 100001;
      expect(() => rig.runtime.frame('driver', old), throwsStateError);
      expect(
        () => rig.runtime.frame('driver', rig.frame(count: 15)),
        throwsArgumentError,
      );
      final bad = rig.frame()..targets.first.q = double.nan;
      expect(() => rig.runtime.frame('driver', bad), throwsArgumentError);
      final negative = rig.frame()..targets.first.kp = -1;
      expect(() => rig.runtime.frame('driver', negative), throwsArgumentError);
      expect(rig.runtime.sequence, 0);
    },
  );

  test('heartbeat cannot keep old enabled targets alive', () async {
    await rig.start();
    rig.now = 100001;
    expect(() => rig.runtime.heartbeat('driver', rig.token), throwsStateError);
    await Future<void>.delayed(Duration.zero);
    expect(rig.enabled, isFalse);
    expect(rig.runtime.active, isFalse);
    expect(rig.runtime.selected, isTrue);
    expect(rig.runtime.reason, 'external_input_timeout');
    expect(rig.runtime.inputWindow, 0);
    expect(rig.resumes, 0);
  });

  test('window updates do not renew an idle external session', () async {
    await rig.enter();
    rig.runtime.grantWindow('driver', rig.token);
    rig.now = 300001;
    rig.runtime.check();
    await Future<void>.delayed(Duration.zero);
    expect(rig.runtime.active, isFalse);
    expect(rig.enabled, isFalse);
    expect(rig.runtime.selected, isTrue);
  });

  test(
    'disable clears queued targets and old windows while preserving external mode',
    () async {
      await rig.start();
      final old = rig.frame(sequence: 2);
      await rig.runtime.disable('driver', rig.token);
      expect(rig.runtime.active, isTrue);
      expect(rig.runtime.selected, isTrue);
      expect(rig.enabled, isFalse);
      expect(() => rig.runtime.frame('driver', old), throwsStateError);
      await expectLater(
        rig.runtime.enable('driver', rig.token),
        throwsStateError,
      );
      rig.runtime.frame('driver', rig.frame(sequence: 3));
      await rig.runtime.enable('driver', rig.token);
      expect(rig.enabled, isTrue);
    },
  );

  test(
    'disconnect closes output and stale stream cleanup cannot stop a new session',
    () async {
      await rig.start();
      final stream = rig.runtime.openStream('driver', rig.token);
      expect(
        () => rig.runtime.openStream('driver', rig.token),
        throwsStateError,
      );
      rig.runtime.closeStream(stream);
      await Future<void>.delayed(Duration.zero);
      expect(rig.enabled, isFalse);
      await rig.runtime.exit('driver', rig.token);
      await rig.runtime.enter('driver', 'customer', 'request-2');
      rig.runtime.closeStream(stream);
      expect(rig.runtime.active, isTrue);
    },
  );

  test('explicit exit confirms disabled before builtin resumes', () async {
    await rig.start();
    await rig.runtime.exit('driver', rig.token);
    expect(rig.enabled, isFalse);
    expect(rig.runtime.disableConfirmed, isTrue);
    expect(rig.resumes, 1);
    expect(rig.runtime.selected, isFalse);
    expect(rig.runtime.sessionId, isEmpty);
  });

  test('lost session can be replaced while builtin stays suspended', () async {
    await rig.start();
    final oldToken = rig.token;
    final oldStream = rig.runtime.openStream('driver', oldToken);
    rig.now = 300001;
    rig.runtime.check();
    await Future<void>.delayed(Duration.zero);
    await rig.enter(); // An exact retry recovers the inactive handle only.
    expect(rig.token, oldToken);
    expect(rig.runtime.active, isFalse);
    await rig.runtime.enter('driver', 'customer', 'request-2');
    expect(rig.token, isNot(oldToken));
    final stream = rig.runtime.openStream('driver', rig.token);
    rig.runtime.closeStream(oldStream);
    expect(rig.runtime.active, isTrue);
    expect(() => rig.runtime.heartbeat('driver', oldToken), throwsStateError);
    await expectLater(rig.runtime.exit('driver', oldToken), throwsStateError);
    expect(rig.resumes, 0);
    expect(rig.enabled, isFalse);
    expect(rig.runtime.sequence, 0);
    await rig.runtime.exit('driver', rig.token);
    rig.runtime.closeStream(stream);
    expect(rig.resumes, 1);
    expect(rig.runtime.selected, isFalse);
  });

  test('fault and delayed enable cannot reopen output', () async {
    await rig.enter();
    rig.runtime.frame('driver', rig.frame());
    rig.enabling = Completer<void>();
    final enabling = rig.runtime.enable('driver', rig.token);
    final rejected = expectLater(enabling, throwsStateError);
    await Future<void>.delayed(Duration.zero);
    rig.healthy = false;
    rig.runtime.check();
    await Future<void>.delayed(Duration.zero);
    rig.enabling!.complete();
    await rejected;
    expect(rig.enabled, isFalse);
    expect(rig.sent, isEmpty);
    expect(rig.resumes, 0);
  });

  test('disable cancels delayed motor enable', () async {
    await rig.enter();
    rig.runtime.frame('driver', rig.frame());
    rig.enabling = Completer<void>();
    final enable = expectLater(
      rig.runtime.enable('driver', rig.token),
      throwsStateError,
    );
    await Future<void>.delayed(Duration.zero);
    await rig.runtime.disable('driver', rig.token);
    rig.enabling!.complete();
    await enable;
    expect(rig.enabled, isFalse);
    expect(rig.sent, isEmpty);
  });

  test('exit holds mode transition until builtin resume finishes', () async {
    await rig.enter();
    rig.resuming = Completer<void>();
    final exit = rig.runtime.exit('driver', rig.token);
    await Future<void>.delayed(Duration.zero);
    await expectLater(
      rig.runtime.enter('driver', 'customer', 'request-2'),
      throwsStateError,
    );
    await expectLater(rig.runtime.exit('driver', rig.token), throwsStateError);
    rig.resuming!.complete();
    await exit;
    expect(rig.runtime.selected, isFalse);
  });
}
