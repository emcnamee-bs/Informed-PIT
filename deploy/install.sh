#!/usr/bin/env bash
# Install or update Informed-PIT on mini-mac (run there, from ~/Informed-PIT on branch deploy).
# - builds the release binary
# - installs the systemd user unit
# - creates the settings file (mode 600) with placeholders if it does not exist yet
#   (keys are filled in separately; this script never prints or copies secrets). systemd does not expand
#   variables in an env file, so PIT_DATA is written as the expanded absolute path.
# - enables and (re)starts the service
set -euo pipefail
cd "$(dirname "$0")/.."
~/.cargo/bin/cargo build --release
mkdir -p ~/.config/systemd/user ~/.config/informed-pit ~/informed-pit3-data
install -m 644 deploy/informed-pit.service ~/.config/systemd/user/informed-pit.service
CFG=~/.config/informed-pit/env
EXISTING_CFG=1
if [ ! -f "$CFG" ]; then
  EXISTING_CFG=0
  umask 077
  printf '%s\n' '# Informed-PIT settings (mode 600). Fill in keys; never commit this file.' \
    "PIT_DATA=$HOME/informed-pit3-data" \
    'PIT_DAILY_USD_CAP=1.50' \
    'PIT_RUN_USD_CAP=48' \
    'ANTHROPIC_API_KEY=' > "$CFG"
fi
chmod 600 "$CFG"
# An env file left over from run 1 or run 2 overrides the unit's Environment= (EnvironmentFile wins), so check
# it before the service is (re)started. Prints the current values of the three settings, never the API key.
cfg_val() { sed -n "s/^$1=//p" "$CFG" | tail -n 1; }
PIT_DATA_CFG=$(cfg_val PIT_DATA)
if [ "$EXISTING_CFG" = 1 ]; then
  {
    echo "WARNING: $CFG already existed and was left as it is. It must contain exactly:"
    echo "  ANTHROPIC_API_KEY=...   PIT_DATA=$HOME/informed-pit3-data   PIT_DAILY_USD_CAP=1.50   PIT_RUN_USD_CAP=48"
    echo "  (optional: PIT_MAKER_FEE_SERIES=..., PIT_SAMPLE_NON_R5=...; no NewsAPI line). Current values in it:"
    echo "  PIT_DATA=${PIT_DATA_CFG:-<unset: defaults to ~/informed-pit3-data>}"
    echo "  PIT_DAILY_USD_CAP=$(cfg_val PIT_DAILY_USD_CAP)" | sed "s/=$/=<unset>/"
    echo "  PIT_RUN_USD_CAP=$(cfg_val PIT_RUN_USD_CAP)" | sed "s/=$/=<unset>/"
  } >&2
fi
case "$(printf '%s' "$PIT_DATA_CFG" | tr -d "\"'" | sed 's#/*$##')" in
  *informed-pit-data)
    echo "ERROR: PIT_DATA in $CFG points at the run-1 directory (informed-pit-data). Edit it to" >&2
    echo "  PIT_DATA=$HOME/informed-pit3-data, then re-run this script. The service was not (re)started." >&2
    exit 1
    ;;
  *informed-pit2-data)
    echo "ERROR: PIT_DATA in $CFG points at the run-2 directory (informed-pit2-data). Edit it to" >&2
    echo "  PIT_DATA=$HOME/informed-pit3-data, then re-run this script. The service was not (re)started." >&2
    exit 1
    ;;
esac
systemctl --user daemon-reload
systemctl --user enable informed-pit.service
systemctl --user restart informed-pit.service
systemctl --user --no-pager status informed-pit.service | head -5
