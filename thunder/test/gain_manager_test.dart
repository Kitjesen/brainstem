import 'package:thunder/src/server/gain_manager.dart';
import 'package:thunder_brain/thunder_brain.dart';
import 'package:skinny_dog_algebra/skinny_dog_algebra.dart';
import 'package:test/test.dart';
import 'package:vector_math/vector_math.dart';

final _kpInfer = JointsMatrix.fromList(List.filled(16, 10.0));
final _kdInfer = JointsMatrix.fromList(List.filled(16, 1.0));
final _kpStandUp = JointsMatrix.fromList(List.filled(16, 20.0));
final _kdStandUp = JointsMatrix.fromList(List.filled(16, 2.0));
final _kpSitDown = JointsMatrix.fromList(List.filled(16, 30.0));
final _kdSitDown = JointsMatrix.fromList(List.filled(16, 3.0));

GainManager _make({void Function(JointsMatrix, JointsMatrix)? onChanged}) =>
    GainManager(
      inferKp: _kpInfer,
      inferKd: _kdInfer,
      standUpKp: _kpStandUp,
      standUpKd: _kdStandUp,
      sitDownKp: _kpSitDown,
      sitDownKd: _kdSitDown,
      onChanged: onChanged,
    );

void main() {
  group('initial state', () {
    test('kp/kd default to infer gains', () {
      final gm = _make();
      expect(identical(gm.kp, _kpInfer), isTrue);
      expect(identical(gm.kd, _kdInfer), isTrue);
    });
  });

  group('applyCommand', () {
    test('Walk → infer gains', () {
      final gm = _make();
      // Force to standUp first so Walk is actually a change
      gm.applyCommand(const A.standUp());
      gm.applyCommand(A.walk(Vector3(1, 0, 0)));
      expect(identical(gm.kp, _kpInfer), isTrue);
      expect(identical(gm.kd, _kdInfer), isTrue);
    });

    test('StandUp → standUp gains', () {
      final gm = _make();
      gm.applyCommand(const A.standUp());
      expect(identical(gm.kp, _kpStandUp), isTrue);
      expect(identical(gm.kd, _kdStandUp), isTrue);
    });

    test('SitDown → sitDown gains', () {
      final gm = _make();
      gm.applyCommand(const A.sitDown());
      expect(identical(gm.kp, _kpSitDown), isTrue);
      expect(identical(gm.kd, _kdSitDown), isTrue);
    });

    test('Idle/Init/Fault/Done do not change gains', () {
      final gm = _make();
      gm.applyCommand(const A.standUp()); // set to standUp
      final kpBefore = gm.kp;
      final kdBefore = gm.kd;

      gm.applyCommand(const A.idle());
      expect(identical(gm.kp, kpBefore), isTrue);

      gm.applyCommand(const A.init());
      expect(identical(gm.kp, kpBefore), isTrue);

      gm.applyCommand(const A.fault('test'));
      expect(identical(gm.kp, kpBefore), isTrue);

      gm.applyCommand(const A.done());
      expect(identical(gm.kp, kpBefore), isTrue);
      expect(identical(gm.kd, kdBefore), isTrue);
    });

    test('same gains → onChanged NOT called (dedup by identical)', () {
      var callCount = 0;
      final gm = _make(onChanged: (_, _) => callCount++);

      // Initial is infer; Walk also maps to infer → no change
      gm.applyCommand(A.walk(Vector3(1, 0, 0)));
      expect(callCount, 0);
    });

    test('different gains → onChanged IS called', () {
      var callCount = 0;
      final gm = _make(onChanged: (_, _) => callCount++);

      gm.applyCommand(const A.standUp());
      expect(callCount, 1);
    });
  });

  group('switchGains', () {
    test('updates all six gain sets', () {
      final gm = _make();
      final newKp = JointsMatrix.fromList(List.filled(16, 99.0));
      final newKd = JointsMatrix.fromList(List.filled(16, 9.0));

      gm.switchGains(
        inferKp: newKp,
        inferKd: newKd,
        standUpKp: newKp,
        standUpKd: newKd,
        sitDownKp: newKp,
        sitDownKd: newKd,
      );

      expect(identical(gm.inferKp, newKp), isTrue);
      expect(identical(gm.inferKd, newKd), isTrue);
      expect(identical(gm.standUpKp, newKp), isTrue);
      expect(identical(gm.standUpKd, newKd), isTrue);
      expect(identical(gm.sitDownKp, newKp), isTrue);
      expect(identical(gm.sitDownKd, newKd), isTrue);
    });

    test('after switchGains, applyCommand uses new gains', () {
      final gm = _make();
      final newStandUpKp = JointsMatrix.fromList(List.filled(16, 55.0));
      final newStandUpKd = JointsMatrix.fromList(List.filled(16, 5.5));

      gm.switchGains(
        inferKp: _kpInfer,
        inferKd: _kdInfer,
        standUpKp: newStandUpKp,
        standUpKd: newStandUpKd,
        sitDownKp: _kpSitDown,
        sitDownKd: _kdSitDown,
      );

      gm.applyCommand(const A.standUp());
      expect(identical(gm.kp, newStandUpKp), isTrue);
      expect(identical(gm.kd, newStandUpKd), isTrue);
    });
  });

  group('switchGains NaN/Inf rejection', () {
    test('rejects NaN in inferKp', () {
      final gm = _make();
      final bad = JointsMatrix.fromList(
          List.generate(16, (i) => i == 0 ? double.nan : 1.0));
      expect(
        () => gm.switchGains(
          inferKp: bad, inferKd: _kdInfer,
          standUpKp: _kpStandUp, standUpKd: _kdStandUp,
          sitDownKp: _kpSitDown, sitDownKd: _kdSitDown,
        ),
        throwsArgumentError,
      );
    });

    test('rejects Infinity in sitDownKd', () {
      final gm = _make();
      final bad = JointsMatrix.fromList(
          List.generate(16, (i) => i == 5 ? double.infinity : 2.0));
      expect(
        () => gm.switchGains(
          inferKp: _kpInfer, inferKd: _kdInfer,
          standUpKp: _kpStandUp, standUpKd: _kdStandUp,
          sitDownKp: _kpSitDown, sitDownKd: bad,
        ),
        throwsArgumentError,
      );
    });

    test('does not mutate state on rejection', () {
      final gm = _make();
      final origInferKp = gm.inferKp;
      final bad = JointsMatrix.fromList(
          List.generate(16, (i) => double.nan));
      try {
        gm.switchGains(
          inferKp: bad, inferKd: _kdInfer,
          standUpKp: _kpStandUp, standUpKd: _kdStandUp,
          sitDownKp: _kpSitDown, sitDownKd: _kdSitDown,
        );
      } on ArgumentError catch (_) {}
      // State unchanged
      expect(identical(gm.inferKp, origInferKp), isTrue);
    });
  });

  group('Gesture command', () {
    test('uses standUp gains', () {
      final gm = _make();
      gm.applyCommand(const A.gesture('bow'));
      expect(identical(gm.kp, _kpStandUp), isTrue);
      expect(identical(gm.kd, _kdStandUp), isTrue);
    });
  });

  group('applyState', () {
    test('Walking uses inferKp and scaled inferKd', () {
      final events = <(JointsMatrix, JointsMatrix)>[];
      final gm = _make(onChanged: (kp, kd) => events.add((kp, kd)));
      final sub = const Stream<History>.empty().listen((_) {});
      addTearDown(sub.cancel);

      gm.applyState(Walking(sub));

      expect(identical(gm.kp, _kpInfer), isTrue);
      expect(gm.kd.values, _kdInfer.values);
      expect(events, hasLength(1));
    });

    test('Transitioning StandUp and Gesture use standUp gains', () {
      final events = <(JointsMatrix, JointsMatrix)>[];
      final gm = _make(onChanged: (kp, kd) => events.add((kp, kd)));
      final sub = const Stream<History>.empty().listen((_) {});
      addTearDown(sub.cancel);

      gm.applyState(Transitioning(const Command.standUp(), sub, null));
      expect(identical(gm.kp, _kpStandUp), isTrue);
      expect(identical(gm.kd, _kdStandUp), isTrue);

      gm.applyState(Transitioning(const Command.gesture('bow'), sub, null));
      expect(identical(gm.kp, _kpStandUp), isTrue);
      expect(identical(gm.kd, _kdStandUp), isTrue);
      expect(events, hasLength(2));
    });

    test('Transitioning SitDown uses sitDown gains', () {
      final gm = _make();
      final sub = const Stream<History>.empty().listen((_) {});
      addTearDown(sub.cancel);

      gm.applyState(Transitioning(const Command.sitDown(), sub, null));
      expect(identical(gm.kp, _kpSitDown), isTrue);
      expect(identical(gm.kd, _kdSitDown), isTrue);
    });

    test('Standing/Grounded/Zero leave gains unchanged without callback', () {
      var callCount = 0;
      final gm = _make(onChanged: (_, _) => callCount++);
      final sub = const Stream<History>.empty().listen((_) {});
      addTearDown(sub.cancel);

      gm.applyState(const Zero());
      gm.applyState(Grounded(sub));
      gm.applyState(Standing(sub));

      expect(callCount, 0);
      expect(identical(gm.kp, _kpInfer), isTrue);
    });

    test('buildDampKd clamps legs to >= minLegKd and sets wheels', () {
      final ref = JointsMatrix.fromList([
        1.5, double.nan, 4.5,
        0.0, double.infinity, 3.0,
        2.9, 5.0, -1.0,
        3.0, 1.0, 6.0,
        0.5, 0.5, 0.5, 0.5,
      ]);
      final dampKd = buildDampKd(ref);
      expect(dampKd.values.sublist(0, 12), [
        3.0, 3.0, 4.5,
        3.0, 3.0, 3.0,
        3.0, 5.0, 3.0,
        3.0, 3.0, 6.0,
      ]);
      expect(dampKd.values.sublist(12, 16), [3.0, 3.0, 3.0, 3.0]);
      expect(dampKd.hasNonFinite, isFalse);
    });

    test('Damping ramps kp to 0 and kd to buildDampKd over 5 steps', () {
      final events = <(JointsMatrix, JointsMatrix)>[];
      final gm = _make(onChanged: (kp, kd) => events.add((kp, kd)));
      final sub = const Stream<History>.empty().listen((_) {});
      addTearDown(sub.cancel);

      gm.applyCommand(const A.damp());
      gm.applyState(Damping(sub)); // duplicate entry must not reset step 1
      expect(events, hasLength(1));
      expect(gm.kp.values.first, closeTo(8.0, 1e-9)); // 10 -> 0 @ 20%
      expect(gm.kd.values.first, closeTo(1.4, 1e-9)); // 1 -> 3 @ 20%
      expect(gm.kd.values[12], closeTo(1.4, 1e-9));

      for (var step = 0; step < 4; step++) {
        gm.advanceDampRamp();
      }
      expect(events, hasLength(5));
      expect(gm.kp.values, List.filled(16, 0.0));
      expect(gm.kd.values, List.filled(16, 3.0));
      expect(gm.kp.hasNonFinite, isFalse);
      expect(gm.kd.hasNonFinite, isFalse);

      // Extra ticks stay clamped at full damp target
      gm.advanceDampRamp();
      expect(gm.kp.values, List.filled(16, 0.0));
      expect(gm.kd.values, List.filled(16, 3.0));
    });
  });
}
