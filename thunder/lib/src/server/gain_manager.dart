import 'package:thunder_brain/thunder_brain.dart';
import 'package:logging/logging.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';

import '../real_joint.dart' show applyThunderWalkingHipKp, applyThunderWalkingHipKdScale;

final _log = Logger('thunder.gains');

const double defaultDampLegMinKd = 3.0;
const double defaultDampWheelKd = 3.0;

JointsMatrix buildDampKd(
  JointsMatrix referenceKd, {
  double minLegKd = defaultDampLegMinKd,
  double wheelKd = defaultDampWheelKd,
}) {
  final values = List<double>.from(referenceKd.values);
  for (var i = 0; i < 12; i++) {
    if (!values[i].isFinite || values[i] < minLegKd) values[i] = minLegKd;
  }
  for (var i = 12; i < 16; i++) {
    values[i] = wheelKd;
  }
  return JointsMatrix.fromList(values);
}

/// 增益管理器：根据指令自动切换 PD 增益，并追踪当前增益。
///
/// 用法：
/// ```dart
/// final gains = GainManager(
///   inferKp: inferKp, inferKd: inferKd,
///   standUpKp: standUpKp, standUpKd: standUpKd,
///   sitDownKp: sitDownKp, sitDownKd: sitDownKd,
/// );
/// gains.applyCommand(A.walk(...));
/// print(gains.kp); // → inferKp
/// ```
class GainManager {
  JointsMatrix inferKp;
  JointsMatrix inferKd;
  JointsMatrix standUpKp;
  JointsMatrix standUpKd;
  JointsMatrix sitDownKp;
  JointsMatrix sitDownKd;

  /// 当前 kp/kd（初始值为推理增益）。
  JointsMatrix kp;
  JointsMatrix kd;

  /// 增益变更时的回调（可选，例如同步到 SimJoint.kp/kd）。
  final void Function(JointsMatrix kp, JointsMatrix kd)? onChanged;
  final int dampRampCounts;

  JointsMatrix _dampStartKp = JointsMatrix.zero();
  JointsMatrix _dampStartKd = JointsMatrix.zero();
  int _dampRampTick = 0;
  bool _inDamp = false;

  GainManager({
    required this.inferKp,
    required this.inferKd,
    required this.standUpKp,
    required this.standUpKd,
    required this.sitDownKp,
    required this.sitDownKd,
    this.onChanged,
    this.dampRampCounts = 5,
  })  : kp = inferKp,
        kd = inferKd;

  /// 切换策略时更新全部增益参数（profile 级别，非逐指令切换）。
  void switchGains({
    required JointsMatrix inferKp,
    required JointsMatrix inferKd,
    required JointsMatrix standUpKp,
    required JointsMatrix standUpKd,
    required JointsMatrix sitDownKp,
    required JointsMatrix sitDownKd,
  }) {
    // 增益矩阵含 NaN/Inf 会导致电机收到非法指令，必须在此拦截。
    for (final (name, m) in [
      ('inferKp', inferKp), ('inferKd', inferKd),
      ('standUpKp', standUpKp), ('standUpKd', standUpKd),
      ('sitDownKp', sitDownKp), ('sitDownKd', sitDownKd),
    ]) {
      if (m.hasNonFinite) {
        throw ArgumentError('switchGains rejected: $name contains NaN/Inf');
      }
    }
    this.inferKp = inferKp;
    this.inferKd = inferKd;
    this.standUpKp = standUpKp;
    this.standUpKd = standUpKd;
    this.sitDownKp = sitDownKp;
    this.sitDownKd = sitDownKd;
    _log.fine('Gains profile updated (full set switched)');
  }

  void _startDampRampIfNeeded() {
    if (_inDamp) return;
    _inDamp = true;
    _dampStartKp = kp;
    _dampStartKd = kd;
    _dampRampTick = 0;
    advanceDampRamp();
  }

  /// Steps the 100 ms analytic damping PD gain ramp (`Kp -> 0`, `Kd -> dampKd`).
  void advanceDampRamp() {
    if (!_inDamp) {
      _startDampRampIfNeeded();
      return;
    }
    _dampRampTick++;
    final t = dampRampCounts <= 0
        ? 1.0
        : (_dampRampTick / dampRampCounts).clamp(0.0, 1.0).toDouble();
    kp = JointsMatrix.lerp(_dampStartKp, JointsMatrix.zero(), t);
    kd = JointsMatrix.lerp(_dampStartKd, buildDampKd(sitDownKd), t);
    onChanged?.call(kp, kd);
  }

  /// 根据指令切换增益；增益未变时不触发 [onChanged]。
  void applyCommand(A action) {
    if (action is CmdDamp) {
      _startDampRampIfNeeded();
      return;
    }
    JointsMatrix? newKp;
    JointsMatrix? newKd;
    switch (action) {
      case CmdWalk():
        newKp = inferKp;
        newKd = inferKd;
      case CmdStandUp():
        newKp = standUpKp;
        newKd = standUpKd;
      case CmdSitDown():
        newKp = sitDownKp;
        newKd = sitDownKd;
      case CmdGesture():
        // 动作使用 standUp 增益（站立状态下的低速运动）
        newKp = standUpKp;
        newKd = standUpKd;
      default:
        return; // Idle/Init/Fault/Done 不切换增益
    }
    _inDamp = false;
    if (identical(kp, newKp) && identical(kd, newKd)) return;
    // flow analysis guarantees newKp/newKd non-null here (default: return above)
    kp = newKp; // ignore: unnecessary_non_null_assertion
    kd = newKd;
    _log.fine('增益切换 → ${action.runtimeType}');
    onChanged?.call(kp, kd);
  }

  /// Match state-driven PD gains across local-controller and gRPC-only modes.
  void applyState(S state) {
    if (state is Damping) {
      _startDampRampIfNeeded();
      return;
    }
    _inDamp = false;
    final JointsMatrix newKp;
    final JointsMatrix newKd;
    switch (state) {
      case Walking():
        newKp = applyThunderWalkingHipKp(inferKp);
        newKd = applyThunderWalkingHipKdScale(inferKd);
      case Transitioning(:final target):
        final useStandUpGains =
            target is StandUpCommand || target is GestureCommand;
        newKp = useStandUpGains ? standUpKp : sitDownKp;
        newKd = useStandUpGains ? standUpKd : sitDownKd;
      default:
        return;
    }
    kp = newKp;
    kd = newKd;
    onChanged?.call(kp, kd);
  }

}
