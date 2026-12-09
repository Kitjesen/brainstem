#!/usr/bin/env bash
# Bind persistent udev symlinks (/dev/imu, /dev/yunzhuo) on RDK S100P.
set -euo pipefail

RULES_FILE="/etc/udev/rules.d/91-doso-serial.rules"
SYMLINK_NAME="yunzhuo"
HINT="YUNZHUO"
DRY_RUN=0
LIST_ONLY=0

usage() {
  cat <<'EOF'
Usage: deploy/setup-udev.sh [options]

Options:
  --list            List detected ttyUSB/ttyACM devices with vid/pid/serial/usb-port
  --name NAME       Symlink name under /dev/ (e.g. yunzhuo or imu; default: yunzhuo)
  --hint TEXT       Auto-match hint in udev properties (default: YUNZHUO)
  --rules-file PATH Target udev rules file (default: /etc/udev/rules.d/91-doso-serial.rules)
  --dry-run         Print rule without writing rules file
  -h, --help        Show this help

Examples:
  deploy/setup-udev.sh --list
  sudo deploy/setup-udev.sh --name yunzhuo --hint YUNZHUO
  sudo deploy/setup-udev.sh --name imu --hint CP210
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --list) LIST_ONLY=1; shift ;;
    --name) SYMLINK_NAME="${2:-}"; shift 2 ;;
    --hint) HINT="${2:-}"; shift 2 ;;
    --rules-file) RULES_FILE="${2:-}"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage; exit 2 ;;
  esac
done

list_devices() {
  for dev in /dev/ttyUSB* /dev/ttyACM*; do
    [[ -e "$dev" ]] && echo "$dev"
  done
}

device_props() {
  udevadm info -q property -n "$1" 2>/dev/null || true
}

device_usb_port() {
  local dev="$1" sys_base dev_real cur base
  sys_base="/sys/class/tty/$(basename "$dev")/device"
  [[ -e "$sys_base" ]] || return 0
  dev_real="$(readlink -f "$sys_base" 2>/dev/null || true)"
  cur="$dev_real"
  while [[ -n "$cur" && "$cur" != "/" ]]; do
    base="$(basename "$cur")"
    if [[ "$base" =~ ^[0-9]+-[0-9]+(\.[0-9]+)*$ ]]; then
      echo "$base"
      return 0
    fi
    cur="$(dirname "$cur")"
  done
}

is_generic_serial() {
  local s="${1,,}"
  [[ -z "$s" || "$s" == "0" || "$s" == "0000" || "$s" == "0001" || "$s" == "00000000" || "$s" == "123456" || "$s" == "12345678" || "$s" == "unknown" || "$s" == "none" ]]
}

print_device() {
  local dev="$1" props vendor model vid pid serial port
  props="$(device_props "$dev")"
  vendor="$(echo "$props" | awk -F= '/^ID_VENDOR=/{print $2; exit}')"
  model="$(echo "$props" | awk -F= '/^ID_MODEL=/{print $2; exit}')"
  vid="$(echo "$props" | awk -F= '/^ID_VENDOR_ID=/{print $2; exit}')"
  pid="$(echo "$props" | awk -F= '/^ID_MODEL_ID=/{print $2; exit}')"
  serial="$(echo "$props" | awk -F= '/^ID_SERIAL_SHORT=/{print $2; exit}')"
  port="$(device_usb_port "$dev")"
  echo "  $dev  vendor=${vendor:-?} model=${model:-?} vid=${vid:-?} pid=${pid:-?} serial=${serial:-?} port=${port:-?}"
}

if [[ $LIST_ONLY -eq 1 ]]; then
  echo "Detected tty devices:"
  while IFS= read -r dev; do print_device "$dev"; done < <(list_devices)
  exit 0
fi

