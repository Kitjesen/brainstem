import 'dart:async';
import 'dart:collection';
import 'dart:math';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:logging/logging.dart';

final _log = Logger('thunder.external');

/// One external owner shares the existing motor devices with builtin control.
class ExternalRuntime {
  final bool Function() canEnter;
  final bool Function() healthy;
  final bool Function() enabled;
  final Future<void> Function() suspendBuiltin;
  final Future<void> Function() resumeBuiltin;
  final Future<void> Function() enableHardware;
  final Future<void> Function() disableHardware;
  final void Function(List<proto.ExternalJointCommand>) sendHardware;
  final void Function(List<proto.ExternalJointCommand>) validateHardware;
  final int Function() nowUs;
  final _windows = Queue<({int id, int expires})>();
  Timer? _timer;
  Future<void>? _stopping;
  String _owner = '', _token = '', _session = '', _client = '';
  String reason = 'builtin';
  bool selected = false, _expired = false, _entering = false, _enabling = false;
  bool _exiting = false;
  bool disableConfirmed = true;
  int _expires = 0, _sequence = 0, _window = 0, _lastFrame = 0, _epoch = 0;
  int _streamEpoch = 0;
  bool _streamOpen = false;
  List<proto.ExternalJointCommand>? _targets;

  ExternalRuntime({
    required this.canEnter,
    required this.healthy,
    required this.enabled,
    required this.suspendBuiltin,
    required this.resumeBuiltin,
    required this.enableHardware,
    required this.disableHardware,
    required this.sendHardware,
    required this.validateHardware,
    required this.nowUs,
  });

  bool get active =>
      selected &&
      !_expired &&
      nowUs() < _expires &&
      healthy() &&
      (!enabled() || nowUs() - _lastFrame < 100000);
  int get sequence => _sequence;
  String get sessionId => _session;
  String get clientId => _client;
  String tokenFor(String owner) => owner == _owner ? _token : '';
  int get inputWindow =>
      active && _windows.isNotEmpty && nowUs() < _windows.last.expires
      ? _windows.last.id
      : 0;

  int openStream(String owner, String token) {
    authorize(owner, token);
    if (_streamOpen) throw StateError('External command stream already open');
    _streamOpen = true;
    return ++_streamEpoch;
  }

  void closeStream(int epoch) {
    if (!_streamOpen || epoch != _streamEpoch) return;
    _streamOpen = false;
    if (!_expired) interrupt('external_stream_closed');
  }

  Future<void> enter(String owner, String client, String session) async {
    if (owner.isEmpty || client.trim().isEmpty || session.trim().isEmpty) {
      throw ArgumentError('External client and request identity are required');
    }
    if (_entering || _enabling || _exiting) {
      throw StateError('External transition in progress');
    }
    if (selected) {
      if (owner == _owner && session == _session && client == _client) return;
      check();
      if (active || enabled() || !disableConfirmed) {
        throw StateError('External controller already selected');
      }
    }
    if (!canEnter() || enabled()) {
      throw StateError(
        'External control requires Grounded, disabled motors and released control',
      );
    }
    _entering = true;
    final epoch = ++_epoch;
    selected = true;
    _streamOpen = false;
    ++_streamEpoch;
    final random = Random.secure();
    _owner = owner;
    _client = client;
    _session = session;
    _token = List<int>.generate(
      24,
      (_) => random.nextInt(256),
    ).map((value) => value.toRadixString(16).padLeft(2, '0')).join();
    try {
      await suspendBuiltin();
      if (epoch != _epoch || !canEnter() || enabled()) {
        throw StateError('External entry was superseded');
      }
      _sequence = 0;
      _targets = null;
      _windows.clear();
      _expired = false;
      _expires = nowUs() + 300000;
      disableConfirmed = true;
      reason = 'external_ready';
      _timer ??= Timer.periodic(
        const Duration(milliseconds: 20),
        (_) => check(),
      );
    } catch (_) {
      interrupt('external_entry_failed');
      await _stopping;
      rethrow;
    } finally {
      _entering = false;
    }
  }

  void authorize(String owner, String token, {bool requireActive = true}) {
    if (!selected || owner != _owner || token.isEmpty || token != _token) {
      throw StateError('External session mismatch');
    }
    if (requireActive) check();
    if (requireActive && !active) {
      throw StateError('External authority expired');
    }
  }

  void heartbeat(String owner, String token) {
    authorize(owner, token);
    _expires = nowUs() + 300000;
  }

