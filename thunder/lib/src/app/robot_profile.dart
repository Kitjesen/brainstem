import 'dart:convert';
import 'dart:io';

import 'package:thunder_brain/thunder_brain.dart';
import 'package:logging/logging.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';

final _log = Logger('thunder.profile.loader');

/// 机器人策略配置：一套完整的模型 + 姿态 + 增益 + 缩放参数。
class RobotProfile {
  final String name;
  final String description;
  final String modelPath;
  final String observationLayout;
  final bool forceZeroWheelOnStop; // 默认保留旧逻辑；仅已验证模型关闭普通松杆归零。
  final JointsMatrix standingPose;
  final JointsMatrix sittingPose;
  final int standUpCounts;
  final int sitDownCounts;
  final JointsMatrix inferKp;
  final JointsMatrix inferKd;
  final JointsMatrix standUpKp;
  final JointsMatrix standUpKd;
  final JointsMatrix sitDownKp;
  final JointsMatrix sitDownKd;
  final double imuGyroscopeScale;
  final (double, double, double, double) jointVelocityScale;
  final (double, double, double, double) actionScale;
  final double commandVxMax;
  final double commandVyMax;
  final double commandYawMax;
  final double forwardMinCommand;
  final double lateralMinCommand;
  final double yawMinCommand;
  final JointsMatrix actionLowerLimits;
  final JointsMatrix actionUpperLimits;

  static final JointsMatrix defaultActionLowerLimits = JointsMatrix.fromList([
    -0.39,
    -3.12,
    0.02,
    -0.39,
    0.02,
    -3.12,
    -0.39,
    0.02,
    -3.12,
    -0.39,
    -3.12,
    -3.12,
    -35.0,
    -35.0,
    -35.0,
    -35.0,
  ]);

  static final JointsMatrix defaultActionUpperLimits = JointsMatrix.fromList([
    0.39,
    -0.02,
    3.12,
    0.39,
    3.12,
    -0.02,
    0.39,
    3.12,
    3.12,
    0.39,
    -0.02,
    3.12,
    35.0,
    35.0,
    35.0,
    35.0,
  ]);

  RobotProfile({
    required this.name,
    this.description = '',
    required this.modelPath,
    this.observationLayout = 'standard57',
    this.forceZeroWheelOnStop = true,
    required this.standingPose,
    required this.sittingPose,
    this.standUpCounts = 150,
    this.sitDownCounts = 150,
    required this.inferKp,
    required this.inferKd,
    required this.standUpKp,
    required this.standUpKd,
    required this.sitDownKp,
    required this.sitDownKd,
    this.imuGyroscopeScale = 0.25,
    this.jointVelocityScale = (0.05, 0.05, 0.05, 0.05),
    this.actionScale = (0.125, 0.25, 0.25, 5.0),
    this.commandVxMax = 1.5,
    this.commandVyMax = 1.0,
    this.commandYawMax = 1.0,
    this.forwardMinCommand = 0.0,
    this.lateralMinCommand = 0.30,
    this.yawMinCommand = 0.40,
    JointsMatrix? actionLowerLimits,
    JointsMatrix? actionUpperLimits,
  }) : actionLowerLimits = actionLowerLimits ?? defaultActionLowerLimits,
       actionUpperLimits = actionUpperLimits ?? defaultActionUpperLimits;

