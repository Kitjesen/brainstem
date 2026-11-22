import 'dart:async';

typedef CleanupAction = FutureOr<void> Function();

/// Runs every cleanup action even when an earlier action fails.
Future<void> runBestEffortCleanup(
  Iterable<CleanupAction> actions, {
  void Function(Object error, StackTrace stackTrace)? onError,
}) async {
  for (final action in actions) {
    try {
      await action();
    } catch (error, stackTrace) {
      onError?.call(error, stackTrace);
    }
  }
}
