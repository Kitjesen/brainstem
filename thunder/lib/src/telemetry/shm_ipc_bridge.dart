import 'dart:ffi';
import 'dart:io';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';
import 'package:logging/logging.dart';

import '../real_imu.dart';
import '../real_joint.dart';
import 'proprioceptive_snapshot.dart';

final _log = Logger('thunder.shm_ipc_bridge');

/// Number of canonical joints matching `DOSO_SHM_JOINTS` in `doso_shm_ipc.h`.
const int dosoShmJointCount = 16;

/// Default POSIX shared memory name for proprioception telemetry.
const String defaultProprioShmName = '/doso_proprio_v1';

/// Default POSIX shared memory name for 200Hz–1kHz external MIT commands.
const String defaultExternalCmdShmName = '/doso_ext_cmd_v1';

/// ABI-frozen Board-A proprioceptive frame matching `DosoProprioPayload` in
/// `DOSO-SDK/bridges/doso-shm-ipc/include/doso_shm_ipc.h` (exact size: 592 B).
final class NativeDosoProprioPayload extends Struct {
  @Uint64()
  external int sequence;

  @Uint64()
  external int monotonicUs;

  @Array(4)
  external Array<Double> imuQuatWxyz;

  @Array(3)
  external Array<Double> imuGyroRadS;

  @Array(3)
  external Array<Double> imuAccelMS2;

  @Array(16)
  external Array<Double> jointQ;

  @Array(16)
  external Array<Double> jointDq;

  @Array(16)
  external Array<Double> jointTau;

  @Array(16)
  external Array<Float> jointTempC;

  @Array(16)
  external Array<Uint16> jointStatus;

  @Uint16()
  external int jointOnlineMask;

  @Uint8()
  external int imuFresh;

  @Uint8()
  external int cmsState;

  @Uint8()
  external int controlOwner;

  @Uint8()
  external int motorOutputEnabled;

  @Uint8()
  external int criticalMotorFault;

  @Array(9)
  external Array<Uint8> reserved;
}

/// ABI-frozen 200Hz–1kHz external MIT command frame matching
/// `DosoExternalCmdPayload` in `doso_shm_ipc.h` (exact size: 672 B).
final class NativeDosoExternalCmdPayload extends Struct {
  @Uint64()
  external int sessionIdHash;

  @Uint64()
  external int inputWindow;

  @Uint64()
  external int sequence;

  @Uint64()
  external int monotonicUs;

  @Array(16)
  external Array<Double> q;

  @Array(16)
  external Array<Double> dq;

  @Array(16)
  external Array<Double> kp;

  @Array(16)
  external Array<Double> kd;

  @Array(16)
  external Array<Double> tau;
}

final class _DosoProprioShmHandle extends Opaque {}

final class _DosoExternalCmdShmHandle extends Opaque {}

typedef _OpenProprioNative =
    Pointer<_DosoProprioShmHandle> Function(Pointer<Utf8>);
typedef _OpenProprioDart =
    Pointer<_DosoProprioShmHandle> Function(Pointer<Utf8>);

typedef _CloseProprioNative = Void Function(Pointer<_DosoProprioShmHandle>);
typedef _CloseProprioDart = void Function(Pointer<_DosoProprioShmHandle>);

typedef _PublishProprioNative =
    Int32 Function(
      Pointer<_DosoProprioShmHandle>,
      Pointer<NativeDosoProprioPayload>,
    );
typedef _PublishProprioDart =
    int Function(
      Pointer<_DosoProprioShmHandle>,
      Pointer<NativeDosoProprioPayload>,
    );

typedef _ReadProprioNative =
    Int32 Function(
      Pointer<_DosoProprioShmHandle>,
      Uint64,
      Pointer<NativeDosoProprioPayload>,
    );
typedef _ReadProprioDart =
    int Function(
      Pointer<_DosoProprioShmHandle>,
      int,
      Pointer<NativeDosoProprioPayload>,
    );