  int grantWindow(String owner, String token) {
    authorize(owner, token);
    _windows.add((id: ++_window, expires: nowUs() + 100000));
    while (_windows.length > 8) {
      _windows.removeFirst();
    }
    return _window;
  }

  void frame(String owner, proto.ExternalFrame frame) {
    authorize(owner, frame.sessionToken);
    final sequence = frame.sequence.toInt();
    if (sequence <= _sequence) {
      throw ArgumentError('External sequence must increase');
    }
    final window = frame.inputWindow.toInt();
    if (!_windows.any(
      (entry) => entry.id == window && nowUs() < entry.expires,
    )) {
      throw StateError('External input window expired');
    }
    if (frame.targets.length != 16) {
      throw ArgumentError('External frame requires 16 joints');
    }
    for (final target in frame.targets) {
      if (![
            target.q,
            target.dq,
            target.kp,
            target.kd,
            target.tau,
          ].every((value) => value.isFinite) ||
          target.kp < 0 ||
          target.kd < 0) {
        throw ArgumentError(
          'External targets must be finite with nonnegative gains',
        );
      }
    }
    final targets = frame.targets
        .map((target) => target.deepCopy())
        .toList(growable: false);
    validateHardware(targets);
    if (enabled()) sendHardware(targets);
    _targets = targets;
    _sequence = sequence;
    _lastFrame = nowUs();
    _expires = nowUs() + 300000;
    reason = enabled() ? 'external_running' : 'external_ready';
  }

  Future<void> enable(String owner, String token) async {
    authorize(owner, token);
    if (_enabling || enabled() || !disableConfirmed) {
      throw StateError('External motor enable is not ready');
    }
    if (_targets == null || nowUs() - _lastFrame >= 100000) {
      throw StateError('External enable requires a fresh joint frame');
    }
    _enabling = true;
    final epoch = _epoch;
    try {
      await _stopping;
      await enableHardware();
      authorize(owner, token);
      if (epoch != _epoch || nowUs() - _lastFrame >= 100000 || !enabled()) {
        throw StateError('External motor enable was superseded');
      }
      sendHardware(_targets!);
      disableConfirmed = false;
      reason = 'external_running';
    } catch (_) {
      interrupt('external_enable_failed');
      await _stopping;
      rethrow;
    } finally {
      _enabling = false;
    }
  }

  Future<void> disable(String owner, String token) async {
    authorize(owner, token, requireActive: false);
    ++_epoch;
    _windows.clear();
    _targets = null;
    reason = 'external_disabled';
    await _disable();
  }

  void check() {
    if (!selected || _expired || _entering) return;
    if (!healthy()) {
      interrupt('external_safety_stop');
    } else if (nowUs() >= _expires) {
      interrupt('external_authority_expired');
    } else if (enabled() && nowUs() - _lastFrame >= 100000) {
      interrupt('external_input_timeout');
    }
  }

  void interrupt(String why) {
    if (!selected) return;
    ++_epoch;
    _expired = true;
    _windows.clear();
    _targets = null;
    reason = why;
    unawaited(
      _disable().catchError((Object error, StackTrace stack) {
        _log.severe('External motor disable failed', error, stack);
      }),
    );
  }

  Future<void> _disable() {
    final stopping = _stopping;
    if (stopping != null) return stopping;
    disableConfirmed = false;
    return _stopping = Future<void>.sync(disableHardware)
        .then((_) {
          disableConfirmed = !enabled();
          if (!disableConfirmed) {
            throw StateError('External motor disable unconfirmed');
          }
        })
        .whenComplete(() => _stopping = null);
  }

  Future<void> exit(String owner, String token) async {
    authorize(owner, token, requireActive: false);
    if (_enabling || _entering || _exiting) {
      throw StateError('External transition in progress');
    }
    _exiting = true;
    try {
      _expired = true;
      _windows.clear();
      _targets = null;
      await _disable();
      if (!disableConfirmed || enabled()) {
        throw StateError('External motor disable unconfirmed');
      }
      await resumeBuiltin();
      selected = false;
      _streamOpen = false;
      ++_streamEpoch;
      _owner = _token = _session = _client = '';
      _sequence = 0;
      reason = 'builtin';
      _timer?.cancel();
      _timer = null;
    } finally {
      _exiting = false;
    }
  }

  Future<void> shutdown() async {
    _timer?.cancel();
    _timer = null;
    if (!selected) return;
    interrupt('external_shutdown');
    await _stopping;
  }
}
