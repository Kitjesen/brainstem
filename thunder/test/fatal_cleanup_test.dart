import 'dart:io';

import 'package:thunder/src/app/fatal_cleanup.dart';
import 'package:test/test.dart';

void main() {
  test('best-effort cleanup continues after an earlier action fails', () async {
    final calls = <String>[];
    final errors = <Object>[];

    await runBestEffortCleanup([
      () => calls.add('motor-disable'),
      () {
        calls.add('watchdog');
        throw StateError('watchdog stop failed');
      },
      () async => calls.add('grpc-shutdown'),
    ], onError: (error, _) => errors.add(error));

    expect(calls, ['motor-disable', 'watchdog', 'grpc-shutdown']);
    expect(errors, hasLength(1));
  });

  test('opened joint is registered before fallible server startup', () {
    final sourceFile = [
      File('bin/thunder.dart'),
      File('thunder/bin/thunder.dart'),
    ].firstWhere((candidate) => candidate.existsSync());
    final source = sourceFile.readAsStringSync();

    final jointOpened = source.indexOf('final jointOpened = joint.open();');
    final cleanupRegistered = source.indexOf('_jointForCleanup = joint;');
    final grpcStarted = source.indexOf(
      'grpcServer = await bindWhenAddressAvailable(',
    );

    expect(jointOpened, greaterThanOrEqualTo(0));
    expect(cleanupRegistered, greaterThan(jointOpened));
    expect(grpcStarted, greaterThanOrEqualTo(0));
    expect(cleanupRegistered, lessThan(grpcStarted));
  });

  test('fatal cleanup disables motors before awaiting other resources', () {
    final sourceFile = [
      File('bin/thunder.dart'),
      File('thunder/bin/thunder.dart'),
    ].firstWhere((candidate) => candidate.existsSync());
    final source = sourceFile.readAsStringSync();
    final cleanupStart = source.indexOf(
      'Future<void> _cleanupAfterUncaughtError()',
    );
    final motorDisable = source.indexOf(
      '() => _jointForCleanup?.disable()',
      cleanupStart,
    );
    final watchdogStop = source.indexOf(
      'await watchdog.stop().timeout',
      cleanupStart,
    );

    expect(cleanupStart, greaterThanOrEqualTo(0));
    expect(motorDisable, greaterThan(cleanupStart));
    expect(motorDisable, lessThan(watchdogStop));
  });

  test('graceful shutdown disables motors before stopping watchdog', () {
    final sourceFile = [
      File('bin/thunder.dart'),
      File('thunder/bin/thunder.dart'),
    ].firstWhere((candidate) => candidate.existsSync());
    final source = sourceFile.readAsStringSync();
    final shutdownStart = source.indexOf(
      'Future<void> handle(ProcessSignal signal)',
    );
    final motorDisable = source.indexOf('await joint.disable();', shutdownStart);
    final watchdogStop = source.indexOf(
      'await getSystemdWatchdog()?.stop().timeout',
      shutdownStart,
    );

    expect(shutdownStart, greaterThanOrEqualTo(0));
    expect(motorDisable, greaterThan(shutdownStart));
    expect(motorDisable, lessThan(watchdogStop));
  });
}