typedef _WriteSeqProprioNative =
    Uint64 Function(Pointer<_DosoProprioShmHandle>);
typedef _WriteSeqProprioDart = int Function(Pointer<_DosoProprioShmHandle>);

typedef _OpenCmdNative =
    Pointer<_DosoExternalCmdShmHandle> Function(Pointer<Utf8>);
typedef _OpenCmdDart =
    Pointer<_DosoExternalCmdShmHandle> Function(Pointer<Utf8>);

typedef _CloseCmdNative = Void Function(Pointer<_DosoExternalCmdShmHandle>);
typedef _CloseCmdDart = void Function(Pointer<_DosoExternalCmdShmHandle>);

typedef _PublishCmdNative =
    Int32 Function(
      Pointer<_DosoExternalCmdShmHandle>,
      Pointer<NativeDosoExternalCmdPayload>,
    );
typedef _PublishCmdDart =
    int Function(
      Pointer<_DosoExternalCmdShmHandle>,
      Pointer<NativeDosoExternalCmdPayload>,
    );

typedef _ReadCmdNative =
    Int32 Function(
      Pointer<_DosoExternalCmdShmHandle>,
      Uint64,
      Pointer<NativeDosoExternalCmdPayload>,
    );
typedef _ReadCmdDart =
    int Function(
      Pointer<_DosoExternalCmdShmHandle>,
      int,
      Pointer<NativeDosoExternalCmdPayload>,
    );

typedef _WriteSeqCmdNative =
    Uint64 Function(Pointer<_DosoExternalCmdShmHandle>);
typedef _WriteSeqCmdDart = int Function(Pointer<_DosoExternalCmdShmHandle>);

typedef _Fnv1a64Native = Uint64 Function(Pointer<Uint8>, IntPtr);
typedef _Fnv1a64Dart = int Function(Pointer<Uint8>, int);

/// Loaded bindings to `libdoso_shm_ipc.so` / `doso_shm_ipc.dll`.
class DosoShmIpcBindings {
  final DynamicLibrary library;

  late final _OpenProprioDart _proprioOpenWriter = library
      .lookupFunction<_OpenProprioNative, _OpenProprioDart>(
        'doso_shm_proprio_open_writer',
      );
  late final _OpenProprioDart _proprioOpenReader = library
      .lookupFunction<_OpenProprioNative, _OpenProprioDart>(
        'doso_shm_proprio_open_reader',
      );
  late final _CloseProprioDart _proprioClose = library
      .lookupFunction<_CloseProprioNative, _CloseProprioDart>(
        'doso_shm_proprio_close',
      );
  late final _PublishProprioDart _proprioPublish = library
      .lookupFunction<_PublishProprioNative, _PublishProprioDart>(
        'doso_shm_proprio_publish',
        isLeaf: true,
      );
  late final _ReadProprioDart _proprioReadLatest = library
      .lookupFunction<_ReadProprioNative, _ReadProprioDart>(
        'doso_shm_proprio_read_latest',
        isLeaf: true,
      );
  late final _WriteSeqProprioDart _proprioWriteSeq = library
      .lookupFunction<_WriteSeqProprioNative, _WriteSeqProprioDart>(
        'doso_shm_proprio_write_seq',
        isLeaf: true,
      );

  late final _OpenCmdDart _cmdOpenWriter = library
      .lookupFunction<_OpenCmdNative, _OpenCmdDart>('doso_shm_cmd_open_writer');
  late final _OpenCmdDart _cmdOpenReader = library
      .lookupFunction<_OpenCmdNative, _OpenCmdDart>('doso_shm_cmd_open_reader');
  late final _CloseCmdDart _cmdClose = library
      .lookupFunction<_CloseCmdNative, _CloseCmdDart>('doso_shm_cmd_close');
  late final _PublishCmdDart _cmdPublish = library
      .lookupFunction<_PublishCmdNative, _PublishCmdDart>(
        'doso_shm_cmd_publish',
        isLeaf: true,
      );
  late final _ReadCmdDart _cmdReadLatest = library
      .lookupFunction<_ReadCmdNative, _ReadCmdDart>(
        'doso_shm_cmd_read_latest',
        isLeaf: true,
      );
  late final _WriteSeqCmdDart _cmdWriteSeq = library
      .lookupFunction<_WriteSeqCmdNative, _WriteSeqCmdDart>(
        'doso_shm_cmd_write_seq',
        isLeaf: true,
      );

