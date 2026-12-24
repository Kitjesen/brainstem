#!/usr/bin/env python3
"""Unit tests for Brainstem OTA release and Channel B policy packagers."""

from __future__ import annotations

import pathlib
import subprocess
import sys
import tarfile
import tempfile
import unittest


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent


class TestBrainstemPackagers(unittest.TestCase):
    def test_export_doso_policy_pack_ota_is_deterministic_and_self_contained(self) -> None:
        script = REPO_ROOT / "tools" / "export_doso_policy.py"
        pkg_dir = REPO_ROOT / "models" / "packages" / "thunder_flat_v1_0_0"
        with tempfile.TemporaryDirectory() as td:
            td_path = pathlib.Path(td)
            tar1 = td_path / "flat1.tar.gz"
            tar2 = td_path / "flat2.tar.gz"
            for out in (tar1, tar2):
                res = subprocess.run(
                    [
                        sys.executable,
                        str(script),
                        "pack-ota",
                        "--pkg-dir",
                        str(pkg_dir),
                        "--out",
                        str(out),
                    ],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                self.assertIn("POLICY_OTA_SHA256=", res.stdout)

            self.assertEqual(
                tar1.read_bytes(),
                tar2.read_bytes(),
                "Channel B policy_package tarball must be byte-deterministic",
            )
            with tarfile.open(tar1, "r:gz") as tf:
                names = tf.getnames()
                self.assertEqual(
                    names, ["policy.yaml", "model.onnx", "golden.json", "SHA256SUMS"]
                )
                yaml_txt = tf.extractfile("policy.yaml").read().decode("utf-8")
                self.assertIn('file: "model.onnx"', yaml_txt)
                self.assertNotIn("\r", yaml_txt)
                sums_txt = tf.extractfile("SHA256SUMS").read().decode("utf-8")
                self.assertNotIn("\r", sums_txt)
                self.assertIn("  policy.yaml", sums_txt)
                self.assertIn("  model.onnx", sums_txt)

    def test_package_release_rejects_wrong_elf_arch_and_emits_policy_tarballs(self) -> None:
        script = REPO_ROOT / "scripts" / "package_release.py"
        with tempfile.TemporaryDirectory() as td:
            td_path = pathlib.Path(td)
            x86_dir = td_path / "bin_x86"
            x86_dir.mkdir()
            x86_hdr = bytearray(64)
            x86_hdr[0:4] = b"\x7fELF"
            x86_hdr[4] = 2
            x86_hdr[5] = 1
            x86_hdr[18:20] = (62).to_bytes(2, "little")
            (x86_dir / "doso-brainstem").write_bytes(x86_hdr)
            (x86_dir / "doso-cli").write_bytes(x86_hdr)

            bad = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--tag",
                    "v0.0.99",
                    "--bin-dir",
                    str(x86_dir),
                    "--out-dir",
                    str(td_path / "dist_bad"),
                    "--repo-root",
                    str(REPO_ROOT),
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("e_machine=62", bad.stderr + bad.stdout)

            arm_dir = td_path / "bin_arm"
            arm_dir.mkdir()
            arm_hdr = bytearray(64)
            arm_hdr[0:4] = b"\x7fELF"
            arm_hdr[4] = 2
            arm_hdr[5] = 1
            arm_hdr[18:20] = (183).to_bytes(2, "little")
            (arm_dir / "doso-brainstem").write_bytes(arm_hdr)
            (arm_dir / "doso-cli").write_bytes(arm_hdr)

            dist_dir = td_path / "dist_ok"
            res = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--tag",
                    "v0.0.99",
                    "--bin-dir",
                    str(arm_dir),
                    "--out-dir",
                    str(dist_dir),
                    "--repo-root",
                    str(REPO_ROOT),
                    "--policy-packages",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertIn("ASSET_POLICY_THUNDER_FLAT_V1_0_0=", res.stdout)
            for fname in (
                "doso-brainstem-v0.0.99-linux-arm64.tar.gz",
                "doso-policy-thunder_flat_v1_0_0-v0.0.99.tar.gz",
                "doso-policy-thunder_stairs_v0_0_13-v0.0.99.tar.gz",
                "doso-policy-thunder_platform_v2_8_0-v0.0.99.tar.gz",
                "doso-policy-thunder_handstand_v3_0_0-v0.0.99.tar.gz",
                "doso-policy-thunder_broadjump_v0_0_19-v0.0.99.tar.gz",
                "doso-policy-thunder_runjump_v0_0_19-v0.0.99.tar.gz",
                "doso-policy-thunder_elbow_v0_6_5-v0.0.99.tar.gz",
                "doso-policy-thunder_height_v1_0_0-v0.0.99.tar.gz",
                "doso-policy-thunder_backflip_v5_1_0-v0.0.99.tar.gz",
                "doso-policy-thunder_posture_v1_0_0-v0.0.99.tar.gz",
                "doso-policy-thunder_recovery_v0_0_13-v0.0.99.tar.gz",
            ):
                self.assertTrue((dist_dir / fname).is_file(), f"missing {fname}")
            sums = (dist_dir / "SHA256SUMS.txt").read_text(encoding="utf-8")
            self.assertIn("doso-policy-thunder_flat_v1_0_0-v0.0.99.tar.gz", sums)

            dist_dir2 = td_path / "dist_ok2"
            subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--tag",
                    "v0.0.99",
                    "--bin-dir",
                    str(arm_dir),
                    "--out-dir",
                    str(dist_dir2),
                    "--repo-root",
                    str(REPO_ROOT),
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                (dist_dir / "doso-brainstem-v0.0.99-linux-arm64.tar.gz").read_bytes(),
                (dist_dir2 / "doso-brainstem-v0.0.99-linux-arm64.tar.gz").read_bytes(),
                "doso-brainstem tarball must be byte-deterministic across repeated runs",
            )

    def test_standalone_policy_entries_support_map_and_string_model_forms(self) -> None:
        import importlib.util

        pkg_script = pathlib.Path(__file__).resolve().parent / "package_release.py"
        spec = importlib.util.spec_from_file_location("package_release", pkg_script)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)

            map_dir = root / "map_pkg"
            (map_dir / "sub").mkdir(parents=True)
            (map_dir / "sub" / "net.onnx").write_bytes(b"ONNX-MAP")
            (map_dir / "policy.yaml").write_text(
                "name: map_pol\nmeta:\n  file: keep_me.txt\nmodel:\n  file: \"sub/net.onnx\"\n  step_dt_s: 0.02\n",
                encoding="utf-8",
            )
            map_entries = dict((k, v) for k, v, _ in mod.build_standalone_policy_entries(map_dir))
            map_yaml = map_entries["policy.yaml"].decode("utf-8")
            self.assertIn('  file: keep_me.txt', map_yaml)
            self.assertIn('  file: "model.onnx"', map_yaml)
            self.assertEqual(map_entries["model.onnx"], b"ONNX-MAP")

            str_dir = root / "str_pkg"
            (str_dir / "models").mkdir(parents=True)
            (str_dir / "models" / "short.onnx").write_bytes(b"ONNX-STR")
            (str_dir / "policy.yaml").write_text(
                "name: str_pol\nmeta:\n  file: keep_me.txt\nmodel: \"models/short.onnx\" # inline\n",
                encoding="utf-8",
            )
            str_entries = dict((k, v) for k, v, _ in mod.build_standalone_policy_entries(str_dir))
            str_yaml = str_entries["policy.yaml"].decode("utf-8")
            self.assertIn('  file: keep_me.txt', str_yaml)
            self.assertIn('model: "model.onnx"', str_yaml)
            self.assertEqual(str_entries["model.onnx"], b"ONNX-STR")

    def test_validate_policy_package_safety_rejects_uncapped_stairs_policy(self) -> None:
        import importlib.util

        pkg_script = pathlib.Path(__file__).resolve().parent / "package_release.py"
        spec = importlib.util.spec_from_file_location("package_release", pkg_script)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        stairs_dir = pathlib.Path("thunder_stairs_v0_0_13")
        with self.assertRaises(SystemExit):
            mod.validate_policy_package_safety(
                stairs_dir,
                "name: thunder_stairs_v0_0_13\ncommand_limits:\n  vx_max: 3.8\n",
            )
        with self.assertRaises(SystemExit):
            mod.validate_policy_package_safety(
                stairs_dir,
                "name: thunder_stairs_v0_0_13\ncommand_limits:\n  vx_max: 1.0\n",
            )
        with self.assertRaises(SystemExit):
            mod.validate_policy_package_safety(
                stairs_dir,
                "name: thunder_stairs_v0_0_13\ncommand_limits:\n  vx_max: 1.0\n  high_vx_max: 3.8\n",
            )
        with self.assertRaises(SystemExit):
            mod.validate_policy_package_safety(
                stairs_dir,
                "name: thunder_stairs_v0_0_13\ncommand_limits:\n  vx_max: 1.0\n  high_vx_max: 2.0\n  high_vx_reverse_max: 2.0\n",
            )
        mod.validate_policy_package_safety(
            stairs_dir,
            "name: thunder_stairs_v0_0_13\ncommand_limits:\n  vx_max: 1.0\n  high_vx_max: 2.0\n  high_vx_reverse_max: 1.5\n",
        )


if __name__ == "__main__":
    unittest.main()