mapfile -t all < <(list_devices)
[[ ${#all[@]} -gt 0 ]] || { echo "No /dev/ttyUSB* or /dev/ttyACM* found." >&2; exit 1; }

hits=()
for dev in "${all[@]}"; do
  if device_props "$dev" | grep -qi "$HINT"; then
    hits+=("$dev")
  fi
done

if [[ ${#hits[@]} -eq 1 ]]; then
  selected="${hits[0]}"
else
  echo "Candidate devices for /dev/${SYMLINK_NAME}:"
  for i in "${!all[@]}"; do
    printf "  [%d] " "$i"; print_device "${all[$i]}"
  done
  if [[ ! -t 0 ]]; then
    echo "Ambiguous match for /dev/${SYMLINK_NAME} in non-interactive mode; refine --hint." >&2
    exit 1
  fi
  read -r -p "Select index: " idx
  [[ "$idx" =~ ^[0-9]+$ && "$idx" -lt ${#all[@]} ]] || { echo "Invalid index." >&2; exit 1; }
  selected="${all[$idx]}"
fi

props="$(device_props "$selected")"
vid="$(echo "$props" | awk -F= '/^ID_VENDOR_ID=/{print $2; exit}')"
pid="$(echo "$props" | awk -F= '/^ID_MODEL_ID=/{print $2; exit}')"
serial="$(echo "$props" | awk -F= '/^ID_SERIAL_SHORT=/{print $2; exit}')"
usb_port="$(device_usb_port "$selected")"
[[ -n "$vid" && -n "$pid" ]] || { echo "Missing vid/pid for $selected" >&2; exit 1; }

serial_unique=1
if is_generic_serial "$serial"; then
  serial_unique=0
else
  same_serial=0
  for dev in "${all[@]}"; do
    other_serial="$(device_props "$dev" | awk -F= '/^ID_SERIAL_SHORT=/{print $2; exit}')"
    if [[ "$other_serial" == "$serial" ]]; then
      same_serial=$((same_serial + 1))
    fi
  done
  [[ $same_serial -gt 1 ]] && serial_unique=0
fi

match="SUBSYSTEM==\"tty\", ATTRS{idVendor}==\"${vid}\", ATTRS{idProduct}==\"${pid}\""
usb_match="SUBSYSTEM==\"usb\", ATTR{idVendor}==\"${vid}\", ATTR{idProduct}==\"${pid}\""
if [[ $serial_unique -eq 1 ]]; then
  match+=", ATTRS{serial}==\"${serial}\""
  usb_match+=", ATTR{serial}==\"${serial}\""
elif [[ -n "$usb_port" ]]; then
  echo "Notice: serial '${serial:-empty}' is blank/generic/duplicated; pinning by physical USB port KERNELS==\"${usb_port}\"."
  match+=", KERNELS==\"${usb_port}\""
  usb_match+=", KERNEL==\"${usb_port}\""
else
  echo "Refusing to write non-unique udev rule for $selected (no unique serial and no USB port)." >&2
  exit 1
fi
rule="${match}, MODE=\"0660\", GROUP=\"dialout\", SYMLINK+=\"${SYMLINK_NAME}\""
usb_rule="${usb_match}, MODE=\"0660\", GROUP=\"dialout\", ATTR{power/control}=\"on\" # doso-usb-reset:${SYMLINK_NAME}"

echo "Selected: $selected"
echo "Rule:     $rule"
echo "USB Rule: $usb_rule"
[[ $DRY_RUN -eq 1 ]] && exit 0
[[ "$(id -u)" -eq 0 ]] || { echo "Run with sudo to write $RULES_FILE." >&2; exit 1; }

touch "$RULES_FILE"
if grep -v "SYMLINK+=\"${SYMLINK_NAME}\"" "$RULES_FILE" | grep -v "# doso-usb-reset:${SYMLINK_NAME}" | grep -Fq "$match"; then
  echo "Refusing to alias /dev/${SYMLINK_NAME} onto a device already matched in $RULES_FILE ($match)." >&2
  exit 1
fi
grep -v "SYMLINK+=\"${SYMLINK_NAME}\"" "$RULES_FILE" | grep -v "# doso-usb-reset:${SYMLINK_NAME}" > "${RULES_FILE}.tmp" || true
printf "%s\n%s\n" "$rule" "$usb_rule" >> "${RULES_FILE}.tmp"
mv "${RULES_FILE}.tmp" "$RULES_FILE"
udevadm control --reload-rules
udevadm trigger --subsystem-match=tty
udevadm trigger --action=change --subsystem-match=usb --attr-match="idVendor=${vid}" --attr-match="idProduct=${pid}" || true
echo "Done: ls -l /dev/${SYMLINK_NAME}"