  late final _Fnv1a64Dart _fnv1a64Raw = library
      .lookupFunction<_Fnv1a64Native, _Fnv1a64Dart>(
        'doso_shm_fnv1a_64',
        isLeaf: true,
      );

  DosoShmIpcBindings._(this.library);

  static String _defaultLibraryName() {
    if (Platform.isWindows) return 'doso_shm_ipc.dll';
    if (Platform.isMacOS) return 'libdoso_shm_ipc.dylib';
    return 'libdoso_shm_ipc.so';
  }

  /// Opens `doso_shm_ipc` from [libraryPath], `DOSO_SHM_IPC_LIB_PATH`, or
  /// the OS dynamic linker search path. Returns `null` if unavailable.
  static DosoShmIpcBindings? tryLoad({String? libraryPath}) {
    final candidate =
        libraryPath ??
        Platform.environment['DOSO_SHM_IPC_LIB_PATH'] ??
        _defaultLibraryName();
    try {
      return DosoShmIpcBindings._(DynamicLibrary.open(candidate));
    } catch (error) {
      _log.fine('Could not load doso_shm_ipc library "$candidate": $error');
      return null;
    }
  }

  /// Computes the ABI-frozen FNV-1a 64-bit hash used to bind SHM external
  /// command frames to an active gRPC `session_id`.
  int fnv1a64(String value) {
    final ptr = value.toNativeUtf8();
    try {
      return _fnv1a64Raw(ptr.cast<Uint8>(), ptr.length);
    } finally {
      calloc.free(ptr);
    }
  }
}

/// Encodes [ControlTelemetrySnapshot.cmsState] into the ABI-frozen uint8 code.
int encodeShmCmsState(String cmsState) => switch (cmsState) {
  'zero' => 0,
  'grounded' => 1,
  'standing' => 2,
  'walking' => 3,
  'transitioning' => 4,
  'damping' => 5,
  _ => 0,
};

/// Encodes [ControlTelemetrySnapshot.controlOwner] into the ABI-frozen uint8 code.
int encodeShmControlOwner(String controlOwner) => switch (controlOwner) {
  'grpc' => 1,
  'yunzhuo' => 2,
  _ => 0,
};

/// Decoded snapshot of a `DosoProprioPayload` read from shared memory.
class ShmProprioFrame {
  final int sequence;
  final int monotonicUs;
  final List<double> imuQuatWxyz;
  final List<double> imuGyroRadS;
  final List<double> imuAccelMS2;
  final List<double> jointQ;
  final List<double> jointDq;
  final List<double> jointTau;
  final List<double> jointTempC;
  final List<int> jointStatus;
  final int jointOnlineMask;
  final bool imuFresh;
  final int cmsState;
  final int controlOwner;
  final bool motorOutputEnabled;
  final bool criticalMotorFault;

  const ShmProprioFrame({
    required this.sequence,
    required this.monotonicUs,
    required this.imuQuatWxyz,
    required this.imuGyroRadS,
    required this.imuAccelMS2,
    required this.jointQ,
    required this.jointDq,
    required this.jointTau,
    required this.jointTempC,
    required this.jointStatus,
    required this.jointOnlineMask,
    required this.imuFresh,
    required this.cmsState,
    required this.controlOwner,
    required this.motorOutputEnabled,
    required this.criticalMotorFault,
  });
}

/// Decoded snapshot of a `DosoExternalCmdPayload` from shared memory.
class ShmExternalCmdFrame {
  final int sessionIdHash;
  final int inputWindow;
  final int sequence;
  final int monotonicUs;
  final List<double> q;
  final List<double> dq;
  final List<double> kp;
  final List<double> kd;
  final List<double> tau;

