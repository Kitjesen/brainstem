import 'dart:async';

import 'package:brainstem_api/brainstem_api.dart' as proto;
import 'package:grpc/grpc.dart';

import 'unified_cms_server.dart';

/// Loopback-only read-only status endpoint (e.g. `:13146` for `doso-cloud-link`).
///
/// Only `GetControlStatus` is exposed; every control, lease, motor, and
/// telemetry RPC stays unimplemented on this listener.
class LocalStatusService extends Service {
  final FutureOr<proto.ControlStatus> Function(
    ServiceCall call,
    proto.Empty request,
  )
  _readControlStatus;

  LocalStatusService(this._readControlStatus) {
    $addMethod(
      ServiceMethod<proto.Empty, proto.ControlStatus>(
        'GetControlStatus',
        _getControlStatusPre,
        false,
        false,
        (List<int> value) => proto.Empty.fromBuffer(value),
        (proto.ControlStatus value) => value.writeToBuffer(),
      ),
    );
  }

  factory LocalStatusService.fromCms(UnifiedCmsServer cms) =>
      LocalStatusService(cms.getControlStatus);

  @override
  String get $name => 'brainstem.api.v1.RobotControl';

  Future<proto.ControlStatus> _getControlStatusPre(
    ServiceCall call,
    Future<proto.Empty> request,
  ) async {
    return getControlStatus(call, await request);
  }

  Future<proto.ControlStatus> getControlStatus(
    ServiceCall call,
    proto.Empty request,
  ) async {
    final remote = call.remoteAddress;
    if (remote != null && !remote.isLoopback) {
      throw GrpcError.permissionDenied(
        'Local status endpoint is loopback-only',
      );
    }
    final status = await _readControlStatus(call, request);
    // Existing cloud-link schema validates enum indices 0..4 (ZERO..TRANSITIONING);
    // project internal Damping to Transitioning(SitDown) on :13146 without
    // altering :13145 semantics.
    if (status.hasFsm() &&
        status.fsm.kind == proto.CmsStateKind.CMS_STATE_KIND_DAMPING) {
      return status.deepCopy()
        ..fsm = proto.CmsState(
          kind: proto.CmsStateKind.CMS_STATE_KIND_TRANSITIONING,
          transition: proto.CmsTransitionKind.CMS_TRANSITION_KIND_SIT_DOWN,
        );
    }
    return status;
  }
}
