#!/usr/bin/env python3
"""Package universal ARM64 (GLIBC >= 2.31) DOSO Brainstem release archives.

Produces deterministic, POSIX-permissioned `.tar.gz` archives that work identically
on Ubuntu 20.04 (Jetson NX), Ubuntu 22.04 (RDK S100), and Ubuntu 24.04+:
  - doso-brainstem-<tag>-linux-arm64.tar.gz   (bin/doso-brainstem, bin/doso-cli, manifest/release JSON, SHA256SUMS)
  - doso-gestures-<tag>.tar.gz                (data/gestures/{index.json,library.json}, SHA256SUMS)
  - doso-models-<tag>.tar.gz                  (4 RL policy packages + ONNX + golden + SHA256SUMS)
  - SHA256SUMS.txt                            (top-level checksums for all tarballs)
  - RELEASE_NOTES.md                          (generated summary for GitHub Release)
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import pathlib
import subprocess
import sys
import tarfile
from datetime import datetime, timezone

TEXT_EXTENSIONS = {".json", ".yaml", ".yml", ".txt", ".md", ".env", ".sh", ".py", ".conf", ".service", ".rules"}
FIXED_MTIME = 1700000000  # deterministic tar mtime for reproducible checksums


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def read_normalized(path: pathlib.Path) -> bytes:
    raw = path.read_bytes()
    if path.suffix.lower() in TEXT_EXTENSIONS:
        raw = raw.replace(b"\r\n", b"\n")
    return raw


def add_bytes_to_tar(tf: tarfile.TarFile, arcname: str, data: bytes, mode: int) -> str:
    info = tarfile.TarInfo(name=arcname)
    info.size = len(data)
    info.mode = mode
    info.uid = 0
    info.gid = 0
    info.uname = "root"
    info.gname = "root"
    info.mtime = FIXED_MTIME
    tf.addfile(info, io.BytesIO(data))
    return sha256_bytes(data)


def write_tar_gz(out_path: pathlib.Path, entries: list[tuple[str, bytes, int]]) -> str:
    sums_lines: list[str] = []
    with tarfile.open(out_path, "w:gz", format=tarfile.GNU_FORMAT) as tf:
        for arcname, data, mode in entries:
            digest = add_bytes_to_tar(tf, arcname, data, mode)
            sums_lines.append(f"{digest}  {arcname}")
        sums_bytes = ("\n".join(sums_lines) + "\n").encode("utf-8")
        add_bytes_to_tar(tf, "SHA256SUMS", sums_bytes, 0o644)
    return sha256_bytes(out_path.read_bytes())


def detect_git_commit(repo_root: pathlib.Path) -> str:
    try:
        return (
            subprocess.check_output(
                ["git", "-C", str(repo_root), "rev-parse", "--short", "HEAD"],
                stderr=subprocess.DEVNULL,
            )
            .decode("utf-8")
            .strip()
        )
    except Exception:
        return "unknown"


def main() -> int:
    parser = argparse.ArgumentParser(description="Package DOSO Brainstem universal ARM64 release assets")
    parser.add_argument("--tag", required=True, help="Release tag (e.g. v0.0.4)")
    parser.add_argument("--commit", default=None, help="Short git commit SHA")
    parser.add_argument(
        "--bin-dir",
        required=True,
        help="Directory containing cross-built aarch64 `doso-brainstem` and `doso-cli`",
    )
    parser.add_argument("--out-dir", default="dist", help="Output directory for release archives")
    parser.add_argument("--repo-root", default=None, help="Repository root (defaults to parent of scripts/)")
    parser.add_argument(
        "--publish",
        action="store_true",
        help="Also publish/update the GitHub Release via `gh release create/upload`",
    )
    parser.add_argument("--repo", default="Kitjesen/brainstem", help="GitHub repo for --publish")
    parser.add_argument(
        "--sync-ota",
        action="store_true",
        help="Also run scripts/publish_cloud_ota.py to upload to private OSS, register Cloud OTA, and start canary rollout",
    )
    parser.add_argument("--ota-channel", default="auto", help="Channel for --sync-ota (auto/stable/qa/dev)")
    parser.add_argument("--auto-rollout", default="canary", choices=("canary", "none"), help="Auto-rollout mode for --sync-ota")
    args = parser.parse_args()

    repo_root = (
        pathlib.Path(args.repo_root).resolve()
        if args.repo_root
        else pathlib.Path(__file__).resolve().parent.parent
    )
    bin_dir = pathlib.Path(args.bin_dir).resolve()
    out_dir = pathlib.Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    tag = args.tag.strip()
    if not tag.startswith("v"):
        raise SystemExit(f"Tag must start with 'v', got: {tag!r}")
    commit = (args.commit or detect_git_commit(repo_root)).strip()
    built_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

    bs_bin = bin_dir / "doso-brainstem"
    cli_bin = bin_dir / "doso-cli"
    for p in (bs_bin, cli_bin):
        if not p.is_file():
            raise SystemExit(f"Missing required ARM64 binary: {p}")

    bs_bytes = bs_bin.read_bytes()
    cli_bytes = cli_bin.read_bytes()
    if not bs_bytes.startswith(b"\x7fELF") or not cli_bytes.startswith(b"\x7fELF"):
        raise SystemExit("Expected Linux ELF binaries for doso-brainstem and doso-cli")

    manifest_obj = {
        "version": tag,
        "release_id": tag,
        "commit": commit,
        "target": "aarch64-unknown-linux-gnu.2.31",
        "compat": "Linux aarch64 (Ubuntu 20.04 / 22.04 / 24.04+, GLIBC >= 2.31)",
        "built_at_utc": built_at,
    }
    release_obj = {
        "release_id": tag,
        "version": tag,
        "commit": commit,
        "target": "aarch64-unknown-linux-gnu.2.31",
    }
    manifest_bytes = (json.dumps(manifest_obj, indent=2) + "\n").encode("utf-8")
    release_bytes = (json.dumps(release_obj, indent=2) + "\n").encode("utf-8")

    # Collect 35-gesture library entries first so both the core OTA archive and standalone tarball share them
    gestures_dir = repo_root / "data" / "gestures"
    gesture_entries: list[tuple[str, bytes, int]] = []
    for name in ("index.json", "library.json"):
        p = gestures_dir / name
        if not p.is_file():
            raise SystemExit(f"Missing gesture file: {p}")
        gesture_entries.append((f"data/gestures/{name}", read_normalized(p), 0o644))

    # 1. Core universal ARM64 binary + bundled gestures tarball (atomic OTA package)
    bs_tar_name = f"doso-brainstem-{tag}-linux-arm64.tar.gz"
    bs_tar_path = out_dir / bs_tar_name
    bs_tar_sha = write_tar_gz(
        bs_tar_path,
        [
            ("bin/doso-brainstem", bs_bytes, 0o755),
            ("bin/doso-cli", cli_bytes, 0o755),
            ("manifest.json", manifest_bytes, 0o644),
            ("release.json", release_bytes, 0o644),
            *gesture_entries,
        ],
    )

    # 2. Standalone 35-gesture library tarball (normalized LF)
    gestures_tar_name = f"doso-gestures-{tag}.tar.gz"
    gestures_tar_path = out_dir / gestures_tar_name
    gestures_tar_sha = write_tar_gz(gestures_tar_path, gesture_entries)

    # 3. RL policy models tarball (4 default slots + preserved single_frame_height_v2 fallback)
    models_root = repo_root / "models"
    model_rel_paths = [
        "operator_modes.json",
        "thunder_flat_w5_model89999_static_b1_arm64.onnx",
        "thunder_cts_moe_v39_model61128_static_b1_arm64.onnx",
        "height/height_th3f11_policy.onnx",
        "height/single_frame_height_v2.json",
        "height/single_frame_height_v2_policy.onnx",
        "recovery/model.json",
        "recovery/policy_estimator_actor.onnx",
        "profiles/flat_w5_model89999_kp80_policy_zero_20260929.json",
        "profiles/cts_v39_model61128_inherited_pd_20261023.json",
        "profiles/single_frame_height_v2.json",
        "packages/flat_w5/policy.yaml",
        "packages/flat_w5/golden.json",
        "packages/stairs_cts_v39/policy.yaml",
        "packages/stairs_cts_v39/golden.json",
        "packages/height_th3f11/policy.yaml",
        "packages/height_th3f11/golden.json",
        "packages/single_frame_height_v2/policy.yaml",
        "packages/single_frame_height_v2/golden.json",
        "packages/recovery_v89/policy.yaml",
        "packages/recovery_v89/golden.json",
    ]
    model_entries: list[tuple[str, bytes, int]] = []
    for rel in model_rel_paths:
        p = models_root / rel
        if not p.is_file():
            raise SystemExit(f"Missing model file: {p}")
        model_entries.append((f"models/{rel}", read_normalized(p), 0o644))
    models_tar_name = f"doso-models-{tag}.tar.gz"
    models_tar_path = out_dir / models_tar_name
    models_tar_sha = write_tar_gz(models_tar_path, model_entries)

    # 4. Top-level SHA256SUMS.txt
    top_sums = (
        f"{bs_tar_sha}  {bs_tar_name}\n"
        f"{gestures_tar_sha}  {gestures_tar_name}\n"
        f"{models_tar_sha}  {models_tar_name}\n"
    )
    sums_path = out_dir / "SHA256SUMS.txt"
    sums_path.write_bytes(top_sums.encode("utf-8"))

    # 5. Structured Release Notes
    notes = f"""## DOSO Brainstem {tag}

