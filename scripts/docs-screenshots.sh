#!/usr/bin/env bash
cd "$(dirname "$0")/.." || exit 1
orig=$(hyprctl activeworkspace -j | jq -r '.id')
cur=$(hyprctl cursorpos)
ws=8
go() { hyprctl dispatch "hl.dsp.focus({ workspace = $1 })" >/dev/null; sleep 0.5; }
shot() {
  local name=$1; shift
  go $ws
  local state; state=$(hyprctl activeworkspace -j | jq -r '"\(.id) \(.windows)"')
  [ "$state" = "$ws 0" ] || { echo "$name ABORT: workspace state $state"; go $orig; exit 1; }
  env TYPEASIDE_DEMO_THEME=dark TYPEASIDE_DEMO_MODEL=installed "$@" ./target/debug/typeaside --demo >/dev/null 2>&1 &
  local pid=$!
  sleep 6
  hyprctl dispatch "hl.dsp.window.float()" >/dev/null
  hyprctl dispatch 'hl.dsp.window.set_prop({ prop = "rounding", value = 0 })' >/dev/null
  hyprctl dispatch "hl.dsp.window.resize({ x = 1280, y = 800 })" >/dev/null
  hyprctl dispatch "hl.dsp.window.move({ x = 224, y = 140 })" >/dev/null
  sleep 1.5
  hyprctl dispatch "hl.dsp.cursor.move({ x = 1727, y = 1079 })" >/dev/null; sleep 0.4
  local geo
  geo=$(hyprctl clients -j | jq -r --argjson pid $pid '.[] | select(.pid==$pid and .workspace.id=='$ws') | "\(.at[0]),\(.at[1]) \(.size[0])x\(.size[1])"' | head -1)
  if [ -n "$geo" ]; then grim -g "$geo" "docs/assets/$name.png" && echo "$name OK $geo"; else echo "$name FAILED"; fi
  kill $pid 2>/dev/null; wait $pid 2>/dev/null
  sleep 1
}
shot home
shot notes TYPEASIDE_DEMO_PAGE=notes
shot settings TYPEASIDE_DEMO_PAGE=settings TYPEASIDE_DEMO_SETTINGS_SCROLL=Dictation
shot onboarding TYPEASIDE_DEMO_PAGE=onboarding
go $orig
hyprctl dispatch "hl.dsp.cursor.move({ x = ${cur%%,*}, y = ${cur##*, } })" >/dev/null
echo "back on $(hyprctl activeworkspace -j | jq .id)"