  factory RobotProfile.fromJson(Map<String, dynamic> json) {
    return RobotProfile(
      name: _reqString(json, 'name'),
      description: json['description'] as String? ?? '',
      modelPath: _reqString(json, 'modelPath'),
      observationLayout: _observationLayout(json),
      forceZeroWheelOnStop: json['forceZeroWheelOnStop'] as bool? ?? true,
      standingPose: _joints16(json, 'standingPose'),
      sittingPose: _joints16(json, 'sittingPose'),
      standUpCounts: (json['standUpCounts'] as num?)?.toInt() ?? 150,
      sitDownCounts: (json['sitDownCounts'] as num?)?.toInt() ?? 150,
      inferKp: _joints16(json, 'inferKp'),
      inferKd: _joints16(json, 'inferKd'),
      standUpKp: _joints16(json, 'standUpKp'),
      standUpKd: _joints16(json, 'standUpKd'),
      sitDownKp: _joints16(json, 'sitDownKp'),
      sitDownKd: _joints16(json, 'sitDownKd'),
      imuGyroscopeScale: _finiteDouble(json, 'imuGyroscopeScale', 0.25),
      jointVelocityScale: _tuple4(
        json['jointVelocityScale'],
        'jointVelocityScale',
        defaultValue: (0.05, 0.05, 0.05, 0.05),
      ),
      actionScale: _tuple4(
        json['actionScale'],
        'actionScale',
        defaultValue: (0.125, 0.25, 0.25, 5.0),
      ),
      commandVxMax: _positiveFiniteDouble(json, 'commandVxMax', 1.5),
      commandVyMax: _positiveFiniteDouble(json, 'commandVyMax', 1.0),
      commandYawMax: _positiveFiniteDouble(json, 'commandYawMax', 1.0),
      forwardMinCommand: _unitDouble(json, 'forwardMinCommand', 0.0),
      lateralMinCommand: _unitDouble(json, 'lateralMinCommand', 0.30),
      yawMinCommand: _unitDouble(json, 'yawMinCommand', 0.40),
      actionLowerLimits: json['actionLowerLimits'] == null
          ? null
          : _joints16(json, 'actionLowerLimits'),
      actionUpperLimits: json['actionUpperLimits'] == null
          ? null
          : _joints16(json, 'actionUpperLimits'),
    );
  }

  static String _reqString(Map<String, dynamic> json, String key) {
    final v = json[key];
    if (v == null) throw FormatException('Missing required field: "$key"');
    if (v is! String) {
      throw FormatException(
        'Field "$key" must be a string, got ${v.runtimeType}',
      );
    }
    return v;
  }

  static double _finiteDouble(
    Map<String, dynamic> json,
    String key,
    double defaultValue,
  ) {
    final v = json[key];
    if (v == null) return defaultValue;
    if (v is! num) {
      throw FormatException(
        'Field "$key" must be a number, got ${v.runtimeType}',
      );
    }
    final d = v.toDouble();
    if (!d.isFinite) {
      throw FormatException('Field "$key" must be finite, got $d');
    }
    return d;
  }

  static String _observationLayout(Map<String, dynamic> json) {
    final layout = json['observationLayout'] ?? 'standard57';
    if (layout is! String) {
      throw FormatException(
        'Field "observationLayout" must be a string, got ${layout.runtimeType}',
      );
    }
    if (layout != 'standard57' &&
        layout != 'thunderFlat53' &&
        layout != 'thunderFlat53ZeroWheelHistory' &&
        layout != 'thunderFlat53Clipped' &&
        layout != 'thunderCts53') {
      throw FormatException(
        'Unsupported observationLayout "$layout"; expected standard57, '
        'thunderFlat53, thunderFlat53ZeroWheelHistory, '
        'thunderFlat53Clipped or thunderCts53',
      );
    }
    return layout;
  }

  static double _positiveFiniteDouble(
    Map<String, dynamic> json,
    String key,
    double defaultValue,
  ) {
    final d = _finiteDouble(json, key, defaultValue);
    if (d <= 0.0) {
      throw FormatException('Field "$key" must be > 0, got $d');
    }
    return d;
  }

  static double _unitDouble(
    Map<String, dynamic> json,
    String key,
    double defaultValue,
  ) {
    final d = _finiteDouble(json, key, defaultValue);
    if (d < 0.0 || d > 1.0) {
      throw FormatException('Field "$key" must be in [0, 1], got $d');
    }
    return d;
  }

  static JointsMatrix _joints16(Map<String, dynamic> json, String key) {
    final v = json[key];
    if (v == null) throw FormatException('Missing required field: "$key"');
    if (v is! List) {
      throw FormatException(
        'Field "$key" must be a list, got ${v.runtimeType}',
      );
    }
    if (v.length != 16) {
      throw FormatException(
        'Field "$key" must have 16 elements, got ${v.length}',
      );
    }
    final doubles = <double>[];
    for (int i = 0; i < v.length; i++) {
      final e = v[i];
      if (e is! num) {
        throw FormatException(
          'Field "$key" element at index $i must be a number, got ${e.runtimeType}: $e',
        );
      }
      final d = e.toDouble();
      if (!d.isFinite) {
        throw FormatException(
          'Field "$key" contains non-finite value at index $i: $d',
        );
      }
      doubles.add(d);
    }
    return JointsMatrix.fromList(doubles);
  }