- **Commit**: `{commit}`
- **Binary Target**: `aarch64-unknown-linux-gnu.2.31` (Universal Linux ARM64)
- **OS Compatibility**: Ubuntu 20.04 (Jetson Xavier NX, GLIBC 2.31), Ubuntu 22.04 (RDK S100/S100P, GLIBC 2.35), Ubuntu 24.04+

### Release Assets

| Asset | Contents | SHA-256 |
|---|---|---|
| `{bs_tar_name}` | `bin/doso-brainstem`, `bin/doso-cli`, `data/gestures/{{index,library}}.json`, `manifest.json`, `release.json`, `SHA256SUMS` | `{bs_tar_sha}` |
| `{gestures_tar_name}` | 35 onboard gestures (`data/gestures/{{index,library}}.json`, LF) | `{gestures_tar_sha}` |
| `{models_tar_name}` | RL policy packages (`flat_w5`, `stairs_cts_v39`, `height_th3f11` [default `height`, `0.15~0.44m`], `recovery_v89`, plus preserved `single_frame_height_v2` fallback) | `{models_tar_sha}` |
| `SHA256SUMS.txt` | Top-level archive checksums | — |

### Embedded Binary Checksums

- `doso-brainstem`: `{sha256_bytes(bs_bytes)}` ({len(bs_bytes):,} bytes)
- `doso-cli`: `{sha256_bytes(cli_bytes)}` ({len(cli_bytes):,} bytes)

