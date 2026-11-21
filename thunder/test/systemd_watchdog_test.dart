import 'dart:io';

import 'package:thunder/src/app/systemd_watchdog.dart';
import 'package:test/test.dart';

void main() {
  test('watchdog is disabled outside a systemd notify service', () async {
    final calls = <List<String>>[];
    final watchdog = await SystemdWatchdog.start(
      environment: const <String, String>{},
      runNotify: (arguments) async {
        calls.add(arguments);
        return ProcessResult(1, 0, '', '');
      },
    );

    expect(watchdog, isNull);
    expect(calls, isEmpty);
  });

  test('watchdog announces ready, pings, and stops its timer', () async {
    final calls = <List<String>>[];
    final watchdog = await SystemdWatchdog.start(
      environment: const {
        'NOTIFY_SOCKET': '/run/systemd/notify',
        'WATCHDOG_USEC': '90000',
      },
      runNotify: (arguments) async {
        calls.add(List<String>.of(arguments));
        return ProcessResult(1, 0, '', '');
      },
    );

    expect(watchdog, isNotNull);
    expect(calls.single, contains('--ready'));
    await Future<void>.delayed(const Duration(milliseconds: 85));
    expect(
      calls.where((args) => args.contains('--watchdog')).length,
      greaterThanOrEqualTo(2),
    );

    await watchdog!.stop();
    final countAfterStop = calls.length;
    await Future<void>.delayed(const Duration(milliseconds: 50));
    expect(calls.length, countAfterStop);
    expect(calls.last, contains('--stopping'));
  });

  test('ready notification failure fails startup', () async {
    await expectLater(
      SystemdWatchdog.start(
        environment: const {
          'NOTIFY_SOCKET': '/run/systemd/notify',
          'WATCHDOG_USEC': '6000000',
        },
        runNotify: (_) async => ProcessResult(1, 1, '', 'notify failed'),
      ),
      throwsA(isA<StateError>()),
    );
  });
}
