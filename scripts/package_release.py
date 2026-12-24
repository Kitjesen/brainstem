#!/usr/bin/env python3
"""Package universal ARM64 (GLIBC >= 2.31) DOSO Brainstem release archives.

Produces deterministic, POSIX-permissioned `.tar.gz` archives that work identically
on Ubuntu 20.04 (Jetson NX), Ubuntu 22.04 (RDK S100), and Ubuntu 24.04+:
  - doso-brainstem-<tag>-linux-arm64.tar.gz   (bin/doso-brainstem, bin/doso-cli, manifest/release JSON, SHA256SUMS)
  - doso-gestures-<tag>.tar.gz                (data/gestures/{index.json,library.json}, SHA256SUMS)
  - doso-models-<tag>.tar.gz                  (10 RL policy packages + ONNX + golden + SHA256SUMS)
  - SHA256SUMS.txt                            (top-level checksums for all tarballs)
  - RELEASE_NOTES.md                          (generated summary for GitHub Release)
"""

from __future__ import annotations

import argparse
import concurrent.futures
import gzip
import hashlib
import io
import json
import os
import pathlib
import subprocess
import sys
import tarfile
from datetime import datetime, timezone

TEXT_EXTENSIONS = {".json", ".yaml", ".yml", ".txt", ".md", ".env", ".sh", ".py", ".conf", ".service", ".rules"}
FIXED_MTIME = 1700000000  # deterministic tar mtime for reproducible checksums

ACTIVE_POLICY_PACKAGES = (
    "thunder_flat_v1_0_0",
    "thunder_stairs_v0_0_13",
    "thunder_platform_v2_8_0",
    "thunder_handstand_v3_0_0",
    "thunder_broadjump_v0_0_19",
    "thunder_runjump_v0_0_19",
    "thunder_elbow_v0_6_5",
    "thunder_height_v1_0_0",
    "thunder_backflip_v5_1_0",
    "thunder_posture_v1_0_0",
    "thunder_recovery_v0_0_13",
)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def verify_aarch64_elf(data: bytes, label: str) -> None:
    if len(data) < 20 or not data.startswith(b"\x7fELF"):
        raise SystemExit(f"Expected Linux ELF binary for {label}")
    ei_class = data[4]
    ei_data = data[5]
    if ei_class != 2 or ei_data != 1:
        raise SystemExit(
            f"Expected 64-bit little-endian ELF for {label}, got class={ei_class} data={ei_data}"
        )
    e_machine = int.from_bytes(data[18:20], "little")
    if e_machine != 183:  # EM_AARCH64
        raise SystemExit(
            f"Expected AArch64 ELF (e_machine=183) for {label}, got e_machine={e_machine}"
        )


def _strip_yaml_scalar(raw_val: str) -> str:
    val = raw_val.strip()
    if len(val) >= 2 and val[0] == val[-1] and val[0] in ('"', "'"):
        return val[1:-1]
    if "#" in val:
        val = val.split("#", 1)[0].strip()
    return val.strip('"').strip("'")


def _extract_model_rel_from_yaml(raw_yaml: str) -> str:
    in_model_block = False
    model_indent = -1
    for line in raw_yaml.replace("\r\n", "\n").splitlines():
        stripped = line.lstrip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(stripped)
        if indent == 0 and stripped.startswith("model:"):
            rest = _strip_yaml_scalar(stripped.split(":", 1)[1])
            if rest:
                return rest
            in_model_block = True
            model_indent = indent
            continue
        if in_model_block:
            if indent <= model_indent:
                in_model_block = False
            elif stripped.startswith("file:"):
                val = _strip_yaml_scalar(stripped.split(":", 1)[1])
                if val:
                    return val
    return "model.onnx"


def normalize_policy_yaml_for_ota(raw_yaml: str) -> bytes:
    out_lines: list[str] = []
    replaced = False
    in_model_block = False
    model_indent = -1
    for line in raw_yaml.replace("\r\n", "\n").splitlines():
        stripped = line.lstrip()
        indent = len(line) - len(stripped)
        if not replaced and stripped and not stripped.startswith("#"):
            if indent == 0 and stripped.startswith("model:"):
                rest = _strip_yaml_scalar(stripped.split(":", 1)[1])
                if rest:
                    out_lines.append('model: "model.onnx"')
                    replaced = True
                    continue
                in_model_block = True
                model_indent = indent
                out_lines.append(line)
                continue
            if in_model_block:
                if indent <= model_indent:
                    in_model_block = False
                elif stripped.startswith("file:"):
                    out_lines.append(f'{" " * indent}file: "model.onnx"')
                    replaced = True
                    in_model_block = False
                    continue
        out_lines.append(line)
    return ("\n".join(out_lines) + "\n").encode("utf-8")


