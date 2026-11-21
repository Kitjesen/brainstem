import 'dart:async';
import 'dart:io';

typedef SystemdNotifyRunner =
    Future<ProcessResult> Function(List<String> arguments);

/// Sends readiness and watchdog notifications from the hardware Dart isolate.
///
/// If this isolate stalls, the timer stalls too and systemd restarts the whole
/// control-group after `WatchdogSec` expires.
final class SystemdWatchdog {
  final Duration interval;
  final SystemdNotifyRunner _runNotify;
  Timer? _timer;
  bool _notificationInFlight = false;
  bool _stopped = false;

  SystemdWatchdog._({
    required this.interval,
    required SystemdNotifyRunner runNotify,
  }) : _runNotify = runNotify;

  static Future<SystemdWatchdog?> start({
    Map<String, String>? environment,
    SystemdNotifyRunner? runNotify,
  }) async {
    final env = environment ?? Platform.environment;
    if ((env['NOTIFY_SOCKET'] ?? '').isEmpty) {
      return null;
    }
    final watchdogUsecText = env['WATCHDOG_USEC'];
    if (watchdogUsecText == null || watchdogUsecText.isEmpty) {
      throw StateError('WATCHDOG_USEC is required for brainstem.service');
    }
    final watchdogUsec = int.tryParse(watchdogUsecText);
    if (watchdogUsec == null || watchdogUsec < 3000) {
      throw StateError('invalid WATCHDOG_USEC=$watchdogUsecText');
    }
    final notifyExecutable =
        env['THUNDER_SYSTEMD_NOTIFY_BIN'] ?? '/usr/bin/systemd-notify';
    final runner =
        runNotify ??
        (arguments) =>
            Process.run(notifyExecutable, arguments, runInShell: false);
    final watchdog = SystemdWatchdog._(
      interval: Duration(microseconds: watchdogUsec ~/ 3),
      runNotify: runner,
    );
    await watchdog._notify(<String>[
      '--pid=$pid',
      '--ready',
      '--status=Brainstem gRPC and hardware loop ready',
    ]);
    watchdog._timer = Timer.periodic(
      watchdog.interval,
      (_) => unawaited(watchdog._ping()),
    );
    return watchdog;
  }

  Future<void> _notify(List<String> arguments) async {
    final result = await _runNotify(arguments);
    if (result.exitCode != 0) {
      throw StateError(
        'systemd-notify failed (${result.exitCode}): ${result.stderr}',
      );
    }
  }

  Future<void> _ping() async {
    if (_stopped || _notificationInFlight) return;
    _notificationInFlight = true;
    try {
      await _notify(<String>['--pid=$pid', '--watchdog']);
    } catch (error) {
      stderr.writeln('Brainstem watchdog notification failed: $error');
    } finally {
      _notificationInFlight = false;
    }
  }

  Future<void> stop() async {
    if (_stopped) return;
    _stopped = true;
    _timer?.cancel();
    _timer = null;
    try {
      await _notify(<String>[
        '--pid=$pid',
        '--stopping',
        '--status=Brainstem shutting down',
      ]);
    } catch (error) {
      stderr.writeln('Brainstem stopping notification failed: $error');
    }
  }
}
