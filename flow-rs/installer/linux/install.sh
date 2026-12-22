#!/usr/bin/env bash
# Installs Flow for the current user. Run it from the unpacked download:
#
#   ./install.sh               install, or upgrade in place
#   ./install.sh --uninstall   remove the app; settings, history and models stay
#
# Needs no root. It ends by printing the two system permissions Flow needs, if
# they are missing; granting those does need root and is left to you.
set -euo pipefail

id=computer.flow.dictation
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
config=${XDG_CONFIG_HOME:-$HOME/.config}
app=$HOME/.local/lib/flow
command=$HOME/.local/bin/flow-dictation
entry=$data/applications/$id.desktop
icon=$data/icons/hicolor/256x256/apps/$id.png

# Keep the process name Flow, even when started as flow-dictation.
launcher() {
  printf '#!/bin/sh\nexec "%s/Flow" "$@"\n' "${1:-\$HOME/.local/lib/flow}"
}

# A different program may already use ~/.local/lib/flow. Only replace or
# remove an installation we recognize, and never follow a directory symlink.
if [[ -L "$app" || ( -e "$app" && ( ! -f "$app/install.sh" || ! -f "$app/70-flow-uinput.rules" ) ) ]]; then
  echo "Cannot identify $app as a Flow installation. Leaving it untouched." >&2
  exit 1
fi
if [[ -e "$command" || -L "$command" ]]; then
  # Early builds put the absolute installation path in the launcher.
  if [[ -L "$command" || ! -f "$command" || ! -f "$app/install.sh" ]] ||
     { ! launcher | cmp -s - "$command" && ! launcher "$app" | cmp -s - "$command"; }; then
    echo "A different command already exists at $command. Leaving it untouched." >&2
    exit 1
  fi
fi

refresh_menu() {
  if command -v update-desktop-database >/dev/null; then
    update-desktop-database -q "$data/applications" || true
  fi
}

# Installed copies of Flow that are running: its processes run $app/Flow.
running() {
  local exe
  for exe in /proc/[0-9]*/exe; do
    [[ "$(readlink "$exe" 2>/dev/null)" == "$app/Flow" ]] && return 0
  done
  return 1
}

if running; then
  echo "Flow is running. Quit it from its tray menu (or: pkill -x Flow), then run this again." >&2
  exit 1
fi

if [[ "${1:-}" == --uninstall ]]; then
  if [[ ! -d "$app" ]]; then
    echo "Flow is not installed in $app."
    exit 0
  fi
  rm -rf "$app"
  rm -f "$command" "$entry" "$icon" "$config/autostart/$id.desktop"
  refresh_menu
  echo "Flow is removed. Your settings and models are still in:"
  echo "  $config/flow"
  echo "  $data/flow"
  exit 0
elif [[ $# -gt 0 ]]; then
  echo "usage: $0 [--uninstall]" >&2
  exit 2
fi

for part in Flow engine resources/icons/icon.png licenses LICENSE 70-flow-uinput.rules; do
  if [[ ! -e "$here/$part" ]]; then
    echo "$here/$part is missing. Run this from the unpacked download." >&2
    exit 1
  fi
done

# Copy next to the old version first, so a failed copy leaves it working.
mkdir -p "$(dirname "$app")"
stage=$(mktemp -d "$app.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
cp -R "$here"/{Flow,engine,resources,licenses,LICENSE,install.sh,70-flow-uinput.rules} "$stage/"
rm -rf "$app"
mv -T "$stage" "$app"
trap - EXIT

mkdir -p "$(dirname "$command")" "$(dirname "$entry")" "$(dirname "$icon")"
rm -f "$command"
launcher >"$command"
chmod +x "$command"
cp "$app/resources/icons/icon.png" "$icon"
cat >"$entry" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Flow
GenericName=Dictation
Comment=Push-to-talk dictation
Exec="$app/Flow" --settings
Icon=$id
Terminal=false
Categories=Utility;Accessibility;
Keywords=speech;voice;dictation;transcribe;
StartupWMClass=$id
DESKTOP
refresh_menu
echo "Flow is installed in $app."
echo "Start it from your applications menu, or run: $command"

steps=()
if [[ " $(id -nG) " != *" input "* ]]; then
  steps+=("sudo usermod -aG input $(id -un)")
fi
if [[ ! -w /dev/uinput ]]; then
  steps+=("sudo install -m 644 '$app/70-flow-uinput.rules' /etc/udev/rules.d/")
fi
if [[ ${#steps[@]} -gt 0 ]]; then
  echo
  echo "One more step. Flow has to see your hotkeys and press Ctrl+V for you, and"
  echo "Linux does not allow that by default. Run:"
  echo
  printf '  %s\n' "${steps[@]}"
  echo
  echo "and then restart the computer."
  echo "(The input group lets every program you run read the keyboard, not only Flow.)"
fi