def validate_policy_package_safety(pkg_dir: pathlib.Path, raw_yaml: str) -> None:
    """Reject dangerous stairs speed-limit regressions at package time."""
    if "stairs" not in pkg_dir.name.lower():
        return
    in_limits = False
    limits_indent = -1
    limits: dict[str, float] = {}
    for line in raw_yaml.replace("\r\n", "\n").splitlines():
        stripped = line.lstrip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(stripped)
        if indent == 0 and stripped.startswith("command_limits:"):
            in_limits = True
            limits_indent = indent
            continue
        if in_limits:
            if indent <= limits_indent:
                break
            if ":" in stripped:
                key, raw_val = stripped.split(":", 1)
                try:
                    limits[key.strip()] = float(_strip_yaml_scalar(raw_val))
                except ValueError:
                    pass
    vx_max = limits.get("vx_max")
    high_vx_max = limits.get("high_vx_max")
    high_vx_reverse_max = limits.get("high_vx_reverse_max")
    if vx_max is None or vx_max > 1.0 + 1e-6:
        raise SystemExit(
            f"Refusing to package {pkg_dir.name}: stairs Normal vx_max must be <= 1.0 m/s (got {vx_max!r})"
        )
    if high_vx_max is None or high_vx_max < vx_max:
        raise SystemExit(
            f"Refusing to package {pkg_dir.name}: stairs policy must define dual-speed high_vx_max >= vx_max (got {high_vx_max!r})"
        )
    if high_vx_max > 2.0 + 1e-6:
        raise SystemExit(
            f"Refusing to package {pkg_dir.name}: stairs High high_vx_max must be <= 2.0 m/s (got {high_vx_max!r})"
        )
    if high_vx_reverse_max is not None and high_vx_reverse_max > 1.5 + 1e-6:
        raise SystemExit(
            f"Refusing to package {pkg_dir.name}: stairs High high_vx_reverse_max must be <= 1.5 m/s (got {high_vx_reverse_max!r})"
        )


def build_standalone_policy_entries(pkg_dir: pathlib.Path) -> list[tuple[str, bytes, int]]:
    yaml_path = pkg_dir / "policy.yaml"
    if not yaml_path.is_file():
        raise SystemExit(f"Missing policy.yaml in {pkg_dir}")
    raw_yaml = yaml_path.read_text(encoding="utf-8")
    validate_policy_package_safety(pkg_dir, raw_yaml)
    model_rel = _extract_model_rel_from_yaml(raw_yaml)
    onnx_path = (pkg_dir / model_rel).resolve()
    if not onnx_path.is_file():
        raise SystemExit(f"Missing ONNX model referenced by {yaml_path}: {onnx_path}")
    entries: list[tuple[str, bytes, int]] = [
        ("policy.yaml", normalize_policy_yaml_for_ota(raw_yaml), 0o644),
        ("model.onnx", onnx_path.read_bytes(), 0o644),
    ]
    golden_path = pkg_dir / "golden.json"
    if golden_path.is_file():
        entries.append(("golden.json", read_normalized(golden_path), 0o644))
    return entries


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


class _HashingWriter:
    def __init__(self, inner) -> None:
        self._inner = inner
        self._h = hashlib.sha256()

    def write(self, data: bytes) -> int:
        self._h.update(data)
        return self._inner.write(data)

    def flush(self) -> None:
        self._inner.flush()

    def hexdigest(self) -> str:
        return self._h.hexdigest()


