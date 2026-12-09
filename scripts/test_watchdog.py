#!/usr/bin/env python3
"""Unit tests for deploy/doso-brainstem-watchdog.sh OTA-in-progress mutex & LF integrity."""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import unittest


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
WATCHDOG_SH = REPO_ROOT / "deploy" / "doso-brainstem-watchdog.sh"


def find_bash() -> tuple[str, str] | None:
    """Returns (bash_exe, path_mode) where path_mode is 'posix' | 'cygpath' | 'wslpath'."""
    if os.name != "nt":
        bash = shutil.which("bash")
        return (bash, "posix") if bash else None

    candidates: list[pathlib.Path] = []
    git_exe = shutil.which("git")
    if git_exe:
        git_root = pathlib.Path(git_exe).resolve().parent.parent
        candidates.extend(
            [
                git_root / "bin" / "bash.exe",
                git_root / "usr" / "bin" / "bash.exe",
            ]
        )
    candidates.extend(
        [
            pathlib.Path(r"C:\Program Files\Git\bin\bash.exe"),
            pathlib.Path(r"C:\Program Files\Git\usr\bin\bash.exe"),
            pathlib.Path(r"D:\Program Files\Git\bin\bash.exe"),
        ]
    )
    which_bash = shutil.which("bash")
    if which_bash:
        candidates.append(pathlib.Path(which_bash))

    seen: set[str] = set()
    for cand in candidates:
        key = str(cand).lower()
        if key in seen or not cand.is_file():
            continue
        seen.add(key)
        try:
            res = subprocess.run(
                [
                    str(cand),
                    "-c",
                    "if command -v cygpath >/dev/null 2>&1; then echo cygpath; elif command -v wslpath >/dev/null 2>&1; then echo wslpath; else echo posix; fi",
                ],
                capture_output=True,
                timeout=10,
            )
            if res.returncode == 0:
                mode = res.stdout.decode("utf-8", errors="ignore").strip()
                if mode in ("cygpath", "wslpath", "posix"):
                    return (str(cand), mode)
        except Exception:
            continue
    return None


def to_posix_path(path: pathlib.Path, bash_exe: str, mode: str) -> str:
    if mode == "cygpath":
        res = subprocess.run(
            [bash_exe, "-c", 'cygpath -u "$1"', "_", str(path)],
            capture_output=True,
            text=True,
            check=True,
        )
        return res.stdout.strip()
    if mode == "wslpath":
        res = subprocess.run(
            [bash_exe, "-c", 'wslpath -u "$1"', "_", str(path)],
            capture_output=True,
            text=True,
            check=True,
        )
        return res.stdout.strip()
    return str(path)