  const ShmExternalCmdFrame({
    required this.sessionIdHash,
    required this.inputWindow,
    required this.sequence,
    required this.monotonicUs,
    required this.q,
    required this.dq,
    required this.kp,
    required this.kd,
    required this.tau,
  });
}

/// Reusable zero-allocation view over a `DosoExternalCmdPayload` decoded from
/// shared memory. Backed by fixed-length [Float64List] buffers so 200Hz–1kHz
/// readers incur zero Dart heap allocations per tick.
class ShmExternalCmdView {
  int sessionIdHash = 0;
  int inputWindow = 0;
  int sequence = 0;
  int monotonicUs = 0;
  final Float64List q = Float64List(dosoShmJointCount);
  final Float64List dq = Float64List(dosoShmJointCount);
  final Float64List kp = Float64List(dosoShmJointCount);
  final Float64List kd = Float64List(dosoShmJointCount);
  final Float64List tau = Float64List(dosoShmJointCount);
}

/// Zero-GC-churn POSIX/Win32 shared-memory writer for [ProprioceptiveSnapshot].
///
/// Reuses one pre-allocated [NativeDosoProprioPayload] buffer across every
/// [publish] call so 200Hz–1kHz publishing does not trigger Dart heap pressure.
class ShmProprioPublisher {
  final DosoShmIpcBindings _bindings;
  final Pointer<_DosoProprioShmHandle> _handle;
  final Pointer<NativeDosoProprioPayload> _staging;
  final String shmName;
  bool _disposed = false;

  ShmProprioPublisher._(
    this._bindings,
    this._handle,
    this._staging,
    this.shmName,
  );

  /// Opens (or creates) the shared memory ring as the sole writer.
  /// Returns `null` if the native library is absent or opening fails.
  static ShmProprioPublisher? tryOpen({
    String shmName = defaultProprioShmName,
    String? libraryPath,
  }) {
    final bindings = DosoShmIpcBindings.tryLoad(libraryPath: libraryPath);
    if (bindings == null) return null;

    final namePtr = shmName.toNativeUtf8();
    final Pointer<_DosoProprioShmHandle> handle;
    try {
      handle = bindings._proprioOpenWriter(namePtr);
    } finally {
      calloc.free(namePtr);
    }
    if (handle == nullptr) {
      _log.warning('Failed to open SHM proprio writer for "$shmName"');
      return null;
    }
    final staging = calloc<NativeDosoProprioPayload>();
    return ShmProprioPublisher._(bindings, handle, staging, shmName);
  }

  /// Publishes [snapshot] into the next lock-free seqlock ring slot.
  /// Returns `true` on success.
  bool publish(ProprioceptiveSnapshot snapshot) {
    if (_disposed) return false;
    final ref = _staging.ref;
    ref.sequence = snapshot.sequence;
    ref.monotonicUs = snapshot.monotonicUs;

    final imu = snapshot.imu;
    ref.imuQuatWxyz[0] = imu.qw;
    ref.imuQuatWxyz[1] = imu.qx;
    ref.imuQuatWxyz[2] = imu.qy;
    ref.imuQuatWxyz[3] = imu.qz;
    ref.imuGyroRadS[0] = imu.gx;
    ref.imuGyroRadS[1] = imu.gy;
    ref.imuGyroRadS[2] = imu.gz;
    ref.imuAccelMS2[0] = imu.ax;
    ref.imuAccelMS2[1] = imu.ay;
    ref.imuAccelMS2[2] = imu.az;

    var onlineMask = 0;
    final joints = snapshot.joints;
    for (var i = 0; i < dosoShmJointCount; i++) {
      final j = joints[i];
      ref.jointQ[i] = j.positionRad;
      ref.jointDq[i] = j.velocityRadPerSec;
      ref.jointTau[i] = j.torqueNm;
      ref.jointTempC[i] = j.temperatureC;
      ref.jointStatus[i] = j.statusCode & 0xFFFF;
      if (j.online) {
        onlineMask |= (1 << i);
      }
    }
    ref.jointOnlineMask = onlineMask;
    ref.imuFresh = imu.fresh ? 1 : 0;

    final ctrl = snapshot.control;
    ref.cmsState = encodeShmCmsState(ctrl.cmsState);
    ref.controlOwner = encodeShmControlOwner(ctrl.controlOwner);
    ref.motorOutputEnabled = ctrl.motorOutputEnabled ? 1 : 0;
    ref.criticalMotorFault = ctrl.criticalMotorFault ? 1 : 0;

    return _bindings._proprioPublish(_handle, _staging) == 0;
  }