def write_tar_gz(out_path: pathlib.Path, entries: list[tuple[str, bytes, int]]) -> str:
    sums_lines: list[str] = []
    with out_path.open("wb") as raw_f:
        hasher = _HashingWriter(raw_f)
        with (
            gzip.GzipFile(filename="", mode="wb", fileobj=hasher, mtime=FIXED_MTIME) as gz_f,
            tarfile.open(fileobj=gz_f, mode="w", format=tarfile.GNU_FORMAT) as tf,
        ):
            for arcname, data, mode in entries:
                digest = add_bytes_to_tar(tf, arcname, data, mode)
                sums_lines.append(f"{digest}  {arcname}")
            sums_bytes = ("\n".join(sums_lines) + "\n").encode("utf-8")
            add_bytes_to_tar(tf, "SHA256SUMS", sums_bytes, 0o644)
    return hasher.hexdigest()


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


def detect_git_commit_time_utc(repo_root: pathlib.Path) -> str:
    try:
        raw = (
            subprocess.check_output(
                ["git", "-C", str(repo_root), "show", "-s", "--format=%cI", "HEAD"],
                stderr=subprocess.DEVNULL,
            )
            .decode("utf-8")
            .strip()
        )
        if raw:
            dt = datetime.fromisoformat(raw.replace("Z", "+00:00"))
            return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    except Exception:
        pass
    return "1970-01-01T00:00:00Z"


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
    parser.add_argument(
        "--policy-packages",
        action="store_true",
        help="Also emit deterministic Channel B standalone policy_package tarballs (doso-policy-<name>-<tag>.tar.gz)",
    )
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
    built_at = detect_git_commit_time_utc(repo_root)

    bs_bin = bin_dir / "doso-brainstem"
    cli_bin = bin_dir / "doso-cli"
    for p in (bs_bin, cli_bin):
        if not p.is_file():
            raise SystemExit(f"Missing required ARM64 binary: {p}")

    bs_bytes = bs_bin.read_bytes()
    cli_bytes = cli_bin.read_bytes()
    verify_aarch64_elf(bs_bytes, "doso-brainstem")
    verify_aarch64_elf(cli_bytes, "doso-cli")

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

    # Prepare tarball inputs sequentially, then compress & hash all archives concurrently.
    bs_tar_name = f"doso-brainstem-{tag}-linux-arm64.tar.gz"
    bs_tar_path = out_dir / bs_tar_name
    bs_entries = [
        ("bin/doso-brainstem", bs_bytes, 0o755),
        ("bin/doso-cli", cli_bytes, 0o755),
        ("manifest.json", manifest_bytes, 0o644),
        ("release.json", release_bytes, 0o644),
        *gesture_entries,
    ]

    gestures_tar_name = f"doso-gestures-{tag}.tar.gz"
    gestures_tar_path = out_dir / gestures_tar_name

    models_root = repo_root / "models"
    model_rel_paths = [
        "operator_modes.json",
        "thunder_flat_w5_model89999_static_b1_arm64.onnx",
        "height/height_th3f11_policy.onnx",
        "profiles/flat_w5_model89999_kp80_policy_zero_20260929.json",
    ]
    for pkg_name in ACTIVE_POLICY_PACKAGES:
        pkg_dir = models_root / "packages" / pkg_name
        pkg_yaml_path = pkg_dir / "policy.yaml"
        if not pkg_yaml_path.is_file():
            raise SystemExit(f"Missing model file: {pkg_yaml_path}")
        validate_policy_package_safety(pkg_dir, pkg_yaml_path.read_text(encoding="utf-8"))
        model_rel_paths.extend(
            [
                f"packages/{pkg_name}/policy.yaml",
                f"packages/{pkg_name}/golden.json",
            ]
        )
        if (pkg_dir / "model.onnx").is_file():
            model_rel_paths.append(f"packages/{pkg_name}/model.onnx")

    model_entries: list[tuple[str, bytes, int]] = []
    for rel in model_rel_paths:
        p = models_root / rel
        if not p.is_file():
            raise SystemExit(f"Missing model file: {p}")
        model_entries.append((f"models/{rel}", read_normalized(p), 0o644))
    models_tar_name = f"doso-models-{tag}.tar.gz"
    models_tar_path = out_dir / models_tar_name

    with concurrent.futures.ThreadPoolExecutor(
        max_workers=min(16, max(4, os.cpu_count() or 4))
    ) as pool:
        bs_fut = pool.submit(write_tar_gz, bs_tar_path, bs_entries)
        gestures_fut = pool.submit(write_tar_gz, gestures_tar_path, gesture_entries)
        models_fut = pool.submit(write_tar_gz, models_tar_path, model_entries)

        pkg_futs: list[tuple[str, pathlib.Path, concurrent.futures.Future[str]]] = []
        if args.policy_packages:
            for pkg_name in ACTIVE_POLICY_PACKAGES:
                pkg_dir = models_root / "packages" / pkg_name
                pkg_tar_name = f"doso-policy-{pkg_name}-{tag}.tar.gz"
                pkg_tar_path = out_dir / pkg_tar_name
                pkg_futs.append(
                    (
                        pkg_name,
                        pkg_tar_path,
                        pool.submit(
                            lambda pd=pkg_dir, pt=pkg_tar_path: write_tar_gz(
                                pt, build_standalone_policy_entries(pd)
                            )
                        ),
                    )
                )

        bs_tar_sha = bs_fut.result()
        gestures_tar_sha = gestures_fut.result()
        models_tar_sha = models_fut.result()
        policy_tar_records = [
            (pkg_name, pkg_tar_path, fut.result())
            for pkg_name, pkg_tar_path, fut in pkg_futs
        ]

    # 4. Top-level SHA256SUMS.txt
    top_sums_lines = [
        f"{bs_tar_sha}  {bs_tar_name}",
        f"{gestures_tar_sha}  {gestures_tar_name}",
        f"{models_tar_sha}  {models_tar_name}",
    ]
    for _, pkg_tar_path, pkg_tar_sha in policy_tar_records:
        top_sums_lines.append(f"{pkg_tar_sha}  {pkg_tar_path.name}")
    top_sums = "\n".join(top_sums_lines) + "\n"
    sums_path = out_dir / "SHA256SUMS.txt"
    sums_path.write_bytes(top_sums.encode("utf-8"))

    # 5. Structured Release Notes
    policy_notes_rows = "".join(
        f"| `{pkg_tar_path.name}` | Channel B standalone policy `{pkg_name}` (`policy.yaml`, `model.onnx`, `golden.json`, `SHA256SUMS`) | `{pkg_tar_sha}` |\n"
        for pkg_name, pkg_tar_path, pkg_tar_sha in policy_tar_records
    )
    notes = f"""## DOSO Brainstem {tag}

- **Commit**: `{commit}`
- **Binary Target**: `aarch64-unknown-linux-gnu.2.31` (Universal Linux ARM64)
- **OS Compatibility**: Ubuntu 20.04 (Jetson Xavier NX, GLIBC 2.31), Ubuntu 22.04 (RDK S100/S100P, GLIBC 2.35), Ubuntu 24.04+

### Release Assets

| Asset | Contents | SHA-256 |
|---|---|---|
| `{bs_tar_name}` | `bin/doso-brainstem`, `bin/doso-cli`, `data/gestures/{{index,library}}.json`, `manifest.json`, `release.json`, `SHA256SUMS` | `{bs_tar_sha}` |
| `{gestures_tar_name}` | 35 onboard gestures (`data/gestures/{{index,library}}.json`, LF) | `{gestures_tar_sha}` |
| `{models_tar_name}` | 11 active RL policy packages (`thunder_flat_v1_0_0`, `thunder_stairs_v0_0_13` [default], `thunder_platform_v2_8_0`, `thunder_handstand_v3_0_0`, `thunder_broadjump_v0_0_19`, `thunder_runjump_v0_0_19`, `thunder_elbow_v0_6_5`, `thunder_height_v1_0_0`, `thunder_backflip_v5_1_0`, `thunder_posture_v1_0_0`, `thunder_recovery_v0_0_13`) | `{models_tar_sha}` |
{policy_notes_rows}| `SHA256SUMS.txt` | Top-level archive checksums | — |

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
    for pkg_name, pkg_tar_path, pkg_tar_sha in policy_tar_records:
        print(f"ASSET_POLICY_{pkg_name.upper()}={pkg_tar_path} sha256={pkg_tar_sha}")

    if args.publish:
        assets = [
            str(bs_tar_path),
            str(gestures_tar_path),
            str(models_tar_path),
            *(str(p) for _, p, _ in policy_tar_records),
            str(sums_path),
        ]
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