class TestBrainstemWatchdogOtaMutex(unittest.TestCase):
    def test_watchdog_script_has_pure_lf_and_valid_bash_syntax(self) -> None:
        raw = WATCHDOG_SH.read_bytes()
        self.assertNotIn(b"\r", raw, "doso-brainstem-watchdog.sh must use pure Unix LF")
        found = find_bash()
        self.assertIsNotNone(found, "bash must be available to syntax-check watchdog")
        assert found is not None
        bash, mode = found
        res = subprocess.run(
            [bash, "-n", to_posix_path(WATCHDOG_SH, bash, mode)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, f"bash -n failed: {res.stderr}")

    def test_watchdog_yields_on_active_ota_lock_and_proceeds_when_stale_or_future_skewed(self) -> None:
        found = find_bash()
        self.assertIsNotNone(found, "bash must be available")
        assert found is not None
        bash, mode = found

        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            releases = root / "releases"
            v1 = releases / "1.0.0"
            v2 = releases / "1.1.0"
            for ver, d in (("1.0.0", v1), ("1.1.0", v2)):
                (d / "bin").mkdir(parents=True)
                (d / "version.txt").write_text(ver, encoding="utf-8")
                exe = d / "bin" / "doso-brainstem"
                exe.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                exe.chmod(exe.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

            current = root / "current"
            lkg = root / "last-known-good"
            state_file = root / "watchdog.state"
            lock_file = root / "ota-in-progress"

            # Create symlinks via bash (`MSYS=winsymlinks:nativestrict` fallback to default if unprivileged).
            v1_posix = to_posix_path(v1, bash, mode)
            v2_posix = to_posix_path(v2, bash, mode)
            cur_posix = to_posix_path(current, bash, mode)
            lkg_posix = to_posix_path(lkg, bash, mode)
            subprocess.run(
                [
                    bash,
                    "-c",
                    'ln -sfn "$1" "$2" && ln -sfn "$3" "$4"',
                    "_",
                    v2_posix,
                    cur_posix,
                    v1_posix,
                    lkg_posix,
                ],
                check=True,
            )

            # Ensure `python3` inside bash resolves to the active Python interpreter (avoids Windows Store stub).
            fake_bin = root / "bin_shim"
            fake_bin.mkdir()
            py_posix = to_posix_path(pathlib.Path(sys.executable), bash, mode)
            py3_shim = fake_bin / "python3"
            py3_shim.write_text(f'#!/usr/bin/env bash\nexec "{py_posix}" "$@"\n', encoding="utf-8", newline="\n")
            py3_shim.chmod(py3_shim.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

            base_env = os.environ.copy()
            shim_posix = to_posix_path(fake_bin, bash, mode)
            base_env["PATH"] = f"{shim_posix}:{base_env.get('PATH', '')}" if os.name != "nt" else f"{fake_bin};{base_env.get('PATH', '')}"
            base_env.update(
                {
                    "DOSO_BRAINSTEM_ROOT": to_posix_path(root, bash, mode),
                    "DOSO_BRAINSTEM_CURRENT_LINK": cur_posix,
                    "DOSO_BRAINSTEM_LKG_LINK": lkg_posix,
                    "DOSO_BRAINSTEM_RELEASES_DIR": to_posix_path(releases, bash, mode),
                    "DOSO_BRAINSTEM_HEALTH_URL": "http://127.0.0.1:1/unreachable",
                    "DOSO_BRAINSTEM_WATCHDOG_STATE": to_posix_path(state_file, bash, mode),
                    "DOSO_BRAINSTEM_WATCHDOG_MAX_FAILS": "1",
                    "DOSO_BRAINSTEM_WATCHDOG_SKIP_SYSTEMCTL": "1",
                    "DOSO_BRAINSTEM_WATCHDOG_ON_FAILURE": "1",
                    "DOSO_OTA_LOCK_FILE": to_posix_path(lock_file, bash, mode),
                    "DOSO_OTA_LOCK_STALE_SEC": "900",
                }
            )

            def run_watchdog(env_overrides: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
                env = base_env.copy()
                if env_overrides:
                    env.update(env_overrides)
                return subprocess.run(
                    [bash, to_posix_path(WATCHDOG_SH, bash, mode)],
                    env=env,
                    capture_output=True,
                    text=True,
                )

            def current_target() -> str:
                r = subprocess.run(
                    [bash, "-c", 'readlink -f "$1"', "_", cur_posix],
                    capture_output=True,
                    text=True,
                    check=True,
                )
                return r.stdout.strip()

            v1_resolved = subprocess.run(
                [bash, "-c", 'readlink -f "$1"', "_", v1_posix],
                capture_output=True,
                text=True,
                check=True,
            ).stdout.strip()
            v2_resolved = subprocess.run(
                [bash, "-c", 'readlink -f "$1"', "_", v2_posix],
                capture_output=True,
                text=True,
                check=True,
            ).stdout.strip()

            # 1) Fresh OTA lock -> watchdog MUST yield (exit 0, no rollback, no state file written).
            now_ms = int(time.time() * 1000)
            lock_file.write_text(
                json.dumps(
                    {
                        "jobId": "job-ota-1",
                        "component": "brainstem",
                        "phase": "installing",
                        "startedAtMs": now_ms,
                    }
                ),
                encoding="utf-8",
            )
            res_active = run_watchdog()
            self.assertEqual(res_active.returncode, 0, res_active.stderr)
            self.assertIn("Yielding during active OTA", res_active.stderr)
            self.assertIn("jobId=job-ota-1", res_active.stderr)
            self.assertIn("component=brainstem", res_active.stderr)
            self.assertIn("phase=installing", res_active.stderr)
            self.assertFalse(state_file.exists(), "yielding must not pollute fail counter")
            self.assertEqual(
                (current / "version.txt").read_text(encoding="utf-8"),
                "1.1.0",
                "must not roll back while OTA lock is active",
            )
            if os.name != "nt":
                self.assertEqual(current_target(), v2_resolved)

            # 2) Future-skewed startedAtMs (> now + 60s) AND future-skewed mtime (> now + 60s) ->
            #    must be treated as stale rather than yielding forever!
            future_sec = time.time() + 3600
            lock_file.write_text(
                json.dumps(
                    {
                        "jobId": "job-future",
                        "component": "brainstem",
                        "phase": "rebooting",
                        "startedAtMs": int(future_sec * 1000),
                    }
                ),
                encoding="utf-8",
            )
            os.utime(lock_file, (future_sec, future_sec))
            res_future = run_watchdog()
            self.assertEqual(res_future.returncode, 0, res_future.stderr)
            self.assertIn("Ignoring stale OTA lockfile", res_future.stderr)
            self.assertIn("jobId=job-future", res_future.stderr)
            self.assertIn("auto-rolling back", res_future.stderr)
            self.assertTrue(state_file.exists(), "stale rollback must record state")
            if os.name != "nt":
                self.assertEqual(current_target(), v1_resolved)

            # Reset current back to v2 and clear state file for stale TTL test.
            subprocess.run(
                [bash, "-c", 'rm -rf "$2" && ln -sfn "$1" "$2"', "_", v2_posix, cur_posix],
                check=True,
            )
            if state_file.exists():
                state_file.unlink()

            # 3) Lock older than 900s -> stale -> watchdog rolls back to v1!
            old_ms = int((time.time() - 1200) * 1000)
            lock_file.write_text(
                json.dumps(
                    {
                        "jobId": "job-stale",
                        "component": "brainstem",
                        "phase": "health_checking",
                        "startedAtMs": old_ms,
                    }
                ),
                encoding="utf-8",
            )
            res_stale = run_watchdog()
            self.assertEqual(res_stale.returncode, 0, res_stale.stderr)
            self.assertIn("Ignoring stale OTA lockfile", res_stale.stderr)
            self.assertIn("jobId=job-stale", res_stale.stderr)
            self.assertIn("auto-rolling back", res_stale.stderr)
            if os.name != "nt":
                self.assertEqual(current_target(), v1_resolved, "stale lock (>900s) must allow rollback")

            # Reset current back to v2 and clear state/lock files for non-failure & HTTP 503 safety gate tests.
            subprocess.run(
                [bash, "-c", 'rm -rf "$2" && ln -sfn "$1" "$2"', "_", v2_posix, cur_posix],
                check=True,
            )
            for f in (state_file, lock_file):
                if f.exists():
                    f.unlink()

            # 4) Periodic timer poll (ON_FAILURE=0) -> MUST NOT roll back or write failure state!
            res_poll = run_watchdog({"DOSO_BRAINSTEM_WATCHDOG_ON_FAILURE": "0"})
            self.assertEqual(res_poll.returncode, 0, res_poll.stderr)
            self.assertIn("Skipping rollback on periodic poll", res_poll.stderr)
            self.assertFalse(state_file.exists(), "periodic poll must not pollute failure state")
            self.assertEqual((current / "version.txt").read_text(encoding="utf-8"), "1.1.0")

            # 5) Live HTTP 503 with motor_output_enabled=true -> MUST NOT discard 503 body; MUST refuse rollback!
            import http.server
            import threading

            class Health503Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self) -> None:
                    body = json.dumps(
                        {
                            "ok": False,
                            "brainstem_ready": False,
                            "motor_output_enabled": True,
                            "cms_state": "damping",
                        }
                    ).encode("utf-8")
                    self.send_response(503)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

                def log_message(self, format: str, *args: object) -> None:
                    return

            srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Health503Handler)
            srv_thread = threading.Thread(target=srv.serve_forever, daemon=True)
            srv_thread.start()
            try:
                port = srv.server_address[1]
                res_503 = run_watchdog({"DOSO_BRAINSTEM_HEALTH_URL": f"http://127.0.0.1:{port}/health"})
                self.assertEqual(res_503.returncode, 0, res_503.stderr)
                self.assertIn("REFUSING rollback", res_503.stderr)
                self.assertEqual((current / "version.txt").read_text(encoding="utf-8"), "1.1.0")
            finally:
                srv.shutdown()
                srv.server_close()

            # 6) Missing/DOWN USB-CAN hardware (can-up.py --check fails) -> MUST skip firmware rollback!
            fake_can_up = root / "fake_can_up.py"
            fake_can_up.write_text("import sys; sys.exit(1)\n", encoding="utf-8", newline="\n")
            res_can_fail = run_watchdog({"DOSO_CAN_UP_SCRIPT": to_posix_path(fake_can_up, bash, mode)})
            self.assertEqual(res_can_fail.returncode, 0, res_can_fail.stderr)
            self.assertIn("Hardware CAN check failed", res_can_fail.stderr)
            self.assertEqual((current / "version.txt").read_text(encoding="utf-8"), "1.1.0")

            # 7) Non-socketcan HAL backend (e.g. bench) skips can-up.py --check and rolls back cleanly!
            res_bench = run_watchdog(
                {
                    "DOSO_HAL_BACKEND": "bench",
                    "DOSO_CAN_UP_SCRIPT": to_posix_path(fake_can_up, bash, mode),
                }
            )
            self.assertEqual(res_bench.returncode, 0, res_bench.stderr)
            self.assertNotIn("Hardware CAN check failed", res_bench.stderr)
            self.assertIn("auto-rolling back", res_bench.stderr)

    def test_can_up_check_allows_up_1mbps_without_restart_ms_or_high_txqlen(self) -> None:
        import importlib.util
        import unittest.mock

        can_up_path = REPO_ROOT / "deploy" / "can-up.py"
        spec = importlib.util.spec_from_file_location("doso_can_up", can_up_path)
        assert spec is not None and spec.loader is not None
        can_up = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(can_up)

        fake_links = json.dumps(
            [
                {
                    "ifname": "can0",
                    "flags": ["UP"],
                    "txqlen": 10,
                    "linkinfo": {
                        "info_kind": "can",
                        "info_data": {"bittiming": {"bitrate": 1000000}, "restart_ms": 0},
                    },
                }
            ]
        )
        with unittest.mock.patch.object(can_up.subprocess, "check_output", return_value=fake_links):
            self.assertEqual(can_up.inspect_and_plan(("can0",), {}, check_only=True), [])
            planned = can_up.inspect_and_plan(("can0",), {}, check_only=False)
            self.assertTrue(any("restart-ms" in " ".join(cmd) for cmd in planned))

    def test_periodic_poll_recovers_stalled_ch340_usb_and_respects_cooldown_without_touching_root_hub(self) -> None:
        found = find_bash()
        self.assertIsNotNone(found, "bash must be available")
        assert found is not None
        bash, mode = found

        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            fake_bin = root / "bin_shim"
            fake_bin.mkdir()

            # Fake journalctl emitting persistent CH340 EIO error.
            journal_log = root / "journal.txt"
            journal_log.write_text(
                "WARN hal::remote_input: Failed to open YunZhuo serial port /dev/yunzhuo: Input/output error (os error 5)\n",
                encoding="utf-8",
                newline="\n",
            )
            jctl = fake_bin / "journalctl"
            jctl.write_text(
                f'#!/usr/bin/env bash\ncat "{to_posix_path(journal_log, bash, mode)}"\n',
                encoding="utf-8",
                newline="\n",
            )
            jctl.chmod(jctl.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

            # Fake sysfs hierarchy: /sys/class/tty/ttyUSB0/device -> .../1-1.2/1-1.2:1.0
            usb_dev = root / "sys_usb" / "1-1.2"
            usb_iface = usb_dev / "1-1.2:1.0"
            usb_iface.mkdir(parents=True)
            (usb_dev / "idVendor").write_text("1a86\n", encoding="utf-8", newline="\n")
            (usb_dev / "idProduct").write_text("7523\n", encoding="utf-8", newline="\n")
            auth_file = usb_dev / "authorized"
            auth_file.write_text("1\n", encoding="utf-8", newline="\n")

            sysfs_tty = root / "sys_tty"
            (sysfs_tty / "ttyUSB0").mkdir(parents=True)
            fake_dev = root / "dev"
            fake_dev.mkdir()
            tty_node = fake_dev / "ttyUSB0"
            tty_node.write_text("", encoding="utf-8")
            yunzhuo_link = fake_dev / "yunzhuo"

            subprocess.run(
                [
                    bash,
                    "-c",
                    'ln -sfn "$1" "$2" && ln -sfn "$3" "$4"',
                    "_",
                    to_posix_path(usb_iface, bash, mode),
                    to_posix_path(sysfs_tty / "ttyUSB0" / "device", bash, mode),
                    to_posix_path(tty_node, bash, mode),
                    to_posix_path(yunzhuo_link, bash, mode),
                ],
                check=True,
            )

            stamp_file = root / "usb-reset.ts"
            env = os.environ.copy()
            shim_posix = to_posix_path(fake_bin, bash, mode)
            env["PATH"] = f"{shim_posix}:{env.get('PATH', '')}" if os.name != "nt" else f"{fake_bin};{env.get('PATH', '')}"
            env.update(
                {
                    "DOSO_BRAINSTEM_WATCHDOG_ON_FAILURE": "0",
                    "DOSO_BRAINSTEM_WATCHDOG_SKIP_SYSTEMCTL": "1",
                    "DOSO_OTA_LOCK_FILE": to_posix_path(root / "no-lock", bash, mode),
                    "DOSO_REMOTE_PORT": to_posix_path(yunzhuo_link, bash, mode),
                    "DOSO_SYSFS_TTY_ROOT": to_posix_path(sysfs_tty, bash, mode),
                    "DOSO_YUNZHUO_USB_RESET_STAMP": to_posix_path(stamp_file, bash, mode),
                    "DOSO_YUNZHUO_USB_RESET_COOLDOWN_SEC": "60",
                }
            )

            # First periodic poll: EIO active -> toggles authorized 0 -> 1 and writes cooldown stamp.
            res1 = subprocess.run([bash, to_posix_path(WATCHDOG_SH, bash, mode)], env=env, capture_output=True, text=True)
            self.assertEqual(res1.returncode, 0, res1.stderr)
            self.assertIn("re-enumerating USB adapter", res1.stderr)
            self.assertIn("re-authorized", res1.stderr)
            self.assertEqual(auth_file.read_text(encoding="utf-8").strip(), "1")
            self.assertTrue(stamp_file.exists())

            # Second immediate poll: blocked by cooldown.
            res2 = subprocess.run([bash, to_posix_path(WATCHDOG_SH, bash, mode)], env=env, capture_output=True, text=True)
            self.assertEqual(res2.returncode, 0, res2.stderr)
            self.assertIn("USB reset in cooldown", res2.stderr)

            # Once serial opens after EIO, recovery is skipped even after cooldown cleared.
            stamp_file.unlink()
            journal_log.write_text(
                "WARN hal::remote_input: Failed to open YunZhuo serial port /dev/yunzhuo: Input/output error (os error 5)\n"
                "INFO hal::remote_input: YunZhuo serial port opened: /dev/yunzhuo\n",
                encoding="utf-8",
                newline="\n",
            )
            res3 = subprocess.run([bash, to_posix_path(WATCHDOG_SH, bash, mode)], env=env, capture_output=True, text=True)
            self.assertEqual(res3.returncode, 0, res3.stderr)
            self.assertNotIn("re-enumerating USB adapter", res3.stderr)
            self.assertFalse(stamp_file.exists())


if __name__ == "__main__":
    unittest.main()