### Quick Install on Robot (Ubuntu 20.04 / 22.04+)

```bash
REL="/opt/doso/components/brainstem/releases/{tag}"
sudo mkdir -p "$REL"
sudo tar -xzf {bs_tar_name} -C "$REL"
sudo ln -sfn "$REL" /opt/doso/components/brainstem/current
sudo ln -sfn /opt/doso/components/brainstem/current /opt/doso/current
sudo systemctl restart doso-brainstem.service
```
"""
    notes_path = out_dir / "RELEASE_NOTES.md"
    notes_path.write_bytes(notes.encode("utf-8"))

    print(f"PACKAGED_TAG={tag}")
    print(f"ASSET_BRAINSTEM={bs_tar_path} sha256={bs_tar_sha}")
    print(f"ASSET_GESTURES={gestures_tar_path} sha256={gestures_tar_sha}")
    print(f"ASSET_MODELS={models_tar_path} sha256={models_tar_sha}")

    if args.publish:
        assets = [str(bs_tar_path), str(gestures_tar_path), str(models_tar_path), str(sums_path)]
        check = subprocess.run(
            ["gh", "release", "view", tag, "--repo", args.repo],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if check.returncode == 0:
            subprocess.check_call(
                ["gh", "release", "upload", tag, "--repo", args.repo, "--clobber", *assets]
            )
            subprocess.check_call(
                ["gh", "release", "edit", tag, "--repo", args.repo, "--notes-file", str(notes_path)]
            )
        else:
            subprocess.check_call(
                [
                    "gh",
                    "release",
                    "create",
                    tag,
                    "--repo",
                    args.repo,
                    "--title",
                    f"DOSO Brainstem {tag}",
                    "--notes-file",
                    str(notes_path),
                    *assets,
                ]
            )
        print(f"PUBLISHED_RELEASE=https://github.com/{args.repo}/releases/tag/{tag}")

    if args.sync_ota:
        sync_script = pathlib.Path(__file__).resolve().parent / "publish_cloud_ota.py"
        subprocess.check_call(
            [
                sys.executable,
                str(sync_script),
                "--tag",
                tag,
                "--archive",
                str(bs_tar_path),
                "--channel",
                args.ota_channel,
                "--hw-rev",
                "arm64-universal",
                "--auto-rollout",
                args.auto_rollout,
                "--overwrite",
            ]
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