  /// Zero-allocation direct hardware publish straight into the pre-allocated
  /// native [NativeDosoProprioPayload] staging buffer. Eliminates per-frame
  /// [ProprioceptiveSnapshot] / [JointTelemetrySample] Dart heap allocations
  /// on 200Hz–1kHz real-time loops.
  bool publishHardware({
    required int sequence,
    required int monotonicUs,
    required RealImu imu,
    required RealJoint joint,
    required int cmsStateCode,
    required int controlOwnerCode,
    required bool motorOutputEnabled,
    required bool criticalMotorFault,
  }) {
    if (_disposed) return false;
    final ref = _staging.ref;
    ref.sequence = sequence;
    ref.monotonicUs = monotonicUs;

    final q = imu.quaternion;
    final g = imu.gyroscope;
    final a = imu.linearAcceleration;
    ref.imuQuatWxyz[0] = q.w;
    ref.imuQuatWxyz[1] = q.x;
    ref.imuQuatWxyz[2] = q.y;
    ref.imuQuatWxyz[3] = q.z;
    ref.imuGyroRadS[0] = g.x;
    ref.imuGyroRadS[1] = g.y;
    ref.imuGyroRadS[2] = g.z;
    ref.imuAccelMS2[0] = a.x;
    ref.imuAccelMS2[1] = a.y;
    ref.imuAccelMS2[2] = a.z;

    var onlineMask = 0;
    for (var i = 0; i < dosoShmJointCount; i++) {
      final report = joint.latestReport(i);
      ref.jointQ[i] = report?.position ?? 0.0;
      ref.jointDq[i] = report?.velocity ?? 0.0;
      ref.jointTau[i] = report?.torque ?? 0.0;
      ref.jointTempC[i] = report?.temperature ?? 0.0;
      ref.jointStatus[i] = (report?.status.value ?? 0) & 0xFFFF;
      if (joint.isOnline(i)) {
        onlineMask |= (1 << i);
      }
    }
    ref.jointOnlineMask = onlineMask;
    ref.imuFresh = imu.isStale ? 0 : 1;
    ref.cmsState = cmsStateCode;
    ref.controlOwner = controlOwnerCode;
    ref.motorOutputEnabled = motorOutputEnabled ? 1 : 0;
    ref.criticalMotorFault = criticalMotorFault ? 1 : 0;

    return _bindings._proprioPublish(_handle, _staging) == 0;
  }

  int get writeSequence => _disposed ? 0 : _bindings._proprioWriteSeq(_handle);

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _bindings._proprioClose(_handle);
    calloc.free(_staging);
  }
}

/// Lock-free shared-memory reader for [ShmProprioFrame].
class ShmProprioReader {
  final DosoShmIpcBindings _bindings;
  final Pointer<_DosoProprioShmHandle> _handle;
  final Pointer<NativeDosoProprioPayload> _staging;
  final String shmName;
  bool _disposed = false;

  ShmProprioReader._(
    this._bindings,
    this._handle,
    this._staging,
    this.shmName,
  );