  static (double, double, double, double) _tuple4(
    dynamic v,
    String key, {
    required (double, double, double, double) defaultValue,
  }) {
    if (v == null) return defaultValue;
    if (v is! List) {
      throw FormatException(
        'Field "$key" must be a list, got ${v.runtimeType}',
      );
    }
    if (v.length < 4) {
      throw FormatException(
        'Field "$key" must have at least 4 elements, got ${v.length}',
      );
    }
    final list = <double>[];
    for (int i = 0; i < v.length; i++) {
      final e = v[i];
      if (e is! num) {
        throw FormatException(
          'Field "$key" element at index $i must be a number, got ${e.runtimeType}: $e',
        );
      }
      final d = e.toDouble();
      if (i < 4 && !d.isFinite) {
        throw FormatException(
          'Field "$key" contains non-finite value at index $i: $d',
        );
      }
      list.add(d);
    }
    return (list[0], list[1], list[2], list[3]);
  }

  /// 从当前 profile 参数创建对应的 [ObservationBuilder]。
  ObservationBuilder toObservationBuilder() {
    final arguments = (
      standingPose: standingPose,
      actionLowerLimits: actionLowerLimits,
      actionUpperLimits: actionUpperLimits,
      imuGyroscopeScale: imuGyroscopeScale,
      jointVelocityScale: jointVelocityScale,
      actionScale: actionScale,
    );
    return switch (observationLayout) {
      'standard57' => StandardObservationBuilder(
        standingPose: arguments.standingPose,
        actionLowerLimits: arguments.actionLowerLimits,
        actionUpperLimits: arguments.actionUpperLimits,
        imuGyroscopeScale: arguments.imuGyroscopeScale,
        jointVelocityScale: arguments.jointVelocityScale,
        actionScale: arguments.actionScale,
      ),
      'thunderFlat53' ||
      'thunderFlat53ZeroWheelHistory' => ThunderFlatObservationBuilder(
        standingPose: arguments.standingPose,
        actionLowerLimits: arguments.actionLowerLimits,
        actionUpperLimits: arguments.actionUpperLimits,
        imuGyroscopeScale: arguments.imuGyroscopeScale,
        jointVelocityScale: arguments.jointVelocityScale,
        actionScale: arguments.actionScale,
        zeroCommandWheelHistory:
            observationLayout == 'thunderFlat53ZeroWheelHistory',
      ),
      'thunderFlat53Clipped' => ThunderFlatClippedObservationBuilder(
        standingPose: arguments.standingPose,
        actionLowerLimits: arguments.actionLowerLimits,
        actionUpperLimits: arguments.actionUpperLimits,
        imuGyroscopeScale: arguments.imuGyroscopeScale,
        jointVelocityScale: arguments.jointVelocityScale,
        actionScale: arguments.actionScale,
      ),
      'thunderCts53' => ThunderCtsObservationBuilder(
        standingPose: arguments.standingPose,
        actionLowerLimits: arguments.actionLowerLimits,
        actionUpperLimits: arguments.actionUpperLimits,
        imuGyroscopeScale: arguments.imuGyroscopeScale,
        jointVelocityScale: arguments.jointVelocityScale,
        actionScale: arguments.actionScale,
      ),
      _ => throw StateError(
        'Unsupported observation layout: $observationLayout',
      ),
    };
  }

  @override
  String toString() => 'RobotProfile($name, model=$modelPath)';
}

/// 从目录加载所有 profile JSON 文件。
/// 返回 name → RobotProfile 映射。
Future<Map<String, RobotProfile>> loadProfiles(
  String directory, {
  bool quiet = false,
}) async {
  final dir = Directory(directory);
  final profiles = <String, RobotProfile>{};
  if (!await dir.exists()) {
    _log.warning('Profile directory not found: $directory');
    return profiles;
  }
  await for (final entity in dir.list()) {
    if (entity is File && entity.path.endsWith('.json')) {
      try {
        final content = await entity.readAsString();
        final json = jsonDecode(content) as Map<String, dynamic>;
        final profile = RobotProfile.fromJson(json);
        profiles[profile.name] = profile;
        if (quiet) {
          _log.fine('Loaded profile: ${profile.name} from ${entity.path}');
        } else {
          _log.info('Loaded profile: ${profile.name} from ${entity.path}');
        }
      } catch (e, st) {
        _log.warning('Failed to load profile from ${entity.path}', e, st);
      }
    }
  }
  return profiles;
}
