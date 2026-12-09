#!/usr/bin/env python3
"""Bring up or verify 4-channel 1 Mbps SocketCAN links (can0..can3) without transmitting CAN frames."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import time

DEFAULT_IFACES = ("can0", "can1", "can2", "can3")
IP = shutil.which("ip") or ("/usr/sbin/ip" if Path("/usr/sbin/ip").exists() else "/sbin/ip")


def settle_udev(timeout_sec: int = 5) -> None:
    udevadm = shutil.which("udevadm")
    if not udevadm:
        return
    try:
        subprocess.run(
            [udevadm, "settle", f"--timeout={timeout_sec}"],
            check=False,
            timeout=timeout_sec + 2,
        )
    except Exception:
        pass


def parse_usb_routes(raw: str) -> dict[str, str]:
    routes: dict[str, str] = {}
    for item in raw.split(","):
        item = item.strip()
        if not item:
            continue
        if "=" not in item:
            raise ValueError(f"Invalid route entry '{item}', expected canX=usb-path")
        k, v = item.split("=", 1)
        routes[k.strip()] = v.strip()
    return routes


def inspect_and_plan(
    ifaces: tuple[str, ...], strict_routes: dict[str, str], check_only: bool = False
) -> list[list[str]]:
    links = json.loads(
        subprocess.check_output([IP, "-details", "-json", "link", "show", "type", "can"], text=True)
    )
    indexed = {link["ifname"]: link for link in links}
    commands: list[list[str]] = []
    for name in ifaces:
        if name not in indexed:
            raise RuntimeError(f"{name}: CAN interface not found")
        if name in strict_routes:
            dev_path = str(Path(f"/sys/class/net/{name}/device").resolve(strict=True))
            usb_id = Path(dev_path).name.split(":")[0]
            if usb_id != strict_routes[name]:
                raise RuntimeError(f"{name}: USB topology mismatch ({usb_id} != {strict_routes[name]})")
        link = indexed[name]
        if link.get("linkinfo", {}).get("info_kind") != "can":
            raise RuntimeError(f"{name}: not a SocketCAN link")
        if "UP" in link.get("flags", []):
            bitrate = link["linkinfo"].get("info_data", {}).get("bittiming", {}).get("bitrate")
            restart_ms = link["linkinfo"].get("info_data", {}).get("restart_ms", 0)
            txqlen = link.get("txqlen", 0)
            if bitrate != 1000000:
                if check_only:
                    raise RuntimeError(f"{name}: already UP at unexpected bitrate {bitrate} (expected 1000000)")
                commands.extend([
                    [IP, "link", "set", "dev", name, "down"],
                    [IP, "link", "set", "dev", name, "type", "can", "bitrate", "1000000", "restart-ms", "100"],
                    [IP, "link", "set", "dev", name, "txqueuelen", "128"],
                    [IP, "link", "set", "dev", name, "up"],
                ])
            elif not restart_ms:
                if not check_only:
                    commands.extend([
                        [IP, "link", "set", "dev", name, "down"],
                        [IP, "link", "set", "dev", name, "type", "can", "bitrate", "1000000", "restart-ms", "100"],
                        [IP, "link", "set", "dev", name, "txqueuelen", "128"],
                        [IP, "link", "set", "dev", name, "up"],
                    ])
            elif txqlen < 128:
                if not check_only:
                    commands.append([IP, "link", "set", "dev", name, "txqueuelen", "128"])
        else:
            commands.extend([
                [IP, "link", "set", "dev", name, "type", "can", "bitrate", "1000000", "restart-ms", "100"],
                [IP, "link", "set", "dev", name, "txqueuelen", "128"],
                [IP, "link", "set", "dev", name, "up"],
            ])
    return commands


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="Read-only: fail if any link is DOWN or != 1 Mbps")
    parser.add_argument(
        "--ifaces",
        default=os.environ.get("DOSO_CAN_IFACES", "can0,can1,can2,can3"),
        help="Comma-separated CAN interfaces",
    )
    parser.add_argument(
        "--strict-usb",
        default=os.environ.get("DOSO_CAN_USB_ROUTES", ""),
        help="Optional USB parent topology check, e.g. can0=1-1.1,can1=1-2.1,can2=1-1.2,can3=1-1.3",
    )
    parser.add_argument("--wait-sec", type=float, default=30.0, help="Device wait timeout when bringing up")
    args = parser.parse_args()

    ifaces = tuple(s.strip() for s in args.ifaces.split(",") if s.strip())
    strict_routes = parse_usb_routes(args.strict_usb)

    required = [Path(f"/sys/class/net/{name}/device") for name in ifaces]

    deadline = time.monotonic() + (0.0 if args.check else args.wait_sec)
    while missing := [str(p) for p in required if not p.exists()]:
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Hardware devices unavailable: {', '.join(missing)}")
        time.sleep(0.2)

    if not args.check:
        # Wait for in-flight udev interface renames before bringing links UP (prevents EBUSY races).
        settle_udev(timeout_sec=5)

    commands = inspect_and_plan(ifaces, strict_routes, check_only=args.check)
    if args.check and commands:
        raise RuntimeError("One or more CAN links are DOWN; --check will not modify interfaces")
    executed = 0
    if commands:
        for attempt in range(2):
            try:
                for cmd in commands:
                    subprocess.run(cmd, check=True, timeout=5)
                    executed += 1
                break
            except subprocess.CalledProcessError:
                if attempt == 1:
                    raise
                settle_udev(timeout_sec=3)
                time.sleep(0.3)
                commands = inspect_and_plan(ifaces, strict_routes, check_only=False)
    if inspect_and_plan(ifaces, strict_routes, check_only=True):
        raise RuntimeError("CAN links did not transition to UP @ 1 Mbps")

    print(
        json.dumps(
            {
                "check_only": args.check,
                "ifaces": list(ifaces),
                "all_up_1mbps": True,
                "commands_executed": executed,
            }
        )
    )


if __name__ == "__main__":
    main()
