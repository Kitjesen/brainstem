import 'dart:async';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:grpc/grpc.dart';

import 'runtime.dart';

class ExternalService extends proto.RobotExternalControlServiceBase {
  final ExternalRuntime? runtime;
  final String Function(ServiceCall) principal;

  ExternalService(this.runtime, this.principal);

  ExternalRuntime get _runtime =>
      runtime ??
      (throw GrpcError.unimplemented('External joint control is unavailable'));

  proto.ExternalStatus _status(String owner, {bool includeToken = false}) {
    final r = runtime;
    return proto.ExternalStatus(
      selected: r?.selected ?? false,
      active: r?.active ?? false,
      sessionId: r?.sessionId ?? '',
      sessionToken: includeToken ? r?.tokenFor(owner) ?? '' : '',
      motorOutputEnabled: r?.enabled() ?? false,
      lastSequence: proto.ExternalStatus().lastSequence + (r?.sequence ?? 0),
      reason: r?.reason ?? 'external_unavailable',
      motorDisableConfirmed: r?.disableConfirmed ?? false,
      clientId: r?.clientId ?? '',
      inputWindow: proto.ExternalStatus().inputWindow + (r?.inputWindow ?? 0),
      jointCount: r == null ? 0 : 16,
    );
  }

  Future<T> _checked<T>(Future<T> Function() action) async {
    try {
      return await action();
    } on ArgumentError catch (error) {
      throw GrpcError.invalidArgument(error.message?.toString());
    } on StateError catch (error) {
      throw GrpcError.failedPrecondition(error.message);
    }
  }

  @override
  Future<proto.ExternalStatus> getStatus(
    ServiceCall call,
    proto.Empty request,
  ) async => _status(principal(call));

  @override
  Future<proto.ExternalStatus> enter(
    ServiceCall call,
    proto.ExternalEnterRequest request,
  ) => _checked(() async {
    final owner = principal(call);
    await _runtime.enter(owner, request.clientId, request.requestId);
    return _status(owner, includeToken: true);
  });

  @override
  Future<proto.ExternalStatus> enable(
    ServiceCall call,
    proto.ExternalSession request,
  ) => _checked(() async {
    final owner = principal(call);
    await _runtime.enable(owner, request.sessionToken);
    return _status(owner);
  });

  @override
  Future<proto.ExternalStatus> disable(
    ServiceCall call,
    proto.ExternalSession request,
  ) => _checked(() async {
    final owner = principal(call);
    await _runtime.disable(owner, request.sessionToken);
    return _status(owner);
  });

  @override
  Future<proto.ExternalStatus> heartbeat(
    ServiceCall call,
    proto.ExternalSession request,
  ) => _checked(() async {
    final owner = principal(call);
    _runtime.heartbeat(owner, request.sessionToken);
    return _status(owner);
  });

  @override
  Future<proto.ExternalStatus> exit(
    ServiceCall call,
    proto.ExternalSession request,
  ) => _checked(() async {
    final owner = principal(call);
    await _runtime.exit(owner, request.sessionToken);
    return _status(owner);
  });

  @override
  Stream<proto.ExternalStatus> control(
    ServiceCall call,
    Stream<proto.ExternalFrame> requests,
  ) async* {
    final owner = principal(call);
    final r = _runtime;
    final input = StreamIterator<proto.ExternalFrame>(requests);
    int? epoch;
    Future<void>? reading;
    Object? failure;
    bool done = false;
    try {
      if (!await input.moveNext().timeout(const Duration(milliseconds: 300))) {
        throw GrpcError.invalidArgument(
          'External stream requires a session handshake',
        );
      }
      final handshake = input.current;
      if (handshake.sequence != 0 ||
          handshake.inputWindow != 0 ||
          handshake.targets.isNotEmpty) {
        throw GrpcError.invalidArgument(
          'External first frame must be an empty session handshake',
        );
      }
      epoch = r.openStream(owner, handshake.sessionToken);
      reading = () async {
        try {
          while (await input.moveNext()) {
            final frame = input.current;
            if (frame.sessionToken != handshake.sessionToken) {
              throw StateError('External stream session changed');
            }
            r.frame(owner, frame);
          }
        } catch (error) {
          failure = error;
        } finally {
          done = true;
        }
      }();
      while (!done && r.active) {
        r.grantWindow(owner, handshake.sessionToken);
        yield _status(owner);
        await Future<void>.delayed(const Duration(milliseconds: 20));
      }
      final error = failure;
      if (error != null) throw error;
    } on ArgumentError catch (error) {
      throw GrpcError.invalidArgument(error.message?.toString());
    } on StateError catch (error) {
      throw GrpcError.failedPrecondition(error.message);
    } on TimeoutException {
      throw GrpcError.deadlineExceeded('External session handshake timed out');
    } finally {
      if (epoch != null) r.closeStream(epoch);
      await input.cancel();
      await reading;
    }
  }
}