  static ShmProprioReader? tryOpen({
    String shmName = defaultProprioShmName,
    String? libraryPath,
  }) {
    final bindings = DosoShmIpcBindings.tryLoad(libraryPath: libraryPath);
    if (bindings == null) return null;

    final namePtr = shmName.toNativeUtf8();
    final Pointer<_DosoProprioShmHandle> handle;
    try {
      handle = bindings._proprioOpenReader(namePtr);
    } finally {
      calloc.free(namePtr);
    }
    if (handle == nullptr) return null;
    return ShmProprioReader._(
      bindings,
      handle,
      calloc<NativeDosoProprioPayload>(),
      shmName,
    );
  }

  /// Reads the newest complete proprioceptive frame newer than [lastSeenSeq],
  /// or returns `null` if no newer frame has been published.
  ShmProprioFrame? readLatest({int lastSeenSeq = 0}) {
    if (_disposed) return null;
    final rc = _bindings._proprioReadLatest(_handle, lastSeenSeq, _staging);
    if (rc != 0) return null;
    final ref = _staging.ref;
    return ShmProprioFrame(
      sequence: ref.sequence,
      monotonicUs: ref.monotonicUs,
      imuQuatWxyz: [for (var i = 0; i < 4; i++) ref.imuQuatWxyz[i]],
      imuGyroRadS: [for (var i = 0; i < 3; i++) ref.imuGyroRadS[i]],
      imuAccelMS2: [for (var i = 0; i < 3; i++) ref.imuAccelMS2[i]],
      jointQ: [for (var i = 0; i < dosoShmJointCount; i++) ref.jointQ[i]],
      jointDq: [for (var i = 0; i < dosoShmJointCount; i++) ref.jointDq[i]],
      jointTau: [for (var i = 0; i < dosoShmJointCount; i++) ref.jointTau[i]],
      jointTempC: [
        for (var i = 0; i < dosoShmJointCount; i++) ref.jointTempC[i],
      ],
      jointStatus: [
        for (var i = 0; i < dosoShmJointCount; i++) ref.jointStatus[i],
      ],
      jointOnlineMask: ref.jointOnlineMask,
      imuFresh: ref.imuFresh != 0,
      cmsState: ref.cmsState,
      controlOwner: ref.controlOwner,
      motorOutputEnabled: ref.motorOutputEnabled != 0,
      criticalMotorFault: ref.criticalMotorFault != 0,
    );
  }

  int get writeSequence => _disposed ? 0 : _bindings._proprioWriteSeq(_handle);

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _bindings._proprioClose(_handle);
    calloc.free(_staging);
  }
}

/// Lock-free Latest-Wins writer for 200Hz–1kHz external MIT joint commands.
class ShmExternalCmdWriter {
  final DosoShmIpcBindings _bindings;
  final Pointer<_DosoExternalCmdShmHandle> _handle;
  final Pointer<NativeDosoExternalCmdPayload> _staging;
  final String shmName;
  bool _disposed = false;

  ShmExternalCmdWriter._(
    this._bindings,
    this._handle,
    this._staging,
    this.shmName,
  );

  static ShmExternalCmdWriter? tryOpen({
    String shmName = defaultExternalCmdShmName,
    String? libraryPath,
  }) {
    final bindings = DosoShmIpcBindings.tryLoad(libraryPath: libraryPath);
    if (bindings == null) return null;

    final namePtr = shmName.toNativeUtf8();
    final Pointer<_DosoExternalCmdShmHandle> handle;
    try {
      handle = bindings._cmdOpenWriter(namePtr);
    } finally {
      calloc.free(namePtr);
    }
    if (handle == nullptr) return null;
    return ShmExternalCmdWriter._(
      bindings,
      handle,
      calloc<NativeDosoExternalCmdPayload>(),
      shmName,
    );
  }

  int hashSessionId(String sessionId) => _bindings.fnv1a64(sessionId);

  bool publish(ShmExternalCmdFrame cmd) {
    if (_disposed) return false;
    final ref = _staging.ref;
    ref.sessionIdHash = cmd.sessionIdHash;
    ref.inputWindow = cmd.inputWindow;
    ref.sequence = cmd.sequence;
    ref.monotonicUs = cmd.monotonicUs;
    for (var i = 0; i < dosoShmJointCount; i++) {
      ref.q[i] = cmd.q[i];
      ref.dq[i] = cmd.dq[i];
      ref.kp[i] = cmd.kp[i];
      ref.kd[i] = cmd.kd[i];
      ref.tau[i] = cmd.tau[i];
    }
    return _bindings._cmdPublish(_handle, _staging) == 0;
  }

  int get writeSequence => _disposed ? 0 : _bindings._cmdWriteSeq(_handle);

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _bindings._cmdClose(_handle);
    calloc.free(_staging);
  }
}

/// Lock-free Latest-Wins reader for 200Hz–1kHz external MIT joint commands.
class ShmExternalCmdReader {
  final DosoShmIpcBindings _bindings;
  final Pointer<_DosoExternalCmdShmHandle> _handle;
  final Pointer<NativeDosoExternalCmdPayload> _staging;
  final ShmExternalCmdView _reusableView = ShmExternalCmdView();
  final String shmName;
  bool _disposed = false;

  ShmExternalCmdReader._(
    this._bindings,
    this._handle,
    this._staging,
    this.shmName,
  );

  static ShmExternalCmdReader? tryOpen({
    String shmName = defaultExternalCmdShmName,
    String? libraryPath,
  }) {
    final bindings = DosoShmIpcBindings.tryLoad(libraryPath: libraryPath);
    if (bindings == null) return null;

    final namePtr = shmName.toNativeUtf8();
    final Pointer<_DosoExternalCmdShmHandle> handle;
    try {
      handle = bindings._cmdOpenReader(namePtr);
    } finally {
      calloc.free(namePtr);
    }
    if (handle == nullptr) return null;
    return ShmExternalCmdReader._(
      bindings,
      handle,
      calloc<NativeDosoExternalCmdPayload>(),
      shmName,
    );
  }

  int hashSessionId(String sessionId) => _bindings.fnv1a64(sessionId);

  /// Zero-allocation read into a reusable [ShmExternalCmdView] owned by this
  /// reader. The returned view is overwritten on the next successful call.
  ShmExternalCmdView? readLatestView({int lastSeenSeq = 0}) {
    if (_disposed) return null;
    final rc = _bindings._cmdReadLatest(_handle, lastSeenSeq, _staging);
    if (rc != 0) return null;
    final ref = _staging.ref;
    final view = _reusableView;
    view.sessionIdHash = ref.sessionIdHash;
    view.inputWindow = ref.inputWindow;
    view.sequence = ref.sequence;
    view.monotonicUs = ref.monotonicUs;
    for (var i = 0; i < dosoShmJointCount; i++) {
      view.q[i] = ref.q[i];
      view.dq[i] = ref.dq[i];
      view.kp[i] = ref.kp[i];
      view.kd[i] = ref.kd[i];
      view.tau[i] = ref.tau[i];
    }
    return view;
  }

  ShmExternalCmdFrame? readLatest({int lastSeenSeq = 0}) {
    if (_disposed) return null;
    final rc = _bindings._cmdReadLatest(_handle, lastSeenSeq, _staging);
    if (rc != 0) return null;
    final ref = _staging.ref;
    return ShmExternalCmdFrame(
      sessionIdHash: ref.sessionIdHash,
      inputWindow: ref.inputWindow,
      sequence: ref.sequence,
      monotonicUs: ref.monotonicUs,
      q: [for (var i = 0; i < dosoShmJointCount; i++) ref.q[i]],
      dq: [for (var i = 0; i < dosoShmJointCount; i++) ref.dq[i]],
      kp: [for (var i = 0; i < dosoShmJointCount; i++) ref.kp[i]],
      kd: [for (var i = 0; i < dosoShmJointCount; i++) ref.kd[i]],
      tau: [for (var i = 0; i < dosoShmJointCount; i++) ref.tau[i]],
    );
  }

  int get writeSequence => _disposed ? 0 : _bindings._cmdWriteSeq(_handle);

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _bindings._cmdClose(_handle);
    calloc.free(_staging);
  }
}
